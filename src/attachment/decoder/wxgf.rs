//! 微信 `wxgf`（私有头 + HEVC Annex-B 裸流）解封装与 `ffmpeg` 转码。
//!
//! 实测微信 4.x 图片 `wxgf` 容器结构：
//!   - 开头为 `wxgf` 私有头（版本、尺寸、ICC_PROFILE 等元数据）
//!   - 其后紧跟 `[4B BE length][00 00 00 01 40 01 ...]` 的 HEVC Annex-B 裸流（VPS/SPS/PPS/IDR）
//!   - 末尾通常还有约 24 字节私有尾部元数据
//!
//! 转码时先剥离私有头（并按长度前缀裁剪尾部），再通过 `ffmpeg` 管道解码为 JPG/PNG。

use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::detect_image_format;

const WXGF_MAGIC: &[u8; 4] = b"wxgf";
const VPS_4B: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01];
const VPS_3B: &[u8] = &[0x00, 0x00, 0x01, 0x40, 0x01];
const SPS_4B: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x42, 0x01];
const SPS_3B: &[u8] = &[0x00, 0x00, 0x01, 0x42, 0x01];

/// 根据输出文件扩展名决定 `wxgf` 转码目标格式（`.png` → `"png"`，其余默认 `"jpg"`）。
pub fn target_format_for_output(output_path: &Path) -> &'static str {
    match output_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "png",
        _ => "jpg",
    }
}

/// 从 `wxgf` 容器中提取 HEVC Annex-B 裸流切片。
pub fn extract_hevc_stream(wxgf: &[u8]) -> Result<&[u8]> {
    if wxgf.len() < 8 || &wxgf[..4] != WXGF_MAGIC {
        bail!("不是有效的 wxgf 数据（缺少 wxgf magic）");
    }

    let Some(start) = find_hevc_start(wxgf) else {
        bail!("wxgf 数据中未找到有效的 HEVC VPS/SPS 起始码");
    };

    // 微信 4.x 实测 VPS 前 4 字节为大端码流长度，可精确剥离末尾 24B 私有元数据。
    if start >= 4 {
        let declared =
            u32::from_be_bytes(wxgf[start - 4..start].try_into().unwrap()) as usize;
        if let Some(end) = start.checked_add(declared) {
            if declared > 16 && end <= wxgf.len() {
                return Ok(&wxgf[start..end]);
            }
        }
    }

    Ok(&wxgf[start..])
}

/// 使用系统 `ffmpeg` 将 `wxgf` 字节解码并转码为 JPG 或 PNG。
pub fn transcode_to_image(wxgf: &[u8], target_format: &str) -> Result<Vec<u8>> {
    let hevc = extract_hevc_stream(wxgf)?;

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-f", "hevc", "-i", "pipe:0", "-frames:v", "1", "-f", "image2pipe"]);
    match target_format {
        "png" => {
            cmd.args(["-vcodec", "png", "pipe:1"]);
        }
        _ => {
            cmd.args(["-vcodec", "mjpeg", "-q:v", "2", "pipe:1"]);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "未找到 ffmpeg，无法自动转码 wxgf（请安装 ffmpeg 或加 --raw 导出原始 wxgf）"
            )
        } else {
            anyhow::anyhow!("启动 ffmpeg 失败: {}", err)
        }
    })?;

    let mut stdin = child
        .stdin
        .take()
        .context("无法打开 ffmpeg stdin 管道")?;
    let write_res = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> std::io::Result<()> {
            stdin.write_all(hevc)?;
            stdin.flush()?;
            Ok(())
        });
        let output = child.wait_with_output();
        let written = writer.join().unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "ffmpeg stdin 写入线程异常退出",
            ))
        });
        (output, written)
    });

    let (output_res, _written) = write_res;
    let output = output_res.context("等待 ffmpeg 转码退出失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "ffmpeg 转码 wxgf 失败（exit {:?}，可加 --raw 导出原始 wxgf）",
                output.status.code()
            );
        }
        bail!(
            "ffmpeg 转码 wxgf 失败（exit {:?}）: {}（可加 --raw 导出原始 wxgf）",
            output.status.code(),
            detail
        );
    }

    if output.stdout.is_empty() || detect_image_format(&output.stdout) == "bin" {
        bail!("ffmpeg 转码 wxgf 未产出有效的图片数据（可加 --raw 导出原始 wxgf）");
    }

    Ok(output.stdout)
}

fn find_hevc_start(data: &[u8]) -> Option<usize> {
    // 优先匹配后面紧跟 SPS 的 4B VPS（避免误命中头部元数据中偶然出现的 00 00 00 01 40 xx）
    if let Some(pos) = find_vps_with_sps(data, VPS_4B, SPS_4B) {
        return Some(pos);
    }
    if let Some(pos) = find_vps_with_sps(data, VPS_3B, SPS_3B) {
        return Some(pos);
    }
    find_subslice(data, VPS_4B)
        .or_else(|| find_subslice(data, VPS_3B))
        .or_else(|| find_subslice(data, SPS_4B))
}

fn find_vps_with_sps(data: &[u8], vps: &[u8], sps: &[u8]) -> Option<usize> {
    let mut from = 0usize;
    while let Some(rel) = find_subslice(&data[from..], vps) {
        let pos = from + rel;
        let look_end = std::cmp::min(data.len(), pos + 256);
        if pos + vps.len() < look_end && find_subslice(&data[pos + vps.len()..look_end], sps).is_some()
        {
            return Some(pos);
        }
        from = pos + 1;
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_wxgf_input() {
        let err = extract_hevc_stream(b"\xFF\xD8\xFF\xE0not-wxgf").unwrap_err();
        assert!(err.to_string().contains("wxgf"));
    }

    #[test]
    fn skips_false_nal_and_trims_footer_using_be_len() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01]);
        payload.extend_from_slice(&[0xAA; 12]);
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01]);
        payload.extend_from_slice(&[0xBB; 16]);

        let mut buf = Vec::new();
        buf.extend_from_slice(b"wxgf\x13\x00\x02\x05");
        // 头部噪声，包含非法的 40 4c 以及没有跟 SPS 的假起始码
        buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x4C, 0x00, 0x01]);
        buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(&payload);
        // 24 字节私有尾部
        buf.extend_from_slice(&[0xEE; 24]);

        let extracted = extract_hevc_stream(&buf).unwrap();
        assert_eq!(extracted, payload.as_slice());
    }

    #[test]
    fn falls_back_to_eof_when_declared_len_exceeds_file() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01]);
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01]);
        payload.extend_from_slice(&[0xCC; 12]);

        let mut buf = Vec::new();
        buf.extend_from_slice(b"wxgf\x13\x00\x02\x05");
        buf.extend_from_slice(&0x00FF_FFFFu32.to_be_bytes());
        buf.extend_from_slice(&payload);

        let extracted = extract_hevc_stream(&buf).unwrap();
        assert_eq!(extracted, payload.as_slice());
    }

    #[test]
    fn picks_target_format_from_extension() {
        assert_eq!(target_format_for_output(Path::new("a.png")), "png");
        assert_eq!(target_format_for_output(Path::new("A.PNG")), "png");
        assert_eq!(target_format_for_output(Path::new("a.jpg")), "jpg");
        assert_eq!(target_format_for_output(Path::new("a.jpeg")), "jpg");
        assert_eq!(target_format_for_output(Path::new("a.bin")), "jpg");
        assert_eq!(target_format_for_output(Path::new("photo")), "jpg");
    }
}
