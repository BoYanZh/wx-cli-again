//! 朋友圈增量收集器：拉取本地 `sns.db` 帖子、并发下载并 ISAAC-64 解密图片/视频，
//! 生成 `posts.jsonl` + 按月 Markdown + `state.json` 离线归档。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Local;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::config;
use crate::crypto::isaac64;
use crate::ipc::Request;

use super::history::{parse_time, parse_time_end};
use super::output::{print_value, resolve};
use super::transport;

const SNS_COLLECT_DEFAULT_LIMIT: usize = 10_000;
const USER_AGENT: &str = "MicroMessenger Client";
const KNOWN_EXTS: &[&str] = &["jpg", "png", "gif", "webp", "bmp", "mp4", "wxgf"];

#[derive(Debug, Clone)]
pub struct CollectOpts {
    pub output: Option<PathBuf>,
    pub limit: usize,
    pub since: Option<String>,
    pub until: Option<String>,
    pub user: Option<String>,
    pub no_media: bool,
    pub no_video: bool,
    pub concurrency: usize,
    pub json: bool,
}

#[derive(Debug, Clone)]
struct MediaJob {
    tid: i64,
    month: String,
    stem: String,
    is_video: bool,
    primary_url: Option<String>,
    primary_key: u64,
    fallback_url: Option<String>,
    fallback_key: u64,
}

#[derive(Debug)]
enum DownloadOutcome {
    Downloaded(String),
    Skipped(String),
    Failed,
}

pub fn cmd_sns_collect(opts: CollectOpts) -> Result<()> {
    let out_dir = opts
        .output
        .unwrap_or_else(|| config::cli_dir().join("sns-archive"));
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("创建归档目录失败: {}", out_dir.display()))?;

    let since_ts = opts.since.as_deref().map(parse_time).transpose()?;
    let until_ts = opts.until.as_deref().map(parse_time_end).transpose()?;
    let limit = opts.limit.min(SNS_COLLECT_DEFAULT_LIMIT);

    eprintln!("[sns-collect] 正在从本地 sns.db 读取朋友圈...");
    let resp = transport::send(Request::SnsFeed {
        limit,
        since: since_ts,
        until: until_ts,
        user: opts.user.clone(),
    })?;
    let fetched_posts: Vec<Value> = resp
        .data
        .get("posts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let fetched_count = fetched_posts.len();

    // 加载已有 posts.jsonl 做增量合并
    let jsonl_path = out_dir.join("posts.jsonl");
    let mut merged: HashMap<i64, Value> = load_existing_jsonl(&jsonl_path)?;
    let mut new_posts = 0usize;
    let mut target_tids: Vec<i64> = Vec::with_capacity(fetched_count);

    for mut post in fetched_posts {
        let Some(tid) = post.get("tid").and_then(|v| v.as_i64()) else {
            continue;
        };
        target_tids.push(tid);
        if let Some(prev) = merged.get(&tid) {
            // 保留旧记录中磁盘上仍然存在的 local_media，等待本轮补全
            if let Some(prev_local) = prev.get("local_media").and_then(|v| v.as_array()) {
                let kept: Vec<Value> = prev_local
                    .iter()
                    .filter(|p| {
                        p.as_str()
                            .map(|rel| out_dir.join(rel).is_file())
                            .unwrap_or(false)
                    })
                    .cloned()
                    .collect();
                if !kept.is_empty() {
                    if let Some(obj) = post.as_object_mut() {
                        obj.insert("local_media".into(), Value::Array(kept));
                    }
                }
            }
        } else {
            new_posts += 1;
        }
        merged.insert(tid, post);
    }

    let mut media_downloaded = 0usize;
    let mut media_skipped = 0usize;
    let mut media_failed = 0usize;

    if !opts.no_media && !target_tids.is_empty() {
        let jobs = build_media_jobs(&target_tids, &merged, opts.no_video);
        if !jobs.is_empty() {
            eprintln!(
                "[sns-collect] 共 {} 条帖子，待处理媒体 {} 项（并发 {}）...",
                fetched_count,
                jobs.len(),
                opts.concurrency.max(1)
            );
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("初始化异步运行时失败")?;
            let (per_tid, dl, sk, fl) =
                rt.block_on(run_media_downloads(jobs, &out_dir, opts.concurrency.max(1)))?;
            media_downloaded = dl;
            media_skipped = sk;
            media_failed = fl;

            for (tid, files) in per_tid {
                if let Some(post) = merged.get_mut(&tid) {
                    if let Some(obj) = post.as_object_mut() {
                        if !files.is_empty() {
                            obj.insert(
                                "local_media".into(),
                                Value::Array(files.into_iter().map(Value::String).collect()),
                            );
                        }
                    }
                }
            }
        }
    }

    // 排序并原子写出 posts.jsonl
    let mut all_posts: Vec<Value> = merged.into_values().collect();
    all_posts.sort_by(|a, b| {
        let ta = a.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        let tb = b.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        let ida = a.get("tid").and_then(|v| v.as_i64()).unwrap_or(0);
        let idb = b.get("tid").and_then(|v| v.as_i64()).unwrap_or(0);
        tb.cmp(&ta).then_with(|| idb.cmp(&ida))
    });
    write_jsonl_atomic(&jsonl_path, &all_posts)?;

    // 按月生成 Markdown
    let months = write_monthly_markdown(&out_dir, &all_posts)?;

    let summary = json!({
        "updated_at": Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "output_dir": out_dir.to_string_lossy(),
        "fetched_posts": fetched_count,
        "new_posts": new_posts,
        "total_posts": all_posts.len(),
        "media_downloaded": media_downloaded,
        "media_skipped": media_skipped,
        "media_failed": media_failed,
        "markdown_months": months.len(),
    });
    write_json_atomic(&out_dir.join("state.json"), &summary)?;

    print_value(&summary, &resolve(opts.json))
}

