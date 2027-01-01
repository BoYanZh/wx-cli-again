//! 表情包查询与离线备份导出（来自 `emoticon/emoticon.db`）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::ipc::Request;

use super::output::{print_value, resolve};
use super::sns_collect::detect_media_ext;
use super::transport;

const USER_AGENT: &str = "MicroMessenger Client";

pub fn cmd_emoticons(
    query: Option<String>,
    limit: usize,
    export_dir: Option<PathBuf>,
    json: bool,
) -> Result<()> {
    let resp = transport::send(Request::Emoticons { query, limit })?;
    let Some(out_dir) = export_dir else {
        return print_value(&resp.data, &resolve(json));
    };

    let summary = export_emoticons(&resp.data, &out_dir)?;
    print_value(&summary, &resolve(json))
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.chars().take(60).collect()
    }
}

fn export_emoticons(data: &Value, out_dir: &Path) -> Result<Value> {
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("创建表情导出目录失败: {}", out_dir.display()))?;
    let custom_dir = out_dir.join("custom");
    let icons_dir = out_dir.join("package_icons");
    std::fs::create_dir_all(&custom_dir)?;
    std::fs::create_dir_all(&icons_dir)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("初始化异步运行时失败")?;

    let (custom_dl, custom_skip, custom_fail, icon_dl, icon_skip, icon_fail) =
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(30))
                .build()?;

            let mut c_dl = 0usize;
            let mut c_sk = 0usize;
            let mut c_fl = 0usize;
            if let Some(items) = data.get("non_store").and_then(|v| v.as_array()) {
                for item in items {
                    let md5 = item.get("md5").and_then(|v| v.as_str()).unwrap_or("");
                    let url = item
                        .get("cdn_url")
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("thumb_url").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    if md5.is_empty() || !(url.starts_with("http://") || url.starts_with("https://"))
                    {
                        continue;
                    }
                    match download_image_if_missing(&client, url, &custom_dir, md5).await {
                        Ok(true) => c_dl += 1,
                        Ok(false) => c_sk += 1,
                        Err(_) => c_fl += 1,
                    }
                }
            }

            let mut i_dl = 0usize;
            let mut i_sk = 0usize;
            let mut i_fl = 0usize;
            if let Some(pkgs) = data.get("packages").and_then(|v| v.as_array()) {
                for pkg in pkgs {
                    let pkg_id = pkg.get("package_id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = pkg.get("name").and_then(|v| v.as_str()).unwrap_or(pkg_id);
                    let url = pkg.get("icon_url").and_then(|v| v.as_str()).unwrap_or("");
                    if url.is_empty() || !(url.starts_with("http://") || url.starts_with("https://"))
                    {
                        continue;
                    }
                    let stem = sanitize_filename(name);
                    match download_image_if_missing(&client, url, &icons_dir, &stem).await {
                        Ok(true) => i_dl += 1,
                        Ok(false) => i_sk += 1,
                        Err(_) => i_fl += 1,
                    }
                }
            }
            Ok::<_, anyhow::Error>((c_dl, c_sk, c_fl, i_dl, i_sk, i_fl))
        })?;

    let catalog_path = out_dir.join("emoticons.json");
    let tmp = out_dir.join("emoticons.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(data)?)?;
    std::fs::rename(&tmp, &catalog_path)?;

    Ok(json!({
        "output_dir": out_dir.to_string_lossy(),
        "catalog": catalog_path.to_string_lossy(),
        "total_packages": data.get("total_packages").and_then(|v| v.as_u64()).unwrap_or(0),
        "total_stickers": data.get("total_stickers").and_then(|v| v.as_u64()).unwrap_or(0),
        "total_non_store": data.get("total_non_store").and_then(|v| v.as_u64()).unwrap_or(0),
        "custom_downloaded": custom_dl,
        "custom_skipped": custom_skip,
        "custom_failed": custom_fail,
        "icons_downloaded": icon_dl,
        "icons_skipped": icon_skip,
        "icons_failed": icon_fail,
    }))
}

async fn download_image_if_missing(
    client: &reqwest::Client,
    url: &str,
    dir: &Path,
    stem: &str,
) -> Result<bool> {
    for ext in ["png", "jpg", "gif", "webp", "bmp"] {
        let p = dir.join(format!("{stem}.{ext}"));
        if let Ok(m) = std::fs::metadata(&p) {
            if m.is_file() && m.len() > 0 {
                return Ok(false);
            }
        }
    }
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("HTTP {}", resp.status());
    }
    let bytes = resp.bytes().await?;
    let ext = detect_media_ext(&bytes, false).unwrap_or("bin");
    if ext == "bin" {
        anyhow::bail!("无法识别的图片格式");
    }
    let target = dir.join(format!("{stem}.{ext}"));
    let tmp = dir.join(format!("{stem}.{ext}.part"));
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, &target)?;
    Ok(true)
}
