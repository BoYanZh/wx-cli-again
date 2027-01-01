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
    pub live_photo: bool,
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
        let jobs = build_media_jobs(&target_tids, &merged, opts.no_video, opts.live_photo);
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

    // 导出所有帖子的作者头像（来自 head_image.db，最佳努力，不影响主流程）
    let avatar_map = export_post_avatars(&out_dir, &all_posts);

    // 按月生成根目录 Markdown（向下相对路径 media/...，避免 ../ 被预览器拦截）
    let months = write_monthly_markdown(&out_dir, &all_posts)?;
    // 生成离线可双击打开的 index.html + posts_data.js（绕开 file:// fetch CORS）
    write_html_viewer(&out_dir, &all_posts, &avatar_map)?;

    let summary = json!({
        "updated_at": Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "output_dir": out_dir.to_string_lossy(),
        "fetched_posts": fetched_count,
        "new_posts": new_posts,
        "total_posts": all_posts.len(),
        "media_downloaded": media_downloaded,
        "media_skipped": media_skipped,
        "media_failed": media_failed,
        "avatars_matched": avatar_map.len(),
        "markdown_months": months.len(),
        "html_viewer": out_dir.join("index.html").to_string_lossy(),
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
    live_photo: bool,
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
                // 可选下载实况照片（LivePhoto）动态短视频
                if live_photo && !no_video {
                    let lp_url = m
                        .get("live_photo_url")
                        .and_then(|v| v.as_str())
                        .and_then(|u| build_cdn_url(Some(u), None, None));
                    if lp_url.is_some() {
                        let lp_key = parse_u64_field(m, "live_photo_enc_key");
                        jobs.push(MediaJob {
                            tid,
                            month: month.clone(),
                            stem: format!("{feed_id}_{idx}_live"),
                            is_video: true,
                            primary_url: lp_url,
                            primary_key: lp_key,
                            fallback_url: None,
                            fallback_key: 0,
                        });
                    }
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
            let limit = if is_video {
                Some(isaac64::SNS_VIDEO_ENCRYPT_LEN)
            } else {
                None
            };
            isaac64::decrypt_sns_media_in_place(&mut data, key, limit);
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

            let link_url = p
                .get("link_url")
                .or_else(|| p.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let link_title = p
                .get("link_title")
                .or_else(|| p.get("title"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !link_url.is_empty() {
                let label = if link_title.is_empty() {
                    link_url
                } else {
                    link_title
                };
                buf.push_str(&format!("> 链接：[{label}]({link_url})\n\n"));
            }

            if let Some(ff) = p
                .get("finder_feed")
                .or_else(|| p.get("finder"))
                .and_then(|v| v.as_object())
            {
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

            if let Some(app) = p.get("app_name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                buf.push_str(&format!("> 来源：{app}\n\n"));
            }

            if let Some(mu) = p.get("music").and_then(|v| v.as_object()) {
                let singer = mu.get("singer").and_then(|v| v.as_str()).unwrap_or("");
                let album = mu.get("album").and_then(|v| v.as_str()).unwrap_or("");
                let parts: Vec<&str> = [singer, album].into_iter().filter(|s| !s.is_empty()).collect();
                if !parts.is_empty() {
                    buf.push_str(&format!("> 音乐：{}\n\n", parts.join(" · ")));
                }
            }

            if let Some(locals) = p.get("local_media").and_then(|v| v.as_array()) {
                for rel_v in locals {
                    let Some(rel) = rel_v.as_str() else { continue };
                    if rel.ends_with(".mp4") {
                        buf.push_str(&format!("[视频]({rel})\n\n"));
                    } else if !rel.ends_with(".wxgf") {
                        buf.push_str(&format!("![]({rel})\n\n"));
                    } else {
                        buf.push_str(&format!("[WXGF图片]({rel})\n\n"));
                    }
                }
            }
            buf.push_str("---\n\n");
        }

        let md_path = out_dir.join(format!("{month}.md"));
        let tmp = out_dir.join(format!("{month}.md.tmp"));
        std::fs::write(&tmp, buf)?;
        std::fs::rename(&tmp, &md_path)?;
        months.push(month);
    }

    Ok(months)
}

fn export_post_avatars(out_dir: &Path, posts: &[Value]) -> HashMap<String, String> {
    let mut users: Vec<String> = posts
        .iter()
        .filter_map(|p| p.get("author_username").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    users.sort();
    users.dedup();
    if users.is_empty() {
        return HashMap::new();
    }
    let avatars_dir = out_dir.join("avatars");
    let resp = match transport::send(Request::Avatars {
        users: Some(users),
        output_dir: Some(avatars_dir.to_string_lossy().into_owned()),
        limit: usize::MAX,
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[sns-collect] 导出联系人头像失败（跳过）: {:#}", e);
            return HashMap::new();
        }
    };
    let mut out = HashMap::new();
    if let Some(obj) = resp.data.get("avatars").and_then(|v| v.as_object()) {
        for (uname, fname) in obj {
            if let Some(f) = fname.as_str() {
                out.insert(uname.clone(), format!("avatars/{f}"));
            }
        }
    }
    out
}

fn write_html_viewer(
    out_dir: &Path,
    posts: &[Value],
    avatar_map: &HashMap<String, String>,
) -> Result<()> {
    // 精简前端需要的数据字段，输出 posts_data.js 供 file:// 直接 <script> 加载
    let slim: Vec<Value> = posts
        .iter()
        .map(|p| {
            let mut obj = serde_json::Map::new();
            for key in [
                "tid",
                "timestamp",
                "time",
                "author",
                "author_username",
                "content",
                "location",
                "location_detail",
                "app_name",
                "music",
                "title",
                "url",
                "article",
                "link",
                "finder",
                "weapp",
                "link_title",
                "link_url",
                "finder_feed",
                "local_media",
            ] {
                if let Some(v) = p.get(key) {
                    if !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true) {
                        obj.insert(key.into(), v.clone());
                    }
                }
            }
            if let Some(uname) = p.get("author_username").and_then(|v| v.as_str()) {
                if let Some(rel) = avatar_map.get(uname) {
                    obj.insert("avatar".into(), Value::String(rel.clone()));
                }
            }
            Value::Object(obj)
        })
        .collect();

    let payload = serde_json::to_string(&slim)?
        .replace("</", "<\\/")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let data_js = format!("window.__WX_SNS_POSTS__ = {payload};\n");
    let data_path = out_dir.join("posts_data.js");
    let data_tmp = out_dir.join("posts_data.js.tmp");
    std::fs::write(&data_tmp, data_js)?;
    std::fs::rename(&data_tmp, &data_path)?;

    let ver = Local::now().timestamp();
    let html_body = HTML_VIEWER_TEMPLATE.replace("__DATA_VER__", &ver.to_string());
    let html_path = out_dir.join("index.html");
    let html_tmp = out_dir.join("index.html.tmp");
    std::fs::write(&html_tmp, html_body)?;
    std::fs::rename(&html_tmp, &html_path)?;
    Ok(())
}

const HTML_VIEWER_TEMPLATE: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>微信朋友圈离线归档</title>
<style>
  :root {
    --bg: #f5f5f7; --card: #ffffff; --text: #1c1c1e; --muted: #6e6e73;
    --border: #e5e5ea; --accent: #07c160; --link: #1f6feb; --chip: #f0f2f5;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #111214; --card: #1b1d21; --text: #e6e7ea; --muted: #9a9da6;
      --border: #2c2f36; --accent: #25d366; --link: #58a6ff; --chip: #252830;
    }
  }
  * { box-sizing: border-box; }
  body { margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif; background: var(--bg); color: var(--text); }
  header { position: sticky; top: 0; z-index: 10; background: var(--card); border-bottom: 1px solid var(--border); padding: 12px 16px; }
  .bar { max-width: 820px; margin: 0 auto; display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
  .bar h1 { font-size: 16px; margin: 0 8px 0 0; white-space: nowrap; }
  input, select, button { font: inherit; font-size: 13px; padding: 6px 10px; border-radius: 8px; border: 1px solid var(--border); background: var(--bg); color: var(--text); }
  select { max-width: 190px; text-overflow: ellipsis; overflow: hidden; white-space: nowrap; }
  input[type="search"] { flex: 1 1 200px; min-width: 160px; }
  label.chk { display: flex; align-items: center; gap: 4px; font-size: 13px; color: var(--muted); cursor: pointer; }
  .stats { max-width: 820px; margin: 8px auto 0; font-size: 12px; color: var(--muted); }
  main { max-width: 820px; margin: 16px auto 48px; padding: 0 12px; display: flex; flex-direction: column; gap: 12px; }
  article { background: var(--card); border: 1px solid var(--border); border-radius: 12px; padding: 16px; }
  .head { display: flex; gap: 10px; align-items: flex-start; margin-bottom: 10px; }
  .avatar { width: 38px; height: 38px; border-radius: 8px; object-fit: cover; flex: 0 0 38px; background: var(--chip); cursor: pointer; }
  .avatar-fallback { width: 38px; height: 38px; border-radius: 8px; flex: 0 0 38px; background: var(--chip); color: var(--muted); display: flex; align-items: center; justify-content: center; font-weight: 600; font-size: 15px; cursor: pointer; }
  .meta { display: flex; flex-wrap: wrap; gap: 6px 8px; align-items: baseline; min-width: 0; }
  .author { font-weight: 600; color: var(--accent); font-size: 15px; cursor: pointer; max-width: 100%; overflow-wrap: anywhere; }
  .time, .loc, .app-tag { font-size: 12px; color: var(--muted); }
  .loc-link { color: var(--muted); text-decoration: none; }
  .loc-link:hover { color: var(--link); text-decoration: underline; }
  .app-tag { padding: 1px 6px; border-radius: 999px; background: var(--chip); }
  .content { white-space: pre-wrap; word-break: break-word; line-height: 1.6; font-size: 14px; margin: 0 0 10px; }
  .card-link { display: block; padding: 10px 12px; border-radius: 8px; background: var(--chip); color: var(--link); text-decoration: none; font-size: 13px; margin-bottom: 10px; word-break: break-all; }
  .finder, .music { padding: 10px 12px; border-radius: 8px; background: var(--chip); font-size: 13px; color: var(--muted); margin-bottom: 10px; }
  .grid { display: grid; gap: 6px; grid-template-columns: repeat(3, minmax(0, 1fr)); }
  .grid.one { grid-template-columns: minmax(0, 360px); }
  .grid.two { grid-template-columns: repeat(2, minmax(0, 240px)); }
  .grid img { width: 100%; aspect-ratio: 1 / 1; object-fit: cover; border-radius: 6px; cursor: zoom-in; background: var(--chip); display: block; }
  .grid.one img { aspect-ratio: auto; max-height: 460px; object-fit: contain; }
  video { width: 100%; max-width: 480px; max-height: 480px; border-radius: 8px; background: #000; display: block; margin-top: 6px; }
  .more { margin: 16px auto; display: block; padding: 10px 24px; cursor: pointer; background: var(--card); }
  #lightbox { position: fixed; inset: 0; background: rgba(0,0,0,0.9); display: none; align-items: center; justify-content: center; z-index: 100; padding: 20px; user-select: none; }
  #lightbox.open { display: flex; }
  #lightbox img { max-width: 90vw; max-height: 88vh; object-fit: contain; border-radius: 6px; }
  .lb-nav { position: fixed; top: 50%; transform: translateY(-50%); background: rgba(255,255,255,0.14); color: #fff; border: none; font-size: 28px; width: 46px; height: 64px; border-radius: 10px; cursor: pointer; display: none; align-items: center; justify-content: center; }
  .lb-nav:hover { background: rgba(255,255,255,0.28); }
  #lbPrev { left: 16px; }
  #lbNext { right: 16px; }
  #lbCounter { position: fixed; bottom: 18px; left: 50%; transform: translateX(-50%); color: #fff; background: rgba(0,0,0,0.55); padding: 4px 12px; border-radius: 999px; font-size: 13px; display: none; }
</style>
</head>
<body>
<header>
  <div class="bar">
    <h1>朋友圈归档</h1>
    <input id="q" type="search" placeholder="搜索正文 / 作者 / 链接 / 地点 / 来源...">
    <select id="month"><option value="">全部月份</option></select>
    <select id="author"><option value="">全部联系人</option></select>
    <label class="chk"><input id="hasMedia" type="checkbox"> 仅看含图/视频</label>
  </div>
  <div class="stats" id="stats"></div>
</header>
<main id="feed"></main>
<button id="more" class="more" style="display:none">加载更多</button>
<div id="lightbox">
  <button id="lbPrev" class="lb-nav" aria-label="上一张">‹</button>
  <img id="lbImg" alt="">
  <button id="lbNext" class="lb-nav" aria-label="下一张">›</button>
  <div id="lbCounter"></div>
</div>
<script src="posts_data.js?v=__DATA_VER__"></script>
<script>
const POSTS = window.__WX_SNS_POSTS__ || [];
const PAGE = 50;
let filtered = POSTS, shown = 0;

const qEl = document.getElementById('q');
const mEl = document.getElementById('month');
const aEl = document.getElementById('author');
const hmEl = document.getElementById('hasMedia');
const feedEl = document.getElementById('feed');
const statsEl = document.getElementById('stats');
const moreEl = document.getElementById('more');
const lb = document.getElementById('lightbox');
const lbImg = document.getElementById('lbImg');
const lbPrev = document.getElementById('lbPrev');
const lbNext = document.getElementById('lbNext');
const lbCounter = document.getElementById('lbCounter');
let lbList = [], lbIndex = 0;

function showLightbox(list, index) {
  lbList = list;
  lbIndex = ((index % list.length) + list.length) % list.length;
  lbImg.src = lbList[lbIndex];
  const multi = lbList.length > 1;
  lbPrev.style.display = multi ? 'flex' : 'none';
  lbNext.style.display = multi ? 'flex' : 'none';
  lbCounter.style.display = multi ? 'block' : 'none';
  if (multi) lbCounter.textContent = `${lbIndex + 1} / ${lbList.length}（← → 切换）`;
  lb.classList.add('open');
}
function stepLightbox(delta) {
  if (!lb.classList.contains('open') || lbList.length <= 1) return;
  showLightbox(lbList, lbIndex + delta);
}
lbPrev.onclick = e => { e.stopPropagation(); stepLightbox(-1); };
lbNext.onclick = e => { e.stopPropagation(); stepLightbox(1); };
lbImg.onclick = e => e.stopPropagation();

const months = [...new Set(POSTS.map(p => (p.time || '').slice(0, 7)).filter(Boolean))].sort().reverse();
for (const m of months) { const o = document.createElement('option'); o.value = o.textContent = m; mEl.appendChild(o); }

function isStrangerId(name) {
  return name.endsWith('@stranger') || (name.startsWith('v3_') && name.length > 40);
}
function formatAuthor(name, maxLen = 20) {
  const s = name || '未知';
  if (isStrangerId(s)) {
    const core = s.replace(/@stranger$/, '');
    return `陌生人 (…${core.slice(-6)})`;
  }
  return s.length > maxLen ? s.slice(0, maxLen - 1) + '…' : s;
}

const authorCounts = new Map();
for (const p of POSTS) { const a = p.author || '未知'; authorCounts.set(a, (authorCounts.get(a) || 0) + 1); }
const sortedAuthors = [...authorCounts.entries()].sort((x, y) => {
  const sx = isStrangerId(x[0]) ? 1 : 0, sy = isStrangerId(y[0]) ? 1 : 0;
  return sx - sy || y[1] - x[1] || x[0].localeCompare(y[0]);
});
for (const [a, c] of sortedAuthors) {
  const o = document.createElement('option');
  o.value = a;
  o.title = a;
  o.textContent = `${formatAuthor(a)} (${c})`;
  aEl.appendChild(o);
}

function renderCard(p) {
  const art = document.createElement('article');
  const head = document.createElement('div'); head.className = 'head';
  const rawAuthor = p.author || '未知';
  const filterByAuthor = () => { aEl.value = rawAuthor; applyFilter(); };
  if (p.avatar) {
    const av = document.createElement('img'); av.className = 'avatar'; av.loading = 'lazy'; av.src = p.avatar; av.alt = '';
    av.title = rawAuthor; av.onclick = filterByAuthor;
    head.append(av);
  } else {
    const av = document.createElement('div'); av.className = 'avatar-fallback';
    const label = formatAuthor(rawAuthor, 10);
    av.textContent = label.startsWith('陌生人') ? '?' : Array.from(label)[0] || '?';
    av.title = rawAuthor; av.onclick = filterByAuthor;
    head.append(av);
  }
  const meta = document.createElement('div'); meta.className = 'meta';
  const au = document.createElement('span'); au.className = 'author';
  au.textContent = formatAuthor(rawAuthor, 40);
  au.title = rawAuthor;
  au.onclick = filterByAuthor;
  const tm = document.createElement('span'); tm.className = 'time'; tm.textContent = p.time || '';
  meta.append(au, tm);
  if (p.location) {
    const ld = p.location_detail || {};
    const tipParts = [ld.country, ld.city, ld.poi_address].filter(Boolean);
    if (ld.lat != null && ld.lng != null) tipParts.push(`${ld.lat.toFixed(4)}, ${ld.lng.toFixed(4)}`);
    if (ld.lat != null && ld.lng != null) {
      const a = document.createElement('a'); a.className = 'loc loc-link';
      a.href = `https://www.google.com/maps?q=${ld.lat},${ld.lng}`;
      a.target = '_blank'; a.rel = 'noreferrer';
      a.textContent = '📍 ' + p.location;
      if (tipParts.length) a.title = tipParts.join(' · ');
      meta.append(a);
    } else {
      const loc = document.createElement('span'); loc.className = 'loc'; loc.textContent = '📍 ' + p.location;
      if (tipParts.length) loc.title = tipParts.join(' · ');
      meta.append(loc);
    }
  }
  if (p.app_name) {
    const tag = document.createElement('span'); tag.className = 'app-tag'; tag.textContent = p.app_name;
    meta.append(tag);
  }
  head.append(meta);
  art.append(head);

  if (p.content) {
    const c = document.createElement('p'); c.className = 'content'; c.textContent = p.content; art.append(c);
  }
  const linkUrl = p.link_url || p.url || '';
  const linkTitle = p.link_title || p.title || '';
  const ff = p.finder_feed || p.finder;
  if (linkUrl && !ff) {
    const a = document.createElement('a'); a.className = 'card-link'; a.href = linkUrl; a.target = '_blank'; a.rel = 'noreferrer';
    a.textContent = '🔗 ' + (linkTitle || linkUrl); art.append(a);
  }
  if (ff) {
    const f = document.createElement('div'); f.className = 'finder';
    const parts = [ff.nickname, ff.desc].filter(Boolean);
    f.textContent = '🎬 视频号：' + parts.join(' — '); art.append(f);
  }
  if (p.music) {
    const m = document.createElement('div'); m.className = 'music';
    const parts = [p.music.singer, p.music.album].filter(Boolean);
    m.textContent = '🎵 ' + parts.join(' · '); art.append(m);
  }

  const locals = p.local_media || [];
  const videos = locals.filter(r => r.endsWith('.mp4'));
  const thumbSet = new Set(locals.filter(r => /_thumb\.[^.]+$/.test(r)));
  const imgs = locals.filter(r => !r.endsWith('.mp4') && !r.endsWith('.wxgf') && !(videos.length && thumbSet.has(r)));

  if (imgs.length) {
    const g = document.createElement('div');
    g.className = 'grid' + (imgs.length === 1 ? ' one' : imgs.length === 2 || imgs.length === 4 ? ' two' : '');
    imgs.forEach((src, idx) => {
      const im = document.createElement('img'); im.loading = 'lazy'; im.src = src; im.alt = '';
      im.onclick = () => showLightbox(imgs, idx);
      g.append(im);
    });
    art.append(g);
  }
  for (const vsrc of videos) {
    const stem = vsrc.replace(/\.mp4$/, '');
    const poster = locals.find(r => r.startsWith(stem + '_thumb.'));
    const v = document.createElement('video'); v.controls = true; v.preload = 'metadata'; v.src = vsrc;
    if (poster) v.poster = poster;
    art.append(v);
  }
  return art;
}

function appendMore() {
  const frag = document.createDocumentFragment();
  const end = Math.min(shown + PAGE, filtered.length);
  for (let i = shown; i < end; i++) frag.append(renderCard(filtered[i]));
  feedEl.append(frag);
  shown = end;
  moreEl.style.display = shown < filtered.length ? 'block' : 'none';
  statsEl.textContent = `显示 ${shown} / ${filtered.length} 条（总归档 ${POSTS.length} 条）`;
}

function applyFilter() {
  const q = qEl.value.trim().toLowerCase();
  const m = mEl.value, a = aEl.value, hm = hmEl.checked;
  filtered = POSTS.filter(p => {
    if (m && !(p.time || '').startsWith(m)) return false;
    if (a && (p.author || '未知') !== a) return false;
    if (hm && !(p.local_media && p.local_media.length)) return false;
    if (q) {
      const ld = p.location_detail || {};
      const ff = p.finder_feed || p.finder;
      const hay = [
        p.author, p.content, p.link_title, p.title, p.location, p.app_name,
        ld.country, ld.city, ld.poi_address,
        p.music && p.music.singer, p.music && p.music.album,
        ff && ff.nickname, ff && ff.desc,
      ].filter(Boolean).join('\n').toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });
  feedEl.innerHTML = ''; shown = 0; appendMore();
}

let timer;
qEl.oninput = () => { clearTimeout(timer); timer = setTimeout(applyFilter, 120); };
mEl.onchange = aEl.onchange = hmEl.onchange = applyFilter;
moreEl.onclick = appendMore;
lb.onclick = () => lb.classList.remove('open');
document.onkeydown = e => {
  if (!lb.classList.contains('open')) return;
  if (e.key === 'Escape') lb.classList.remove('open');
  else if (e.key === 'ArrowLeft') { e.preventDefault(); stepLightbox(-1); }
  else if (e.key === 'ArrowRight') { e.preventDefault(); stepLightbox(1); }
};
applyFilter();
</script>
</body>
</html>
"#;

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

    #[test]
    fn monthly_markdown_and_html_use_downward_media_paths() {
        let dir = std::env::temp_dir().join(format!("wx_sns_viewer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let posts = vec![json!({
            "tid": 1,
            "timestamp": 1798777433,
            "time": "2026-12-31 20:23",
            "author": "Alice",
            "content": "hello </script>",
            "local_media": ["media/2026-12/1_0.jpg"]
        })];
        let months = write_monthly_markdown(&dir, &posts).unwrap();
        assert_eq!(months, vec!["2026-12"]);
        let md = std::fs::read_to_string(dir.join("2026-12.md")).unwrap();
        assert!(md.contains("![](media/2026-12/1_0.jpg)"));
        assert!(!md.contains("../media/"));

        write_html_viewer(&dir, &posts, &HashMap::new()).unwrap();
        let data_js = std::fs::read_to_string(dir.join("posts_data.js")).unwrap();
        assert!(!data_js.contains("</script>"));
        assert!(dir.join("index.html").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