fn load_existing_jsonl(path: &Path) -> Result<HashMap<i64, Value>> {
    let mut map = HashMap::new();
    if !path.exists() {
        return Ok(map);
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("读取已有归档失败: {}", path.display()))?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(tid) = val.get("tid").and_then(|v| v.as_i64()) {
                map.insert(tid, val);
            }
        }
    }
    Ok(map)
}

fn post_month(post: &Value) -> String {
    post.get("time")
        .and_then(|v| v.as_str())
        .and_then(|s| s.get(..7))
        .filter(|m| m.len() == 7 && m.as_bytes()[4] == b'-')
        .unwrap_or("unknown")
        .to_string()
}

fn build_cdn_url(base: Option<&str>, token: Option<&str>, enc_idx: Option<&str>) -> Option<String> {
    let base = base?.trim();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return None;
    }
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tok) => {
            let sep = if base.contains('?') { '&' } else { '?' };
            let idx = enc_idx
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("1");
            Some(format!("{base}{sep}token={tok}&idx={idx}"))
        }
        None => Some(base.to_string()),
    }
}

fn parse_u64_field(v: &Value, key: &str) -> u64 {
    v.get(key)
        .and_then(|x| x.as_str())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn build_media_jobs(
    tids: &[i64],
    merged: &HashMap<i64, Value>,
    no_video: bool,
) -> Vec<MediaJob> {
    let mut jobs = Vec::new();
    for &tid in tids {
        let Some(post) = merged.get(&tid) else {
            continue;
        };
        let Some(media_arr) = post.get("media").and_then(|v| v.as_array()) else {
            continue;
        };
        let month = post_month(post);
        let feed_id = tid as u64;

        for (idx, m) in media_arr.iter().enumerate() {
            let mtype = m.get("type").and_then(|v| v.as_str()).unwrap_or("").trim();
            let url = m.get("url").and_then(|v| v.as_str());
            let url_token = m.get("url_token").and_then(|v| v.as_str());
            let url_enc_idx = m.get("url_enc_idx").and_then(|v| v.as_str());
            let url_key = parse_u64_field(m, "url_key");
            let enc_key = parse_u64_field(m, "enc_key");

            let thumb = m.get("thumb").and_then(|v| v.as_str());
            let thumb_token = m.get("thumb_token").and_then(|v| v.as_str());
            let thumb_enc_idx = m.get("thumb_enc_idx").and_then(|v| v.as_str());
            let thumb_key = parse_u64_field(m, "thumb_key");

            let primary_url = build_cdn_url(url, url_token, url_enc_idx);
            let thumb_url = build_cdn_url(thumb, thumb_token, thumb_enc_idx);

            if mtype == "6" {
                // 视频：可选下载 MP4（前 128KB ISAAC-64），并顺带保存封面缩略图
                if !no_video && primary_url.is_some() {
                    let key = if enc_key > 0 { enc_key } else { url_key };
                    jobs.push(MediaJob {
                        tid,
                        month: month.clone(),
                        stem: format!("{feed_id}_{idx}"),
                        is_video: true,
                        primary_url,
                        primary_key: key,
                        fallback_url: None,
                        fallback_key: 0,
                    });
                }
                if thumb_url.is_some() {
                    jobs.push(MediaJob {
                        tid,
                        month: month.clone(),
                        stem: format!("{feed_id}_{idx}_thumb"),
                        is_video: false,
                        primary_url: thumb_url,
                        primary_key: thumb_key,
                        fallback_url: None,
                        fallback_key: 0,
                    });
                }
            } else if mtype == "2" {
                // 朋友圈图片：优先原图，失败时降级缩略图
                if primary_url.is_some() || thumb_url.is_some() {
                    jobs.push(MediaJob {
                        tid,
                        month: month.clone(),
                        stem: format!("{feed_id}_{idx}"),
                        is_video: false,
                        primary_url: primary_url.or_else(|| thumb_url.clone()),
                        primary_key: if url.is_some() { url_key } else { thumb_key },
                        fallback_url: if url.is_some() { thumb_url } else { None },
                        fallback_key: thumb_key,
                    });
                }
            } else if thumb_url.is_some() {
                // 链接/音乐等条目：只收封面缩略图，不拉取 HTML 网页
                jobs.push(MediaJob {
                    tid,
                    month: month.clone(),
                    stem: format!("{feed_id}_{idx}_thumb"),
                    is_video: false,
                    primary_url: thumb_url,
                    primary_key: thumb_key,
                    fallback_url: None,
                    fallback_key: 0,
                });
            }
        }
    }
    jobs
}

fn find_existing_media(out_dir: &Path, month: &str, stem: &str) -> Option<String> {
    let dir = out_dir.join("media").join(month);
    for ext in KNOWN_EXTS {
        let name = format!("{stem}.{ext}");
        let full = dir.join(&name);
        if let Ok(meta) = std::fs::metadata(&full) {
            if meta.is_file() && meta.len() > 0 {
                return Some(format!("media/{month}/{name}"));
            }
        }
    }
    None
}

/// 根据文件魔数识别图片或视频扩展名；HTML/错误页返回 `None`。
pub(crate) fn detect_media_ext(bytes: &[u8], expect_video: bool) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    if expect_video {
        if &bytes[4..8] == b"ftyp" {
            return Some("mp4");
        }
        return None;
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else if bytes.starts_with(b"wxgf") {
        Some("wxgf")
    } else {
        None
    }
}

async fn fetch_and_decrypt(
    client: &reqwest::Client,
    url: &str,
    key: u64,
    is_video: bool,
) -> Option<(Vec<u8>, &'static str)> {
    let timeout = if is_video {
        Duration::from_secs(90)
    } else {
        Duration::from_secs(20)
    };
    for attempt in 0..2 {
        let resp = match client.get(url).timeout(timeout).send().await {
            Ok(r) => r,
            Err(_) if attempt == 0 => {
                tokio::time::sleep(Duration::from_millis(400)).await;
                continue;
            }
            Err(_) => return None,
        };
        if !resp.status().is_success() {
            return None;
        }
        let mut data = match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(_) if attempt == 0 => {
                tokio::time::sleep(Duration::from_millis(400)).await;
                continue;
            }
            Err(_) => return None,
        };
        if key > 0 {
            if is_video {
                isaac64::xor_prefix_in_place(key, &mut data, isaac64::VIDEO_ENCRYPT_PREFIX_LEN);
            } else {
                isaac64::xor_in_place(key, &mut data);
            }
        }
        if let Some(ext) = detect_media_ext(&data, is_video) {
            return Some((data, ext));
        }
        return None;
    }
    None
}

