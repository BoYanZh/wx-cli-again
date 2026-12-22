//! Windows V2 image AES key 提取。
//!
//! 按优先级尝试：
//! 1. `kvcomm` 磁盘派生（`%APPDATA%\Tencent\xwechat\net*\kvcomm\key_<uin>_*.statistic`
//!    → `md5(str(uin) + wxid)[:16]`，`xor_key = uin & 0xff`，免管理员、免进程）
//! 2. 扫描全部 `Weixin.exe` 进程内存（按已提交内存从大到小排序），匹配
//!    `[A-Za-z0-9]{32}` / `[A-Za-z0-9]{16}`，用 V2 模板 AES block 反验
//! 3. `md5(str(uin))[:4] == wxid_suffix` + `uin & 0xff == xor_key` 枚举兜底

use anyhow::{bail, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32First, Process32Next, PROCESSENTRY32, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Memory::{
    VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOCACHE, PAGE_NOACCESS, PAGE_READWRITE,
    PAGE_WRITECOMBINE, PAGE_WRITECOPY,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};

use crate::config;

use super::{
    ascii_alnum_candidates, attach_root_for_db_dir, configured_db_dir_for_wxid,
    derive_xor_key_from_v2_dat, find_v2_template_ciphertexts, join_components, normalize_wxid,
    verify_aes_key, wxid_from_db_dir, ImageKeyMaterial, ImageKeyProvider,
};

const CHUNK_SIZE: usize = 2 * 1024 * 1024;
const MAX_REGION_SIZE: usize = 50 * 1024 * 1024;

pub struct WindowsImageKeyProvider {
    configured_db_dir: Result<PathBuf, String>,
    cache: Mutex<HashMap<String, ImageKeyMaterial>>,
}

impl WindowsImageKeyProvider {
    pub fn from_current_config() -> Self {
        let configured_db_dir = config::load_config()
            .map(|cfg| cfg.db_dir)
            .map_err(|err| err.to_string());
        Self {
            configured_db_dir,
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl ImageKeyProvider for WindowsImageKeyProvider {
    fn get_key(&self, wxid: &str) -> Result<ImageKeyMaterial> {
        let cache_key = wxid.trim().to_string();
        if let Some(found) = self.cache.lock().unwrap().get(&cache_key).copied() {
            return Ok(found);
        }

        let configured_db_dir = self
            .configured_db_dir
            .as_ref()
            .map_err(|err| anyhow::anyhow!("读取 config.db_dir 失败: {}", err))?;
        let db_dir = configured_db_dir_for_wxid(configured_db_dir, wxid);
        let attach_dir = attach_root_for_db_dir(&db_dir);
        let key = derive_key_for_paths(&db_dir, &attach_dir)?;
        self.cache.lock().unwrap().insert(cache_key, key);
        Ok(key)
    }
}

fn derive_key_for_paths(db_dir: &Path, attach_dir: &Path) -> Result<ImageKeyMaterial> {
    let templates = find_v2_template_ciphertexts(attach_dir, 3, 64)?;
    if templates.is_empty() {
        bail!("在 {} 下找不到 V2 模板文件", attach_dir.display());
    }

    let kvcomm_dirs = derive_kvcomm_dir_candidates(db_dir);
    if let Some(found) = find_via_kvcomm_dirs(db_dir, &kvcomm_dirs, &templates)? {
        return Ok(found);
    }

    let xor_sample = derive_xor_key_from_v2_dat(attach_dir, 10, 3)?;
    let xor_key = xor_sample.map(|(key, _, _)| key).unwrap_or(0x88);

    let mem_err = match scan_all_wechat_processes(&templates) {
        Ok(aes_key) => {
            return Ok(ImageKeyMaterial {
                aes_key,
                xor_key,
            });
        }
        Err(err) => err,
    };

    if let (Some((xor_key, _, _)), Some((wxid_full, wxid_norm, suffix))) =
        (xor_sample, extract_wxid_parts(db_dir))
    {
        for wxid in preferred_wxid_candidates(&wxid_full, &wxid_norm) {
            if let Some(aes_key) = bruteforce_aes_key(xor_key, &suffix, wxid, &templates)? {
                return Ok(ImageKeyMaterial { aes_key, xor_key });
            }
        }
    }

    bail!(
        "Windows V2 图片 key 提取失败（kvcomm 未命中；内存扫描: {}；fallback 未命中）",
        mem_err
    )
}

fn find_via_kvcomm_dirs(
    db_dir: &Path,
    kvcomm_dirs: &[PathBuf],
    templates: &[[u8; 16]],
) -> Result<Option<ImageKeyMaterial>> {
    let wxids = collect_wxid_candidates(db_dir);
    if wxids.is_empty() {
        return Ok(None);
    }

    let mut codes = BTreeSet::new();
    for dir in kvcomm_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(found) = collect_kvcomm_codes(dir) {
            codes.extend(found);
        }
    }
    if codes.is_empty() {
        return Ok(None);
    }

    for wxid in wxids {
        for code in &codes {
            let candidate = derive_image_key_material(*code, &wxid);
            if verify_aes_key(&candidate.aes_key, templates) {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

fn derive_image_key_material(code: u32, wxid: &str) -> ImageKeyMaterial {
    let xor_key = (code & 0xFF) as u8;
    let digest = format!("{:x}", md5::compute(format!("{}{}", code, wxid)));
    let mut aes_key = [0u8; 16];
    aes_key.copy_from_slice(&digest.as_bytes()[..16]);
    ImageKeyMaterial { aes_key, xor_key }
}

fn collect_wxid_candidates(db_dir: &Path) -> Vec<String> {
    let Some(raw) = wxid_from_db_dir(db_dir) else {
        return Vec::new();
    };
    let mut out = vec![raw.clone()];
    let normalized = normalize_wxid(&raw);
    if normalized != raw {
        out.push(normalized);
    }
    out
}

fn extract_wxid_parts(db_dir: &Path) -> Option<(String, String, String)> {
    let raw = wxid_from_db_dir(db_dir)?;
    let idx = raw.rfind('_')?;
    let suffix = &raw[idx + 1..];
    if suffix.len() != 4 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((raw.clone(), normalize_wxid(&raw), suffix.to_ascii_lowercase()))
}

fn preferred_wxid_candidates<'a>(raw: &'a str, normalized: &'a str) -> Vec<&'a str> {
    if raw == normalized {
        vec![raw]
    } else {
        vec![normalized, raw]
    }
}

fn derive_kvcomm_dir_candidates(db_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(data_dir) = dirs::data_dir() {
        let xwechat_root = data_dir.join("Tencent").join("xwechat");
        push_xwechat_net_kvcomm_dirs(&xwechat_root, &mut candidates);
    }

    let parts: Vec<String> = db_dir
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(idx) = parts.iter().position(|part| part == "xwechat_files") {
        let root = join_components(&parts[..idx]);
        candidates.push(root.join("app_data").join("net").join("kvcomm"));
        candidates.push(root.join("xwechat").join("net").join("kvcomm"));
        push_xwechat_net_kvcomm_dirs(&root.join("xwechat"), &mut candidates);
    }

    let mut dedup = Vec::new();
    for candidate in candidates {
        if !dedup.contains(&candidate) {
            dedup.push(candidate);
        }
    }
    dedup
}

fn push_xwechat_net_kvcomm_dirs(xwechat_root: &Path, out: &mut Vec<PathBuf>) {
    let primary = xwechat_root.join("net").join("kvcomm");
    if primary.is_dir() {
        out.push(primary);
    }
    let Ok(entries) = std::fs::read_dir(xwechat_root) else {
        return;
    };
    let mut extra: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if name.starts_with("net_") {
                let kv = entry.path().join("kvcomm");
                if kv.is_dir() {
                    return Some(kv);
                }
            }
            None
        })
        .collect();
    extra.sort();
    out.extend(extra);
}

fn collect_kvcomm_codes(kvcomm_dir: &Path) -> Result<Vec<u32>> {
    let mut codes = BTreeSet::new();
    for entry in std::fs::read_dir(kvcomm_dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(|value| value.to_string()) else {
            continue;
        };
        let rest = if let Some(r) = name.strip_prefix("key_reportnow_") {
            r
        } else if let Some(r) = name.strip_prefix("key_") {
            r
        } else if name.ends_with(".statistic") {
            name.as_str()
        } else {
            continue;
        };
        let Some((code_str, _)) = rest.split_once('_') else {
            continue;
        };
        if let Ok(code) = code_str.parse::<u32>() {
            if code != 0 {
                codes.insert(code);
            }
        }
    }
    Ok(codes.into_iter().collect())
}

fn bruteforce_aes_key(
    xor_key: u8,
    suffix_hex: &str,
    wxid: &str,
    templates: &[[u8; 16]],
) -> Result<Option<[u8; 16]>> {
    let suffix = hex_prefix_to_bytes(suffix_hex)?;
    let workers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .max(1);
    let total = 1u32 << 24;
    let chunk = total / workers as u32;
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let wxid = Arc::new(wxid.as_bytes().to_vec());
    let templates = Arc::new(templates.to_vec());

    std::thread::scope(|scope| {
        for idx in 0..workers {
            let start = idx as u32 * chunk;
            let end = if idx + 1 == workers {
                total
            } else {
                (idx as u32 + 1) * chunk
            };
            let stop = Arc::clone(&stop);
            let tx = tx.clone();
            let wxid = Arc::clone(&wxid);
            let templates = Arc::clone(&templates);
            scope.spawn(move || {
                for upper in start..end {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let uin = (upper << 8) | xor_key as u32;
                    let uin_ascii = uin.to_string();
                    let digest = md5::compute(uin_ascii.as_bytes());
                    if digest.0[0] != suffix[0] || digest.0[1] != suffix[1] {
                        continue;
                    }

                    let mut input = Vec::with_capacity(uin_ascii.len() + wxid.len());
                    input.extend_from_slice(uin_ascii.as_bytes());
                    input.extend_from_slice(&wxid);
                    let aes_hex = format!("{:x}", md5::compute(input));
                    let mut aes_key = [0u8; 16];
                    aes_key.copy_from_slice(&aes_hex.as_bytes()[..16]);
                    if verify_aes_key(&aes_key, &templates) {
                        stop.store(true, Ordering::Relaxed);
                        let _ = tx.send(aes_key);
                        break;
                    }
                }
            });
        }
    });
    drop(tx);
    Ok(rx.try_iter().next())
}

fn hex_prefix_to_bytes(hex: &str) -> Result<[u8; 2]> {
    if hex.len() != 4 {
        bail!("wxid suffix 不是 4 位 hex: {}", hex);
    }
    let hi = u8::from_str_radix(&hex[..2], 16)?;
    let lo = u8::from_str_radix(&hex[2..], 16)?;
    Ok([hi, lo])
}

fn scan_all_wechat_processes(templates: &[[u8; 16]]) -> Result<[u8; 16]> {
    let pids = find_wechat_pids();
    if pids.is_empty() {
        bail!("找不到 Weixin.exe 进程，请确认微信正在运行");
    }

    let mut seen = HashSet::<[u8; 16]>::new();
    let mut opened = 0usize;
    let mut last_open_err = None;

    for pid in pids {
        let process = match unsafe {
            OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, false, pid)
        } {
            Ok(handle) => handle,
            Err(err) => {
                last_open_err = Some(err);
                continue;
            }
        };
        opened += 1;
        let found = scan_memory_for_key(process, templates, &mut seen);
        unsafe {
            let _ = CloseHandle(process);
        }
        if let Some(aes_key) = found? {
            return Ok(aes_key);
        }
    }

    if opened == 0 {
        return Err(anyhow::anyhow!(
            "OpenProcess 失败，请以管理员权限运行: {:?}",
            last_open_err
        ));
    }

    bail!("Windows 进程内存里没有找到可验证的 V2 AES key")
}

fn find_wechat_pids() -> Vec<u32> {
    let Some(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok() }) else {
        return Vec::new();
    };
    let mut entry = PROCESSENTRY32 {
        dwSize: std::mem::size_of::<PROCESSENTRY32>() as u32,
        ..Default::default()
    };

    let mut candidates = Vec::new();
    unsafe {
        if Process32First(snapshot, &mut entry).is_err() {
            let _ = CloseHandle(snapshot);
            return Vec::new();
        }
        loop {
            let name =
                std::ffi::CStr::from_ptr(entry.szExeFile.as_ptr() as *const i8).to_string_lossy();
            if name.eq_ignore_ascii_case("Weixin.exe") {
                candidates.push(entry.th32ProcessID);
            }
            if Process32Next(snapshot, &mut entry).is_err() {
                break;
            }
        }
        let _ = CloseHandle(snapshot);
    }

    if candidates.len() <= 1 {
        return candidates;
    }

    let mut sized: Vec<(u32, usize)> = candidates
        .into_iter()
        .map(|pid| {
            let committed = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, false, pid).ok() }
                .map(|proc| {
                    let bytes = committed_bytes(proc);
                    unsafe {
                        let _ = CloseHandle(proc);
                    }
                    bytes
                })
                .unwrap_or(0);
            (pid, committed)
        })
        .collect();
    sized.sort_by(|a, b| b.1.cmp(&a.1));
    sized.into_iter().map(|(pid, _)| pid).collect()
}

fn committed_bytes(process: HANDLE) -> usize {
    let mut total = 0usize;
    let mut address = 0usize;
    loop {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let ret = unsafe {
            VirtualQueryEx(
                process,
                Some(address as *const _),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 {
            break;
        }
        if mbi.State == MEM_COMMIT {
            total = total.saturating_add(mbi.RegionSize);
        }
        address = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if address == 0 {
            break;
        }
    }
    total
}

fn scan_memory_for_key(
    process: HANDLE,
    templates: &[[u8; 16]],
    seen: &mut HashSet<[u8; 16]>,
) -> Result<Option<[u8; 16]>> {
    let mut address = 0usize;

    loop {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let ret = unsafe {
            VirtualQueryEx(
                process,
                Some(address as *const _),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 {
            break;
        }

        let base = mbi.BaseAddress as usize;
        let size = mbi.RegionSize;
        if mbi.State == MEM_COMMIT && is_candidate_page(mbi.Protect.0) && size <= MAX_REGION_SIZE {
            if let Some(aes_key) = scan_region(process, base, size, templates, seen)? {
                return Ok(Some(aes_key));
            }
        }

        address = base.saturating_add(size);
        if address == 0 {
            break;
        }
    }

    Ok(None)
}

fn scan_region(
    process: HANDLE,
    base: usize,
    size: usize,
    templates: &[[u8; 16]],
    seen: &mut HashSet<[u8; 16]>,
) -> Result<Option<[u8; 16]>> {
    let overlap = 31usize;
    let mut offset = 0usize;

    while offset < size {
        let chunk_size = std::cmp::min(CHUNK_SIZE, size - offset);
        let addr = base + offset;
        let mut buf = vec![0u8; chunk_size];
        let mut bytes_read = 0usize;

        let ok = unsafe {
            ReadProcessMemory(
                process,
                addr as *const _,
                buf.as_mut_ptr() as *mut _,
                chunk_size,
                Some(&mut bytes_read),
            )
            .is_ok()
        };

        if ok && bytes_read > 0 {
            buf.truncate(bytes_read);
            if let Some(key) = scan_candidate_buffer(&buf, templates, seen) {
                return Ok(Some(key));
            }
        }

        offset += if chunk_size > overlap {
            chunk_size - overlap
        } else {
            chunk_size
        };
    }

    Ok(None)
}

fn scan_candidate_buffer(
    buf: &[u8],
    templates: &[[u8; 16]],
    seen: &mut HashSet<[u8; 16]>,
) -> Option<[u8; 16]> {
    for candidate in ascii_alnum_candidates(buf, 32) {
        let mut key = [0u8; 16];
        key.copy_from_slice(&candidate[..16]);
        if seen.insert(key) && verify_aes_key(&key, templates) {
            return Some(key);
        }
    }
    for candidate in ascii_alnum_candidates(buf, 16) {
        let mut key = [0u8; 16];
        key.copy_from_slice(candidate);
        if seen.insert(key) && verify_aes_key(&key, templates) {
            return Some(key);
        }
    }
    None
}

fn is_candidate_page(protect: u32) -> bool {
    if protect == PAGE_NOACCESS.0 || (protect & PAGE_GUARD.0) != 0 {
        return false;
    }
    let base = protect & !(PAGE_GUARD.0 | PAGE_NOCACHE.0 | PAGE_WRITECOMBINE.0);
    matches!(
        base,
        value if value == PAGE_READWRITE.0
            || value == PAGE_WRITECOPY.0
            || value == PAGE_EXECUTE_READWRITE.0
            || value == PAGE_EXECUTE_WRITECOPY.0
    )
}

#[cfg(test)]
mod tests {
    use super::{
        collect_kvcomm_codes, derive_image_key_material, find_via_kvcomm_dirs,
        push_xwechat_net_kvcomm_dirs,
    };
    use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
    use aes::Aes128;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn temp_dir(label: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "wx-cli-image-key-win-{}-{:?}",
            label,
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_template(aes_key: &[u8; 16], plaintext: &[u8; 16]) -> [u8; 16] {
        let cipher = Aes128::new(aes_key.into());
        let mut block = GenericArray::clone_from_slice(plaintext);
        cipher.encrypt_block(&mut block);
        block.as_slice().try_into().unwrap()
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }

    #[test]
    fn collects_codes_and_skips_zero() {
        let dir = temp_dir("codes");
        touch(&dir.join("key_0_4065599755_1_1_1_3600_input.statistic"));
        touch(&dir.join("key_1050541722_4065599755_1_1_1_3600_input.statistic"));
        touch(&dir.join("key_reportnow_1050541722_4065599755_1_1_1_600_input.monitor"));
        touch(&dir.join("202020202_4065599755_1_1_1_3600_input.statistic"));
        touch(&dir.join("config.ini"));

        let codes = collect_kvcomm_codes(&dir).unwrap();
        assert_eq!(codes, vec![202020202, 1050541722]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn discovers_net_and_numbered_net_kvcomm_dirs() {
        let dir = temp_dir("net-dirs");
        let kv0 = dir.join("net").join("kvcomm");
        let kv1 = dir.join("net_1").join("kvcomm");
        let kv2 = dir.join("net_2").join("kvcomm");
        fs::create_dir_all(&kv0).unwrap();
        fs::create_dir_all(&kv1).unwrap();
        fs::create_dir_all(&kv2).unwrap();
        fs::create_dir_all(dir.join("other").join("kvcomm")).unwrap();

        let mut out = Vec::new();
        push_xwechat_net_kvcomm_dirs(&dir, &mut out);
        assert_eq!(out, vec![kv0, kv1, kv2]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn derives_key_across_multiple_kvcomm_dirs() {
        let dir = temp_dir("multi-kvcomm");
        let db_dir = dir.join("xwechat_files/wxid_abc123_7942/db_storage");
        let kv_empty = dir.join("net_1/kvcomm");
        let kv_real = dir.join("net/kvcomm");
        touch(&kv_empty.join("key_0_4065599755_1_1_1_3600_input.statistic"));
        touch(&kv_real.join("key_1050541722_4065599755_1_1_1_3600_input.statistic"));

        let expected = derive_image_key_material(1050541722, "wxid_abc123");
        let templates = [make_template(&expected.aes_key, b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00\x00\x01")];

        let found = find_via_kvcomm_dirs(&db_dir, &[kv_empty, kv_real], &templates)
            .unwrap()
            .expect("should derive key from second kvcomm dir");
        assert_eq!(found, expected);
        let _ = fs::remove_dir_all(dir);
    }
}