async fn run_media_downloads(
    jobs: Vec<MediaJob>,
    out_dir: &Path,
    concurrency: usize,
) -> Result<(HashMap<i64, Vec<String>>, usize, usize, usize)> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(concurrency)
        .build()
        .context("初始化 HTTP 客户端失败")?;

    let total = jobs.len();
    let sem = Arc::new(Semaphore::new(concurrency));
    let done = Arc::new(AtomicUsize::new(0));
    let dl_cnt = Arc::new(AtomicUsize::new(0));
    let skip_cnt = Arc::new(AtomicUsize::new(0));
    let fail_cnt = Arc::new(AtomicUsize::new(0));
    let out_dir_arc = Arc::new(out_dir.to_path_buf());

    let mut handles = Vec::with_capacity(total);
    for (order, job) in jobs.into_iter().enumerate() {
        let sem = Arc::clone(&sem);
        let client = client.clone();
        let out_dir = Arc::clone(&out_dir_arc);
        let done = Arc::clone(&done);
        let dl_cnt = Arc::clone(&dl_cnt);
        let skip_cnt = Arc::clone(&skip_cnt);
        let fail_cnt = Arc::clone(&fail_cnt);

        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let tid = job.tid;
            let outcome = if let Some(existing) =
                find_existing_media(&out_dir, &job.month, &job.stem)
            {
                skip_cnt.fetch_add(1, Ordering::Relaxed);
                DownloadOutcome::Skipped(existing)
            } else {
                let mut fetched = None;
                if let Some(ref url) = job.primary_url {
                    fetched =
                        fetch_and_decrypt(&client, url, job.primary_key, job.is_video).await;
                }
                if fetched.is_none() && !job.is_video {
                    if let Some(ref fb) = job.fallback_url {
                        fetched = fetch_and_decrypt(&client, fb, job.fallback_key, false).await;
                    }
                }
                match fetched {
                    Some((bytes, ext)) => {
                        let rel = format!("media/{}/{}.{}", job.month, job.stem, ext);
                        let target = out_dir.join(&rel);
                        if write_bytes_atomic(&target, &bytes).is_ok() {
                            dl_cnt.fetch_add(1, Ordering::Relaxed);
                            DownloadOutcome::Downloaded(rel)
                        } else {
                            fail_cnt.fetch_add(1, Ordering::Relaxed);
                            DownloadOutcome::Failed
                        }
                    }
                    None => {
                        fail_cnt.fetch_add(1, Ordering::Relaxed);
                        DownloadOutcome::Failed
                    }
                }
            };

            let cur = done.fetch_add(1, Ordering::Relaxed) + 1;
            if cur % 100 == 0 || cur == total {
                eprintln!(
                    "[sns-collect] 媒体进度 {cur}/{total} (新下载 {}, 已跳过 {}, 失败 {})",
                    dl_cnt.load(Ordering::Relaxed),
                    skip_cnt.load(Ordering::Relaxed),
                    fail_cnt.load(Ordering::Relaxed)
                );
            }
            Some((order, tid, outcome))
        }));
    }

    let mut ordered_results: Vec<(usize, i64, String)> = Vec::new();
    for h in handles {
        if let Ok(Some((order, tid, outcome))) = h.await {
            match outcome {
                DownloadOutcome::Downloaded(rel) | DownloadOutcome::Skipped(rel) => {
                    ordered_results.push((order, tid, rel));
                }
                DownloadOutcome::Failed => {}
            }
        }
    }
    ordered_results.sort_by_key(|(order, _, _)| *order);

    let mut per_tid: HashMap<i64, Vec<String>> = HashMap::new();
    for (_, tid, rel) in ordered_results {
        per_tid.entry(tid).or_default().push(rel);
    }

    Ok((
        per_tid,
        dl_cnt.load(Ordering::Relaxed),
        skip_cnt.load(Ordering::Relaxed),
        fail_cnt.load(Ordering::Relaxed),
    ))
}

fn write_bytes_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension("part");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

fn write_jsonl_atomic(target: &Path, posts: &[Value]) -> Result<()> {
    let tmp = target.with_extension("jsonl.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    for post in posts {
        // 转义 Unicode 行分隔符 U+2028/U+2029，避免 Python .splitlines() / JS 解析 JSONL 时断行
        let line = serde_json::to_string(post)?
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
    }
    file.flush()?;
    drop(file);
    std::fs::rename(&tmp, target)?;
    Ok(())
}

fn write_json_atomic(target: &Path, value: &Value) -> Result<()> {
    let tmp = target.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

fn write_monthly_markdown(out_dir: &Path, posts: &[Value]) -> Result<Vec<String>> {
    let md_dir = out_dir.join("markdown");
    std::fs::create_dir_all(&md_dir)?;

    let mut by_month: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for p in posts {
        by_month.entry(post_month(p)).or_default().push(p);
    }

    let mut months = Vec::with_capacity(by_month.len());
    for (month, items) in by_month {
        let mut buf = String::new();
        buf.push_str(&format!("# 微信朋友圈归档 ({month})\n\n"));
        buf.push_str(&format!("共 {} 条。\n\n", items.len()));

        for p in items {
            let time = p.get("time").and_then(|v| v.as_str()).unwrap_or("");
            let author = p.get("author").and_then(|v| v.as_str()).unwrap_or("未知");
            let loc = p.get("location").and_then(|v| v.as_str()).unwrap_or("");
            if loc.is_empty() {
                buf.push_str(&format!("## {time} · {author}\n\n"));
            } else {
                buf.push_str(&format!("## {time} · {author} ({loc})\n\n"));
            }

            let content = p.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
            if !content.is_empty() {
                buf.push_str(content);
                buf.push_str("\n\n");
            }

            let link_url = p.get("link_url").and_then(|v| v.as_str()).unwrap_or("");
            let link_title = p.get("link_title").and_then(|v| v.as_str()).unwrap_or("");
            if !link_url.is_empty() {
                let label = if link_title.is_empty() {
                    link_url
                } else {
                    link_title
                };
                buf.push_str(&format!("> 链接：[{label}]({link_url})\n\n"));
            }

            if let Some(ff) = p.get("finder_feed").and_then(|v| v.as_object()) {
                let nick = ff.get("nickname").and_then(|v| v.as_str()).unwrap_or("");
                let desc = ff.get("desc").and_then(|v| v.as_str()).unwrap_or("");
                let summary = match (nick.is_empty(), desc.is_empty()) {
                    (false, false) => format!("{nick}：{desc}"),
                    (false, true) => nick.to_string(),
                    (true, false) => desc.to_string(),
                    (true, true) => String::new(),
                };
                if !summary.is_empty() {
                    let one_line = summary.replace('\n', " ");
                    buf.push_str(&format!("> 视频号：{one_line}\n\n"));
                }
            }

            if let Some(locals) = p.get("local_media").and_then(|v| v.as_array()) {
                for rel_v in locals {
                    let Some(rel) = rel_v.as_str() else { continue };
                    let md_rel = format!("../{rel}");
                    if rel.ends_with(".mp4") {
                        buf.push_str(&format!("[视频]({md_rel})\n\n"));
                    } else if !rel.ends_with(".wxgf") {
                        buf.push_str(&format!("![]({md_rel})\n\n"));
                    } else {
                        buf.push_str(&format!("[WXGF图片]({md_rel})\n\n"));
                    }
                }
            }
            buf.push_str("---\n\n");
        }

        let md_path = md_dir.join(format!("{month}.md"));
        let tmp = md_dir.join(format!("{month}.md.tmp"));
        std::fs::write(&tmp, buf)?;
        std::fs::rename(&tmp, &md_path)?;
        months.push(month);
    }

    Ok(months)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_cdn_url_handles_tokens_query_strings_and_non_http() {
        assert_eq!(
            build_cdn_url(
                Some("http://shmmsns.qpic.cn/mmsns/abc/0"),
                Some("TOK"),
                Some("1")
            )
            .as_deref(),
            Some("http://shmmsns.qpic.cn/mmsns/abc/0?token=TOK&idx=1")
        );
        assert_eq!(
            build_cdn_url(
                Some("http://shzjwxsns.video.qq.com/dl?encfilekey=abc"),
                Some("TOK"),
                None
            )
            .as_deref(),
            Some("http://shzjwxsns.video.qq.com/dl?encfilekey=abc&token=TOK&idx=1")
        );
        assert_eq!(
            build_cdn_url(Some("https://example.com/a.jpg"), None, None).as_deref(),
            Some("https://example.com/a.jpg")
        );
        assert_eq!(build_cdn_url(Some("[M-0]1554692300-0_big"), None, None), None);
    }

    #[test]
    fn detect_media_ext_accepts_real_headers_and_rejects_html() {
        assert_eq!(
            detect_media_ext(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0], false),
            Some("jpg")
        );
        assert_eq!(
            detect_media_ext(&[0, 0, 0, 0x1C, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm'], true),
            Some("mp4")
        );
        assert_eq!(detect_media_ext(b"<html>403 Forbidden</html>", false), None);
        assert_eq!(detect_media_ext(b"<html>403 Forbidden</html>", true), None);
    }

    #[test]
    fn write_jsonl_escapes_unicode_line_separators() {
        let p = std::env::temp_dir().join(format!("wx_jsonl_sep_{}.jsonl", std::process::id()));
        write_jsonl_atomic(&p, &[json!({"tid": 1, "content": "a\u{2028}b\u{2029}c"})]).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(!raw.contains('\u{2028}'));
        assert!(!raw.contains('\u{2029}'));
        let parsed: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed["content"], "a\u{2028}b\u{2029}c");
        let _ = std::fs::remove_file(&p);
    }
}
