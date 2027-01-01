use anyhow::{Context, Result};
use chrono::{Local, TimeZone, Timelike};
use regex::Regex;
use roxmltree::{Document, Node};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use super::cache::{CacheMode, DbCache};
use super::meta::{derive_status, discover_unknown_shards, Meta};

/// 静态编译的 Msg 表名正则，避免在热路径中重复编译
fn msg_table_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^Msg_[0-9a-f]{32}$").unwrap())
}

/// 判定会话类型。返回值固定为 `group` / `official_account` / `folded` / `private` 之一。
///
/// 判据次序：
/// 1. `@chatroom` / 折叠入口特殊 username
/// 2. `contact.verify_flag` 非 0 —— 覆盖所有被微信官方打了认证标的账号，
///    包括 username 为 `wxid_*` 但实为公众号的情况（如"人物"），
///    以及品牌服务号 `cmb4008205555`、系统号 `qqsafe` / `mphelper` 等
/// 3. username 前缀兜底（`gh_*` / `biz_*` / `@*` 等）—— 在 contact 表未加载或没记录时
///    仍能给出正确结果
pub fn chat_type_of(username: &str, names: &Names) -> &'static str {
    if username.contains("@chatroom") {
        return "group";
    }
    if username == "brandsessionholder" || username == "@placeholder_foldgroup" {
        return "folded";
    }
    if names.is_verified(username) {
        return "official_account";
    }
    if username.starts_with("gh_") || username.starts_with("biz_") {
        return "official_account";
    }
    // `@` 开头的剩余 username（如 `@opencustomerservicemsg`）是微信内部系统账号，
    // 通常不落在 contact 表里，verify_flag 兜不住，按前缀兜底。
    if username.starts_with('@') {
        return "official_account";
    }
    "private"
}

#[derive(Clone, Default)]
struct ContactSearch {
    alias: String,
    nickname: String,
    nickname_pinyin: String,
    remark_pinyin: String,
    nickname_pinyin_initial: String,
    remark_pinyin_initial: String,
    description: String,
}

/// 联系人名称缓存
#[derive(Clone, Default)]
pub struct Names {
    contact_search: HashMap<String, ContactSearch>,
    pub friend_usernames: HashSet<String>,
    /// `contact/contact.db` 与 `-wal` 的 mtime 签名，用于自动感知联系人库变更
    pub contact_mtime_sig: (u64, u64),
    /// username -> display_name
    pub map: HashMap<String, String>,
    /// encrypt_username（如 v3_...@stranger）-> username，用于朋友圈陌生人作者反查显示名
    encrypt_to_uname: HashMap<String, String>,
    /// md5(username) -> username（用于从 Msg_<md5> 表名反推联系人）
    pub md5_to_uname: HashMap<String, String>,
    /// 消息 DB 的相对路径列表（message/message_N.db）
    pub msg_db_keys: Vec<String>,
    /// 公众号推送 DB 的相对路径列表（message/biz_message_N.db）
    pub biz_msg_db_keys: Vec<String>,
    /// username -> contact.verify_flag（0=真人，非 0 通常为公众号/服务号/认证账号）
    pub verify_flags: HashMap<String, i64>,
    /// 表情包 md5 (lowercase) -> 中文含义文案（来自 emoticon/emoticon.db）
    pub emoticon_captions: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct MessageShard {
    rel_key: String,
    path: std::path::PathBuf,
    table: String,
    max_ts: i64,
    cache_mode: CacheMode,
}

impl Names {
    pub fn display(&self, username: &str) -> String {
        if let Some(d) = self.map.get(username) {
            return d.clone();
        }
        if let Some(real_uname) = self.encrypt_to_uname.get(username) {
            if let Some(d) = self.map.get(real_uname) {
                return d.clone();
            }
        }
        username.to_string()
    }

    /// 是否被微信官方标了认证/服务号 flag。未在 contact 表中的 username 返回 false。
    pub fn is_verified(&self, username: &str) -> bool {
        self.verify_flags.get(username).copied().unwrap_or(0) != 0
    }
}

fn current_unknown_shards(db: &DbCache, names: &Names) -> Vec<String> {
    discover_unknown_shards(db.db_dir(), &names.msg_db_keys)
}

fn meta_for_shards(
    scanned: usize,
    shards: &[MessageShard],
    shard_hits: usize,
    unknown_shards: Vec<String>,
    session_last_timestamp: Option<i64>,
    windowed: bool,
    with_meta: bool,
    debug_source: bool,
) -> Meta {
    let latest = shards.first();
    let chat_latest_timestamp = latest.map(|s| s.max_ts);
    Meta {
        chat_latest_timestamp,
        chat_latest_db: latest.map(|s| s.rel_key.clone()),
        session_last_timestamp,
        shards_scanned: scanned,
        shards_hit: shard_hits,
        unknown_shards: unknown_shards.clone(),
        status: derive_status(
            chat_latest_timestamp,
            session_last_timestamp,
            &unknown_shards,
            windowed,
        ),
        per_shard_latest: if with_meta || debug_source {
            Some(
                shards
                    .iter()
                    .map(|s| (s.rel_key.clone(), s.max_ts))
                    .collect(),
            )
        } else {
            None
        },
        cache_mode_per_shard: if with_meta || debug_source {
            Some(
                shards
                    .iter()
                    .map(|s| (s.rel_key.clone(), s.cache_mode.as_str().to_string()))
                    .collect(),
            )
        } else {
            None
        },
        shard_paths: if debug_source {
            Some(
                shards
                    .iter()
                    .map(|s| (s.rel_key.clone(), s.path.to_string_lossy().into_owned()))
                    .collect(),
            )
        } else {
            None
        },
    }
}

fn meta_for_global_query(
    scanned: usize,
    hit: usize,
    unknown_shards: Vec<String>,
    windowed: bool,
    with_meta: bool,
    debug_source: bool,
    cache_modes: Option<HashMap<String, String>>,
    shard_paths: Option<HashMap<String, String>>,
) -> Meta {
    Meta {
        chat_latest_timestamp: None,
        chat_latest_db: None,
        session_last_timestamp: None,
        shards_scanned: scanned,
        shards_hit: hit,
        unknown_shards: unknown_shards.clone(),
        status: derive_status(None, None, &unknown_shards, windowed),
        per_shard_latest: if with_meta || debug_source {
            Some(HashMap::new())
        } else {
            None
        },
        cache_mode_per_shard: if with_meta || debug_source {
            cache_modes
        } else {
            None
        },
        shard_paths: if debug_source { shard_paths } else { None },
    }
}

async fn session_last_timestamp(db: &DbCache, username: &str) -> Option<i64> {
    let path = match db.get("session/session.db").await {
        Ok(Some(path)) => path,
        Ok(None) => return None,
        Err(e) => {
            eprintln!(
                "[freshness] skip session_last_timestamp {}: {}",
                username, e
            );
            return None;
        }
    };

    let username = username.to_string();
    let username_for_query = username.clone();
    match tokio::task::spawn_blocking(move || -> Result<Option<i64>> {
        let conn = Connection::open(&path)?;
        let ts = conn
            .query_row(
                "SELECT last_timestamp FROM SessionTable WHERE username = ?",
                [&username_for_query],
                |row| row.get::<_, i64>(0),
            )
            .ok();
        Ok(ts)
    })
    .await
    {
        Ok(Ok(ts)) => ts,
        Ok(Err(e)) => {
            eprintln!(
                "[freshness] skip session_last_timestamp {}: {}",
                username, e
            );
            None
        }
        Err(e) => {
            eprintln!(
                "[freshness] task error session_last_timestamp {}: {}",
                username, e
            );
            None
        }
    }
}

/// 加载联系人缓存（从 contact/contact.db）
pub async fn load_names(db: &DbCache) -> Result<Names> {
    // 先记录源文件 mtime 签名，再读取；若读取期间微信写入新变更，下次请求会检测到更新。
    let contact_mtime_sig = db.source_mtime_sig("contact/contact.db");
    let path = db.get("contact/contact.db").await?;
    let mut map = HashMap::new();
    let mut encrypt_to_uname = HashMap::new();
    let mut verify_flags: HashMap<String, i64> = HashMap::new();
    let mut friend_usernames = HashSet::new();
    let mut contact_search = HashMap::new();
    if let Some(p) = path {
        let p2 = p.clone();
        let rows = tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&p2).context("打开 contact.db 失败")?;
            let mut stmt = conn.prepare(
                "SELECT username, nick_name, remark, verify_flag,
                    (flag & 1) != 0 AND delete_flag = 0, alias, quan_pin, remark_quan_pin,
                    pin_yin_initial, remark_pin_yin_initial, encrypt_username, description
                    FROM contact",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        ContactSearch {
                            nickname: row.get(1).unwrap_or_default(),
                            alias: row.get(5).unwrap_or_default(),
                            nickname_pinyin: row.get(6).unwrap_or_default(),
                            remark_pinyin: row.get(7).unwrap_or_default(),
                            nickname_pinyin_initial: row.get(8).unwrap_or_default(),
                            remark_pinyin_initial: row.get(9).unwrap_or_default(),
                            description: row.get(11).unwrap_or_default(),
                        },
                        row.get::<_, String>(2).unwrap_or_default(),
                        row.get::<_, i64>(3).unwrap_or(0),
                        row.get::<_, bool>(4).unwrap_or(false),
                        row.get::<_, String>(10).unwrap_or_default(),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>(rows)
        })
        .await??;

        for (uname, fields, remark, vf, is_friend, enc_uname) in rows {
            if is_friend {
                friend_usernames.insert(uname.clone());
            }
            if !enc_uname.is_empty() {
                encrypt_to_uname.insert(enc_uname, uname.clone());
            }
            let display = if !remark.is_empty() {
                remark
            } else if !fields.nickname.is_empty() {
                fields.nickname.clone()
            } else {
                uname.clone()
            };
            verify_flags.insert(uname.clone(), vf);
            contact_search.insert(uname.clone(), fields);
            map.insert(uname, display);
        }
    }

    let md5_to_uname: HashMap<String, String> = map
        .keys()
        .map(|u| (format!("{:x}", md5::compute(u.as_bytes())), u.clone()))
        .collect();

    // 顺带从 emoticon/emoticon.db 加载表情文案映射（最佳努力，缺库或无 key 不影响启动）
    let emoticon_captions = load_emoticon_captions(db).await;

    Ok(Names {
        contact_search,
        friend_usernames,
        contact_mtime_sig,
        map,
        encrypt_to_uname,
        md5_to_uname,
        msg_db_keys: Vec::new(),
        biz_msg_db_keys: Vec::new(),
        verify_flags,
        emoticon_captions,
    })
}

async fn load_emoticon_captions(db: &DbCache) -> HashMap<String, String> {
    let Ok(Some(path)) = db.get("emoticon/emoticon.db").await else {
        return HashMap::new();
    };
    tokio::task::spawn_blocking(move || {
        let mut out = HashMap::new();
        let Ok(conn) = Connection::open(&path) else {
            return out;
        };
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5_, caption_ FROM kStoreEmoticonCaptionsTable WHERE caption_ != ''",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for row in rows.flatten() {
                    let cap = row.1.trim();
                    if !cap.is_empty() {
                        out.entry(row.0.to_ascii_lowercase())
                            .or_insert_with(|| cap.to_string());
                    }
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5, caption FROM kNonStoreEmoticonTable WHERE caption != ''",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for row in rows.flatten() {
                    let cap = row.1.trim();
                    if !cap.is_empty() {
                        out.entry(row.0.to_ascii_lowercase())
                            .or_insert_with(|| cap.to_string());
                    }
                }
            }
        }
        out
    })
    .await
    .unwrap_or_default()
}

/// 查询最近会话列表（含未读数、草稿、隐藏状态）
pub async fn q_sessions(
    db: &DbCache,
    names: &Names,
    limit: usize,
    drafts_only: bool,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    let path = db
        .get("session/session.db")
        .await?
        .context("无法解密 session.db")?;

    let path2 = path.clone();
    let limit_val = limit;
    let rows: Vec<(String, i64, Vec<u8>, i64, i64, String, String, String, i64)> =
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&path2)?;
            let sql = if drafts_only {
                "SELECT username, unread_count, summary, last_timestamp,
                        last_msg_type, last_msg_sender, last_sender_display_name,
                        draft, is_hidden
                 FROM SessionTable
                 WHERE draft != ''
                 ORDER BY last_timestamp DESC LIMIT ?"
            } else {
                "SELECT username, unread_count, summary, last_timestamp,
                        last_msg_type, last_msg_sender, last_sender_display_name,
                        draft, is_hidden
                 FROM SessionTable
                 WHERE last_timestamp > 0
                 ORDER BY last_timestamp DESC LIMIT ?"
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt
                .query_map([limit_val as i64], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1).unwrap_or(0),
                        get_content_bytes(row, 2),
                        row.get::<_, i64>(3).unwrap_or(0),
                        row.get::<_, i64>(4).unwrap_or(0),
                        row.get::<_, String>(5).unwrap_or_default(),
                        row.get::<_, String>(6).unwrap_or_default(),
                        row.get::<_, String>(7).unwrap_or_default(),
                        row.get::<_, i64>(8).unwrap_or(0),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>(rows)
        })
        .await??;

    let mut results = Vec::new();
    let mut group_nickname_cache: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (username, unread, summary_bytes, ts, msg_type, sender, sender_name, draft, is_hidden) in
        rows
    {
        let display = names.display(&username);
        let chat_type = chat_type_of(&username, names);
        let is_group = chat_type == "group";

        // 尝试 zstd 解压 summary
        let summary = decompress_or_str(&summary_bytes);
        let summary = strip_group_prefix(&summary);

        let sender_display = if is_group && !sender.is_empty() {
            if !group_nickname_cache.contains_key(&username) {
                let nicknames = load_group_nicknames(db, &username)
                    .await
                    .unwrap_or_default();
                group_nickname_cache.insert(username.clone(), nicknames);
            }
            let empty = HashMap::new();
            let group_nicknames = group_nickname_cache.get(&username).unwrap_or(&empty);
            sender_display(&sender, &sender_name, &names.map, group_nicknames)
        } else {
            String::new()
        };

        let mut row = json!({
            "chat": display,
            "username": username,
            "is_group": is_group,
            "chat_type": chat_type,
            "unread": unread,
            "last_msg_type": fmt_type(msg_type),
            "last_sender": sender_display,
            "summary": summary,
            "timestamp": ts,
            "time": fmt_time(ts, "%m-%d %H:%M"),
        });
        if !draft.is_empty() {
            row["draft"] = Value::String(draft);
        }
        if is_hidden != 0 {
            row["is_hidden"] = Value::Bool(true);
        }
        results.push(row);
    }
    let latest_ts = results
        .first()
        .and_then(|v| v.get("timestamp"))
        .and_then(|v| v.as_i64());
    let unknown_shards = current_unknown_shards(db, names);
    let meta = Meta {
        chat_latest_timestamp: latest_ts,
        chat_latest_db: latest_ts.map(|_| "session/session.db".to_string()),
        session_last_timestamp: None,
        shards_scanned: 0,
        shards_hit: 0,
        unknown_shards: unknown_shards.clone(),
        status: derive_status(latest_ts, None, &unknown_shards, false),
        per_shard_latest: if with_meta || debug_source {
            Some(HashMap::new())
        } else {
            None
        },
        cache_mode_per_shard: None,
        shard_paths: None,
    };
    Ok(json!({ "sessions": results, "meta": meta }))
}

/// 查询聊天记录
pub async fn q_history(
    db: &DbCache,
    names: &Names,
    chat: &str,
    limit: usize,
    offset: usize,
    since: Option<i64>,
    until: Option<i64>,
    // 游标：create_time 严格小于该值（向更旧翻页）
    after_ts: Option<i64>,
    // 游标：create_time 严格大于该值（向更新翻页）
    before_ts: Option<i64>,
    msg_type: Option<i64>,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    let username =
        resolve_username(chat, names)?.with_context(|| format!("找不到联系人: {}", chat))?;
    let display = names.display(&username);
    let chat_type = chat_type_of(&username, names);
    let is_group = chat_type == "group";

    // after_ts/before_ts 收紧时间窗，便于分片路由跳过无关库
    let eff_since = match (since, before_ts) {
        (Some(s), Some(b)) => Some(s.max(b.saturating_add(1))),
        (s, None) => s,
        (None, Some(b)) => Some(b.saturating_add(1)),
    };
    let eff_until = match (until, after_ts) {
        (Some(u), Some(a)) => Some(u.min(a.saturating_sub(1))),
        (u, None) => u,
        (None, Some(a)) => Some(a.saturating_sub(1)),
    };

    // 按时间路由分片：避免为「最近 N 条」解密全部 message_*.db
    let (shards, scanned) = find_msg_shards(db, names, &username, eff_since, eff_until).await?;
    if shards.is_empty() {
        anyhow::bail!("找不到 {} 的消息记录", display);
    }

    let mut all_msgs: Vec<Value> = Vec::new();
    let mut shard_hits = 0usize;
    let group_nicknames = if is_group {
        load_group_nicknames(db, &username)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };
    let needed = offset.saturating_add(limit);
    // 无时间窗/类型过滤时，可按分片 max_ts 做安全早停（见 history_can_early_stop）
    let allow_early_stop = since.is_none()
        && until.is_none()
        && before_ts.is_none()
        && after_ts.is_none()
        && msg_type.is_none();
    for (idx, shard) in shards.iter().enumerate() {
        let rel = shard.rel_key.clone();
        let tname = shard.table.clone();
        let uname = username.clone();
        let is_group2 = is_group;
        let names_map = names.map.clone();
        let emoticon_captions = names.emoticon_captions.clone();
        let group_nicknames2 = group_nicknames.clone();
        let since2 = eff_since;
        let until2 = eff_until;
        let after2 = after_ts;
        let before2 = before_ts;
        let limit2 = limit;
        let offset2 = offset;

        let opened = match db.open_query_conn(&rel).await? {
            Some(v) => v,
            None => continue,
        };
        let (conn, _mode) = opened;

        let msgs: Vec<Value> = tokio::task::spawn_blocking(move || {
            let per_db_cap = offset2 + limit2;
            query_messages_conn(
                &conn,
                &tname,
                &uname,
                is_group2,
                &names_map,
                &group_nicknames2,
                Some(&emoticon_captions),
                since2,
                until2,
                after2,
                before2,
                msg_type,
                per_db_cap,
                0,
            )
        })
        .await??;

        if !msgs.is_empty() {
            shard_hits += 1;
        }
        all_msgs.extend(msgs);

        if allow_early_stop {
            all_msgs.sort_by_key(|m| std::cmp::Reverse(m["timestamp"].as_i64().unwrap_or(0)));
            all_msgs.truncate(needed.max(1));
            let top_min = all_msgs
                .iter()
                .filter_map(|m| m["timestamp"].as_i64())
                .min();
            let next_max = shards.get(idx + 1).map(|s| s.max_ts);
            if history_can_early_stop(needed, all_msgs.len(), top_min, next_max) {
                break;
            }
        }
    }

    all_msgs.sort_by_key(|m| std::cmp::Reverse(m["timestamp"].as_i64().unwrap_or(0)));
    let paged: Vec<Value> = all_msgs.into_iter().skip(offset).take(limit).collect();
    let mut paged = paged;
    paged.sort_by_key(|m| m["timestamp"].as_i64().unwrap_or(0));
    let windowed = offset > 0
        || since.is_some()
        || until.is_some()
        || after_ts.is_some()
        || before_ts.is_some()
        || msg_type.is_some();
    let unknown_shards = current_unknown_shards(db, names);
    let session_ts = session_last_timestamp(db, &username).await;
    let meta = meta_for_shards(
        scanned,
        &shards,
        shard_hits,
        unknown_shards,
        session_ts,
        windowed,
        with_meta,
        debug_source,
    );

    Ok(json!({
        "chat": display,
        "username": username,
        "is_group": is_group,
        "chat_type": chat_type,
        "count": paged.len(),
        "messages": paged,
        "meta": meta,
    }))
}

/// history 跨分片早停：堆已满 `needed` 且下一分片 max_ts 严格小于堆内最旧消息。
///
/// 若 `next_shard_max_ts` 为 None（无更多分片），可停。
/// 重叠时间窗时禁止「凑够条数就停」，否则会丢掉仍可能进入 top-N 的消息。
pub(crate) fn history_can_early_stop(
    needed: usize,
    collected_count: usize,
    collected_top_min_ts: Option<i64>,
    next_shard_max_ts: Option<i64>,
) -> bool {
    if collected_count < needed {
        return false;
    }
    let Some(min_ts) = collected_top_min_ts else {
        return false;
    };
    match next_shard_max_ts {
        None => true,
        Some(next_max) => next_max < min_ts,
    }
}

/// timeline 最多拉多少会话（按 last_timestamp 降序），避免 200×history。
pub(crate) fn timeline_session_cap(needed: usize) -> usize {
    needed.saturating_mul(2).clamp(8, 48)
}

/// 每个会话最多取几条（history limit）。
pub(crate) fn timeline_per_chat(needed: usize) -> usize {
    (needed / 2).clamp(10, 80)
}

/// 全局堆已满 `needed` 条，且剩余会话的 last_timestamp 都严格小于堆内最旧消息 → 可早停。
pub(crate) fn timeline_can_early_stop(
    needed: usize,
    collected_count: usize,
    top_needed_min_ts: Option<i64>,
    remaining_sessions_max_last_ts: i64,
) -> bool {
    if collected_count < needed {
        return false;
    }
    let Some(min_ts) = top_needed_min_ts else {
        return false;
    };
    // 更冷会话不可能再贡献进 top-needed（按 create_time 排序）
    remaining_sessions_max_last_ts < min_ts
}

/// 从已收集消息中取时间最新的 `needed` 条的最小 timestamp（用于早停判定）。
pub(crate) fn timeline_top_needed_min_ts(timestamps: &[i64], needed: usize) -> Option<i64> {
    if needed == 0 || timestamps.is_empty() {
        return None;
    }
    let mut ts: Vec<i64> = timestamps.to_vec();
    ts.sort_by_key(|t| std::cmp::Reverse(*t));
    if ts.len() < needed {
        return None;
    }
    ts.into_iter().take(needed).min()
}

/// 跨会话时间线：按时间合并多会话消息（适合日报 / Agent 记忆补全）。
pub async fn q_timeline(
    db: &DbCache,
    names: &Names,
    limit: usize,
    offset: usize,
    since: Option<i64>,
    until: Option<i64>,
    after_ts: Option<i64>,
    msg_type: Option<i64>,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    let needed = offset.saturating_add(limit).max(limit);
    let sess_cap = timeline_session_cap(needed);
    let per_chat = timeline_per_chat(needed);

    // 1) 取最近会话作候选（有 cap，不扫 200）
    let sess = q_sessions(db, names, sess_cap, false, false, false).await?;
    let mut sessions = sess
        .get("sessions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    // 热会话优先，便于早停
    sessions.sort_by_key(|s| {
        std::cmp::Reverse(s.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0))
    });
    if sessions.len() > sess_cap {
        sessions.truncate(sess_cap);
    }

    let mut all: Vec<Value> = Vec::new();
    let mut sessions_queried = 0usize;

    for (idx, s) in sessions.iter().enumerate() {
        let uname = s.get("username").and_then(|v| v.as_str()).unwrap_or("");
        if uname.is_empty() {
            continue;
        }
        let last = s.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        if let Some(s0) = since {
            if last > 0 && last < s0 {
                continue;
            }
        }
        if let Some(u0) = until {
            // session last 远早于 until 仍可能有消息落在窗内；仅跳过 last 明确晚于 until 之后全无
            let _ = u0;
        }

        sessions_queried += 1;
        match q_history(
            db,
            names,
            uname,
            per_chat,
            0,
            since,
            until,
            after_ts,
            None,
            msg_type,
            false,
            false,
        )
        .await
        {
            Ok(hist) => {
                let chat = hist
                    .get("chat")
                    .and_then(|v| v.as_str())
                    .unwrap_or(uname)
                    .to_string();
                let is_group = hist
                    .get("is_group")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(msgs) = hist.get("messages").and_then(|m| m.as_array()) {
                    for m in msgs {
                        let mut row = m.clone();
                        if let Some(obj) = row.as_object_mut() {
                            obj.insert("chat".into(), json!(chat.clone()));
                            obj.insert("username".into(), json!(uname));
                            obj.insert("is_group".into(), json!(is_group));
                            obj.insert(
                                "chat_type".into(),
                                json!(chat_type_of(uname, names)),
                            );
                        }
                        all.push(row);
                    }
                }
            }
            Err(_) => continue,
        }

        // 早停：堆内 top-needed 已满，且更冷会话 last_ts 进不了堆
        let ts: Vec<i64> = all
            .iter()
            .filter_map(|m| m["timestamp"].as_i64())
            .collect();
        let top_min = timeline_top_needed_min_ts(&ts, needed);
        let remaining_max = sessions
            .iter()
            .skip(idx + 1)
            .filter_map(|s| s.get("timestamp").and_then(|v| v.as_i64()))
            .max()
            .unwrap_or(0);
        if timeline_can_early_stop(needed, ts.len(), top_min, remaining_max) {
            break;
        }
    }

    all.sort_by_key(|m| std::cmp::Reverse(m["timestamp"].as_i64().unwrap_or(0)));
    let paged: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
    let mut paged = paged;
    paged.sort_by_key(|m| m["timestamp"].as_i64().unwrap_or(0));

    let mut out = json!({
        "count": paged.len(),
        "messages": paged,
    });
    if with_meta || debug_source {
        out["meta"] = json!({
            "source": "timeline",
            "sessions_considered": sessions.len(),
            "sessions_queried": sessions_queried,
            "session_cap": sess_cap,
            "per_chat": per_chat,
        });
    }
    Ok(out)
}

/// 通过 message_fts.db 的 `*_content` 表做关键词搜索（不依赖 MMFtsTokenizer）。
///
/// 列布局：c0=acontent, c1=message_local_id, c2=sort_seq, c3=local_type,
/// c4=session_id, c5=sender_id, c6=create_time
async fn search_via_fts(
    db: &DbCache,
    names: &Names,
    keyword: &str,
    filter_unames: Option<&[String]>,
    limit: usize,
    since: Option<i64>,
    until: Option<i64>,
) -> Result<Option<Value>> {
    const FTS_REL: &str = "message/message_fts.db";
    if db.key_hex(FTS_REL).is_none() {
        return Ok(None);
    }
    let Some((conn, _mode)) = db.open_query_conn(FTS_REL).await? else {
        return Ok(None);
    };

    let filter_unames: Option<Vec<String>> = match filter_unames {
        Some([]) => {
            return Ok(Some(json!({
                "keyword": keyword,
                "count": 0,
                "results": [],
            })));
        }
        Some(list) => Some(list.to_vec()),
        None => None,
    };

    let kw = keyword.to_string();
    let since2 = since;
    let until2 = until;
    let limit2 = limit;
    let names_map = names.map.clone();

    let results: Vec<Value> = tokio::task::spawn_blocking(move || {
        // name2id: rowid -> username 与 username -> rowid（session filter）
        let mut id2name: HashMap<i64, String> = HashMap::new();
        let mut name2id: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT rowid, username FROM name2id")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows.flatten() {
                name2id.insert(row.1.clone(), row.0);
                id2name.insert(row.0, row.1);
            }
        }

        let session_filter: Option<HashSet<i64>> = if let Some(ref unames) = filter_unames {
            let mut ids = HashSet::new();
            for uname in unames {
                if let Some(id) = name2id.get(uname) {
                    ids.insert(*id);
                }
            }
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            Some(ids)
        } else {
            None
        };

        let like = format!("%{}%", escape_like_pattern(&kw));
        let content_tables = [
            "message_fts_v4_0_content",
            "message_fts_v4_1_content",
            "message_fts_v4_2_content",
            "message_fts_v4_3_content",
        ];
        let mut hits: Vec<(i64, i64, i64, i64, i64, String)> = Vec::new();
        // (create_time, sort_seq, session_id, sender_id, local_type, snippet)

        // session filter 必须进 SQL：LIMIT 在 filter 之前会导致 --in CHAT 结果不全
        let session_ids: Option<Vec<i64>> =
            session_filter.as_ref().map(|s| s.iter().copied().collect());

        for table in content_tables {
            let exists: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
                    [table],
                    |r| r.get::<_, i64>(0),
                )
                .is_ok();
            if !exists {
                continue;
            }
            let mut clauses = vec!["c0 LIKE ? ESCAPE '\\'".to_string()];
            let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            params.push(Box::new(like.clone()));
            if let Some(s) = since2 {
                clauses.push("c6 >= ?".into());
                params.push(Box::new(s));
            }
            if let Some(u) = until2 {
                clauses.push("c6 <= ?".into());
                params.push(Box::new(u));
            }
            if let Some(ref ids) = session_ids {
                if ids.is_empty() {
                    continue;
                }
                let ph: Vec<&str> = ids.iter().map(|_| "?").collect();
                clauses.push(format!("c4 IN ({})", ph.join(",")));
                for id in ids {
                    params.push(Box::new(*id));
                }
            }
            let sql = format!(
                "SELECT c0, c1, c2, c3, c4, c5, c6 FROM [{}] WHERE {} ORDER BY c6 DESC LIMIT ?",
                table,
                clauses.join(" AND ")
            );
            // 多 content 表时多取一些，最终再 truncate
            params.push(Box::new((limit2 * 4) as i64));
            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_ref.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, i64>(1).unwrap_or(0),
                    r.get::<_, i64>(2).unwrap_or(0),
                    r.get::<_, i64>(3).unwrap_or(0),
                    r.get::<_, i64>(4).unwrap_or(0),
                    r.get::<_, i64>(5).unwrap_or(0),
                    r.get::<_, i64>(6).unwrap_or(0),
                ))
            })?;
            for row in rows.flatten() {
                let (snippet, _local_id, sort_seq, local_type, session_id, sender_id, create_time) =
                    row;
                hits.push((
                    create_time,
                    sort_seq,
                    session_id,
                    sender_id,
                    local_type,
                    snippet,
                ));
            }
        }

        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        hits.truncate(limit2);

        let mut out = Vec::new();
        for (ts, _sort_seq, session_id, sender_id, local_type, snippet) in hits {
            let talker = id2name
                .get(&session_id)
                .cloned()
                .unwrap_or_else(|| format!("session:{}", session_id));
            let sender_u = id2name.get(&sender_id).cloned().unwrap_or_default();
            let display = names_map
                .get(&talker)
                .cloned()
                .unwrap_or_else(|| talker.clone());
            let sender_display = if sender_u.is_empty() {
                String::new()
            } else {
                names_map
                    .get(&sender_u)
                    .cloned()
                    .unwrap_or_else(|| sender_u.clone())
            };
            let mut row = json!({
                "timestamp": ts,
                "time": fmt_time(ts, "%Y-%m-%d %H:%M"),
                "chat": display,
                "username": talker,
                "sender": sender_display,
                "content": snippet,
                "type": fmt_type(local_type),
                "source": "message_fts",
            });
            // FTS 片段无完整 XML 时 appmsg_type 可能缺失；type_code/type_id 仍可机读
            attach_type_fields(&mut row, local_type, &snippet);
            out.push(row);
        }
        Ok::<_, anyhow::Error>(out)
    })
    .await??;

    Ok(Some(json!({
        "keyword": keyword,
        "count": results.len(),
        "results": results,
    })))
}

/// 搜索消息
pub async fn q_search(
    db: &DbCache,
    names: &Names,
    keyword: &str,
    chats: Option<Vec<String>>,
    limit: usize,
    since: Option<i64>,
    until: Option<i64>,
    msg_type: Option<i64>,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    // 统一在入口解析 --in 聊天对象，避免找不到联系人时静默返回空，也避免 alias 冲突触发无意义的 FTS 回退日志
    let resolved_chats: Option<Vec<String>> = match chats {
        Some(list) => {
            let mut unames = Vec::with_capacity(list.len());
            for chat in &list {
                let uname = resolve_username(chat, names)?
                    .with_context(|| format!("找不到联系人: {}", chat))?;
                if !unames.contains(&uname) {
                    unames.push(uname);
                }
            }
            Some(unames)
        }
        None => None,
    };

    // 优先走 message_fts.db 的 content 表（LIKE），避免解密/扫描所有 message_N
    // 自定义 tokenizer 的 MATCH 路径需要 MMFtsTokenizer，这里用 content 表兜底。
    if msg_type.is_none() {
        match search_via_fts(
            db,
            names,
            keyword,
            resolved_chats.as_deref(),
            limit,
            since,
            until,
        )
        .await
        {
            Ok(Some(mut v)) => {
                // Agent-first：与 history/new_messages 一样始终带完整 freshness meta，
                // 避免 FTS 快路径静默丢掉 unknown_shards / status。
                let unknown_shards = current_unknown_shards(db, names);
                let windowed = since.is_some() || until.is_some() || resolved_chats.is_some();
                let hit = v.get("count").and_then(|c| c.as_u64()).unwrap_or(0) as usize;
                let meta = meta_for_global_query(
                    1,
                    if hit > 0 { 1 } else { 0 },
                    unknown_shards,
                    windowed,
                    with_meta,
                    debug_source,
                    Some(HashMap::from([(
                        "message/message_fts.db".into(),
                        "online_or_cache".into(),
                    )])),
                    None,
                );
                if let Some(obj) = v.as_object_mut() {
                    let mut meta_v = serde_json::to_value(&meta).unwrap_or(json!({}));
                    if let Some(m) = meta_v.as_object_mut() {
                        m.insert("source".into(), json!("message_fts"));
                        m.insert("mode".into(), json!("fts_content_like"));
                    }
                    obj.insert("meta".into(), meta_v);
                }
                return Ok(v);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("[search] FTS 路径失败，回退全库扫描: {:#}", e);
            }
        }
    }

    let mut targets: Vec<(String, String, String, String, String)> = Vec::new(); // (rel_key, path, table, display, uname)
    let mut scanned_rel_keys: HashSet<String> = HashSet::new();
    let mut cache_modes: HashMap<String, String> = HashMap::new();
    let mut shard_paths: HashMap<String, String> = HashMap::new();

    if let Some(unames) = resolved_chats {
        for uname in &unames {
            let (shards, _) = find_msg_shards(db, names, uname, None, None).await?;
            for shard in shards {
                scanned_rel_keys.insert(shard.rel_key.clone());
                cache_modes
                    .insert(shard.rel_key.clone(), shard.cache_mode.as_str().to_string());
                shard_paths.insert(
                    shard.rel_key.clone(),
                    shard.path.to_string_lossy().into_owned(),
                );
                targets.push((
                    shard.rel_key,
                    shard.path.to_string_lossy().into_owned(),
                    shard.table,
                    names.display(uname),
                    uname.clone(),
                ));
            }
        }
    } else {
        // 全局搜索回退：遍历所有消息 DB（优先 online open）
        for rel_key in &names.msg_db_keys {
            let opened = match db.open_query_conn(rel_key).await? {
                Some(v) => v,
                None => continue,
            };
            let (conn, mode) = opened;
            scanned_rel_keys.insert(rel_key.clone());
            cache_modes.insert(rel_key.clone(), mode.as_str().to_string());
            let path_label = db.source_path(rel_key).to_string_lossy().into_owned();
            shard_paths.insert(rel_key.clone(), path_label.clone());
            let md5_lookup = names.md5_to_uname.clone();
            let names_map = names.map.clone();
            let rel_key2 = rel_key.clone();
            let path_label2 = path_label.clone();

            let table_targets: Vec<(String, String, String, String, String)> =
                match tokio::task::spawn_blocking(move || {
                    let mut stmt = conn.prepare(
                        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'",
                    )?;
                    let table_names: Vec<String> = stmt
                        .query_map([], |row| row.get(0))?
                        .filter_map(|r| r.ok())
                        .collect();

                    let re = msg_table_re();
                    let mut result = Vec::new();
                    for tname in table_names {
                        if !re.is_match(&tname) {
                            continue;
                        }
                        let hash = &tname[4..];
                        let uname = md5_lookup.get(hash).cloned().unwrap_or_default();
                        let display = if uname.is_empty() {
                            String::new()
                        } else {
                            names_map
                                .get(&uname)
                                .cloned()
                                .unwrap_or_else(|| uname.clone())
                        };
                        result.push((
                            rel_key2.clone(),
                            path_label2.clone(),
                            tname,
                            display,
                            uname,
                        ));
                    }
                    Ok::<_, anyhow::Error>(result)
                })
                .await
                {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => {
                        eprintln!("[search] skip DB {}: {}", rel_key, e);
                        continue;
                    }
                    Err(e) => {
                        eprintln!("[search] task error {}: {}", rel_key, e);
                        continue;
                    }
                };

            targets.extend(table_targets);
        }
    }

    // 按 db_path 分组
    let mut by_path: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    let mut path_to_rel_key: HashMap<String, String> = HashMap::new();
    for (rel_key, p, t, d, u) in targets {
        path_to_rel_key.insert(p.clone(), rel_key);
        by_path.entry(p).or_default().push((t, d, u));
    }

    let mut group_usernames = HashSet::new();
    for table_list in by_path.values() {
        for (_, _, uname) in table_list {
            if uname.contains("@chatroom") {
                group_usernames.insert(uname.clone());
            }
        }
    }
    let group_nicknames_by_chat = load_group_nickname_maps(db, group_usernames)
        .await
        .unwrap_or_default();
    let group_nicknames_by_chat = Arc::new(group_nicknames_by_chat);

    // 多个 message_*.db 之间没有数据依赖，并发解密 + 查询。每个 DB 内部仍按
    // table 串行（共享同一 sqlite Connection 不能跨线程移动）。原版本是 N 个 DB
    // 串行 await，活跃账号上 N 个分片要轮 N 次磁盘 IO；现在 JoinSet 把它们一次
    // 全部 dispatch 到 blocking pool，整体 latency 退化为单 DB 慢路径。
    let kw = keyword.to_string();
    let mut join_set: tokio::task::JoinSet<Result<(String, Vec<Value>)>> =
        tokio::task::JoinSet::new();
    for (db_path, table_list) in by_path {
        let Some(rel_key) = path_to_rel_key.get(&db_path).cloned() else {
            continue;
        };
        let Some((conn, _)) = db.open_query_conn(&rel_key).await? else {
            continue;
        };
        let kw2 = kw.clone();
        let since2 = since;
        let until2 = until;
        let limit2 = limit * 3;
        let names_map2 = names.map.clone();
        let emoticon_captions2 = names.emoticon_captions.clone();
        let group_nicknames_by_chat2 = Arc::clone(&group_nicknames_by_chat);
        let db_path_for_log = db_path.clone();

        join_set.spawn_blocking(move || {
            let mut all = Vec::new();
            let empty_group_nicknames = HashMap::new();
            for (tname, display, uname) in &table_list {
                let is_group = uname.contains("@chatroom");
                let group_nicknames = group_nicknames_by_chat2
                    .get(uname)
                    .unwrap_or(&empty_group_nicknames);
                match search_in_table_with_captions(
                    &conn,
                    tname,
                    &uname,
                    is_group,
                    &names_map2,
                    group_nicknames,
                    Some(&emoticon_captions2),
                    &kw2,
                    since2,
                    until2,
                    msg_type,
                    limit2,
                ) {
                    Ok(rows) => {
                        for mut row in rows {
                            if row
                                .get("chat")
                                .map(|v| v.as_str().unwrap_or(""))
                                .unwrap_or("")
                                .is_empty()
                            {
                                if let Some(obj) = row.as_object_mut() {
                                    obj.insert(
                                        "chat".into(),
                                        serde_json::Value::String(if display.is_empty() {
                                            tname.clone()
                                        } else {
                                            display.clone()
                                        }),
                                    );
                                }
                            }
                            all.push(row);
                        }
                    }
                    Err(e) => eprintln!(
                        "[search] skip table {} (db={}): {}",
                        tname, db_path_for_log, e
                    ),
                }
            }
            Ok((db_path_for_log, all))
        });
    }

    let mut results: Vec<Value> = Vec::new();
    let mut hit_rel_keys: HashSet<String> = HashSet::new();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((db_path, rows))) => {
                if !rows.is_empty() {
                    if let Some(rel_key) = path_to_rel_key.get(&db_path) {
                        hit_rel_keys.insert(rel_key.clone());
                    }
                }
                results.extend(rows)
            }
            Ok(Err(e)) => eprintln!("[search] skip DB: {}", e),
            Err(e) => eprintln!("[search] task error: {}", e),
        }
    }

    results.sort_by_key(|r| std::cmp::Reverse(r["timestamp"].as_i64().unwrap_or(0)));
    let paged: Vec<Value> = results.into_iter().take(limit).collect();
    let unknown_shards = current_unknown_shards(db, names);
    // 全局搜索 / keyword 过滤天然是窗口化结果，没有稳定的 chat-level latest baseline，
    // 不参与 stale 推导；这里只保留 unknown_shards 这类 daemon 全局健康信号。
    let meta = meta_for_global_query(
        scanned_rel_keys.len(),
        hit_rel_keys.len(),
        unknown_shards,
        true,
        with_meta,
        debug_source,
        Some(cache_modes),
        Some(shard_paths),
    );
    Ok(json!({ "keyword": keyword, "count": paged.len(), "results": paged, "meta": meta }))
}

// 一些微信内置账号也带有好友标记。
fn is_builtin_contact(username: &str) -> bool {
    matches!(username, "filehelper" | "weixin" | "fmessage" | "medianote" | "floatbottle"
        | "newsapp" | "weibo" | "qqmail" | "tmessage" | "qmessage" | "qqsync" | "qqfriend"
        | "feedsapp" | "voiceinputapp" | "masssendapp" | "notification_messages")
}

/// 默认只列好友，--all 保留原有的全部私人联系人范围。
pub async fn q_contacts(names: &Names, query: Option<&str>, limit: usize, all: bool) -> Result<Value> {
    let needle = query.map(str::to_lowercase);
    let empty = ContactSearch::default();
    let mut contacts: Vec<Value> = names
        .map
        .iter()
        .filter(|(u, _)| chat_type_of(u, names) == "private")
        .filter(|(u, _)| all || (names.friend_usernames.contains(*u) && !is_builtin_contact(u)))
        .filter_map(|(u, d)| {
            let fields = names.contact_search.get(u).unwrap_or(&empty);
            if let Some(q) = &needle {
                // 有备注时 display 是备注，仍需独立匹配原昵称、全拼及拼音首字母。
                let values = [
                    u,
                    d,
                    &fields.alias,
                    &fields.nickname,
                    &fields.nickname_pinyin,
                    &fields.remark_pinyin,
                    &fields.nickname_pinyin_initial,
                    &fields.remark_pinyin_initial,
                    &fields.description,
                ];
                if !values.iter().any(|s| s.to_lowercase().contains(q)) {
                    return None;
                }
            }
            let mut item = serde_json::Map::new();
            item.insert("username".into(), json!(u));
            item.insert("display".into(), json!(d));
            if !fields.alias.is_empty() {
                item.insert("alias".into(), json!(fields.alias));
            }
            if !fields.nickname.is_empty() && fields.nickname != *d {
                item.insert("nickname".into(), json!(fields.nickname));
            }
            if !fields.description.is_empty() {
                item.insert("description".into(), json!(fields.description));
            }
            Some(Value::Object(item))
        })
        .collect();

    contacts.sort_by(|a, b| {
        a["display"]
            .as_str()
            .unwrap_or("")
            .cmp(b["display"].as_str().unwrap_or(""))
    });

    let total = contacts.len();
    contacts.truncate(limit);
    Ok(json!({ "contacts": contacts, "total": total }))
}

#[cfg(test)]
#[tokio::test]
async fn contacts_match_alias_nickname_and_pinyin_even_with_a_remark() {
    let mut names = Names::default();
    let id = "wxid_example";
    names.map.insert(id.into(), "李明".into());
    names.friend_usernames.insert(id.into());
    let nickname_pinyin = "XIAOWANG".into();
    names.contact_search.insert(id.into(), ContactSearch {
        alias: "TestA0".into(),
        nickname: "小王".into(),
        nickname_pinyin,
        remark_pinyin: "LIMING".into(),
        nickname_pinyin_initial: "XW".into(),
        remark_pinyin_initial: "LM".into(),
        description: String::new(),
    });
    for q in ["wxid", "esta0", "小王", "李明", "xiaowang", "liming", "xw", "lm"] {
        let result = q_contacts(&names, Some(q), 1, false).await.unwrap();
        assert_eq!(result["total"], 1, "{q}");
        assert_eq!(result["contacts"][0]["alias"], "TestA0");
        assert_eq!(result["contacts"][0]["display"], "李明");
        assert_eq!(result["contacts"][0]["nickname"], "小王");
    }

    // 未设置微信号且无备注时，不输出空的 alias 或重复的 nickname
    let plain_id = "wxid_plain";
    names.map.insert(plain_id.into(), "普通人".into());
    names.friend_usernames.insert(plain_id.into());
    names.contact_search.insert(plain_id.into(), ContactSearch {
        nickname: "普通人".into(),
        ..Default::default()
    });
    let plain = q_contacts(&names, Some("普通人"), 1, false).await.unwrap();
    let obj = plain["contacts"][0].as_object().unwrap();
    assert!(!obj.contains_key("alias"));
    assert!(!obj.contains_key("nickname"));
}

// ─── 内部辅助函数 ────────────────────────────────────────────────────────────

fn is_preferred_chat(username: &str, names: &Names) -> bool {
    username.contains("@chatroom") || names.friend_usernames.contains(username)
}

fn resolve_username(chat_name: &str, names: &Names) -> Result<Option<String>> {
    if names.map.contains_key(chat_name) {
        return Ok(Some(chat_name.to_string()));
    }
    if chat_name.is_empty() {
        return Ok(None);
    }
    let mut aliases = names.contact_search.iter()
        .filter(|(_, fields)| fields.alias.eq_ignore_ascii_case(chat_name))
        .map(|(username, _)| username);
    if let Some(username) = aliases.next() {
        if aliases.next().is_some() {
            anyhow::bail!("微信号 {} 匹配多个联系人，请用 username 指定聊天对象", chat_name);
        }
        return Ok(Some(username.clone()));
    }
    if chat_name.contains("@chatroom") || chat_name.starts_with("wxid_") {
        return Ok(Some(chat_name.to_string()));
    }
    let low = chat_name.to_lowercase();
    // 精确匹配显示名：好友/群聊优先于非好友缓存联系人，同级按 username 字典序保证确定性
    let mut exact: Vec<&String> = names
        .map
        .iter()
        .filter(|(_, display)| display.to_lowercase() == low)
        .map(|(uname, _)| uname)
        .collect();
    exact.sort_by_key(|uname| (!is_preferred_chat(uname, names), uname.as_str()));
    if let Some(u) = exact.into_iter().next() {
        return Ok(Some(u.clone()));
    }
    // 模糊匹配：好友/群聊优先，同级取 display name 最短（最精确），再按 username 字典序
    let mut candidates: Vec<(&String, &String)> = names
        .map
        .iter()
        .filter(|(_, display)| display.to_lowercase().contains(&low))
        .collect();
    candidates.sort_by_key(|(uname, display)| (
        !is_preferred_chat(uname, names),
        display.len(),
        uname.as_str(),
    ));
    Ok(candidates
        .into_iter()
        .next()
        .map(|(uname, _)| uname.clone()))
}

#[cfg(test)]
#[test]
fn resolve_chat_prefers_username_then_unique_alias_then_display() {
    let mut names = Names::default();
    names.map.insert("wxid_a".into(), "Alice".into());
    names.map.insert("wxid_b".into(), "Example42".into());
    names.contact_search.insert("wxid_a".into(), ContactSearch {
        alias: "example42".into(),
        ..Default::default()
    });
    for (input, expected) in [
        ("EXAMPLE42", Some("wxid_a")),
        ("Example42", Some("wxid_a")),
        ("ample", Some("wxid_b")),
        ("alice", Some("wxid_a")),
        ("", None),
    ] {
        assert_eq!(resolve_username(input, &names).unwrap().as_deref(), expected);
    }
    names.contact_search.insert("wxid_b".into(), ContactSearch {
        alias: "EXAMPLE42".into(),
        ..Default::default()
    });
    assert!(resolve_username("Example42", &names).is_err());
    names.map.insert("Example42".into(), "Other".into());
    assert_eq!(resolve_username("Example42", &names).unwrap().as_deref(), Some("Example42"));
}

#[cfg(test)]
#[test]
fn resolve_chat_prefers_friends_and_chatrooms_over_strangers() {
    let mut names = Names::default();
    // 精确匹配同名：陌生人 username 字典序更靠前，仍应优先命中好友
    names.map.insert("wxid_000_stranger".into(), "小明".into());
    names.map.insert("wxid_zzz_friend".into(), "小明".into());
    names.friend_usernames.insert("wxid_zzz_friend".into());

    assert_eq!(
        resolve_username("小明", &names).unwrap().as_deref(),
        Some("wxid_zzz_friend")
    );

    // 模糊匹配：陌生人名字更短，仍应优先命中群聊/好友
    names.map.insert("wxid_000_short".into(), "小项目".into());
    names.map.insert("12345@chatroom".into(), "核心项目讨论群".into());
    assert_eq!(
        resolve_username("项目", &names).unwrap().as_deref(),
        Some("12345@chatroom")
    );

    // 精确匹配非好友（如公众号）仍优先于好友的模糊匹配
    names.map.insert("gh_bank".into(), "招商银行".into());
    names.map.insert("wxid_mgr".into(), "招商银行客户经理".into());
    names.friend_usernames.insert("wxid_mgr".into());
    assert_eq!(
        resolve_username("招商银行", &names).unwrap().as_deref(),
        Some("gh_bank")
    );
}

#[cfg(test)]
#[tokio::test]
async fn search_in_unknown_chat_or_ambiguous_alias_returns_error() {
    let tmp = std::env::temp_dir().join(format!(
        "wx_search_resolve_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let db_dir = tmp.join("db");
    let cache_dir = tmp.join("cache");
    let mtime_file = tmp.join("mtime.json");
    std::fs::create_dir_all(&db_dir).unwrap();
    let db = DbCache::with_dirs(db_dir, cache_dir, mtime_file, HashMap::new())
        .await
        .unwrap();

    let mut names = Names::default();
    names.map.insert("wxid_a".into(), "Alice".into());
    names.map.insert("wxid_b".into(), "Bob".into());
    names.contact_search.insert("wxid_a".into(), ContactSearch {
        alias: "dup_alias".into(),
        ..Default::default()
    });
    names.contact_search.insert("wxid_b".into(), ContactSearch {
        alias: "dup_alias".into(),
        ..Default::default()
    });

    let err_missing = q_search(
        &db,
        &names,
        "hello",
        Some(vec!["nobody_here".into()]),
        10,
        None,
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(err_missing.to_string().contains("找不到联系人"));

    let err_dup = q_search(
        &db,
        &names,
        "hello",
        Some(vec!["dup_alias".into()]),
        10,
        None,
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(err_dup.to_string().contains("匹配多个联系人"));

    let _ = std::fs::remove_dir_all(&tmp);
}

/// 定位 talker 所在消息分片。
///
/// 优化点（对齐 other-wx-cli / 用户反馈）：
/// 1. 加密源 mtime 降序：优先热分片，避免先解密冷库
/// 2. `shard-meta.json` **按表** 时间窗过滤：since/until 可跳过不重叠分片
/// 3. 打开后写回 per-table min/max create_time + Timestamp 表
async fn find_msg_shards(
    db: &DbCache,
    names: &Names,
    username: &str,
    since: Option<i64>,
    until: Option<i64>,
) -> Result<(Vec<MessageShard>, usize)> {
    let table_name = format!("Msg_{:x}", md5::compute(username.as_bytes()));
    if !msg_table_re().is_match(&table_name) {
        return Ok((Vec::new(), 0));
    }

    let mut meta_file = super::shard_meta::load();
    let ordered = super::shard_meta::sort_rel_keys_by_mtime(db.db_dir(), &names.msg_db_keys);

    let mut scanned = 0usize;
    let mut results: Vec<MessageShard> = Vec::new();
    let mut meta_dirty = false;

    for rel_key in &ordered {
        let src_path = db
            .db_dir()
            .join(rel_key.replace('/', std::path::MAIN_SEPARATOR_STR));
        let src_mtime = super::shard_meta::source_mtime_ns(&src_path);
        let entry = meta_file.shards.get(rel_key);
        if !super::shard_meta::may_overlap(entry, src_mtime, &table_name, since, until) {
            continue;
        }
        if entry
            .map(|e| e.missing_tables.iter().any(|t| t == &table_name))
            .unwrap_or(false)
            && entry
                .map(|e| e.source_mtime_ns == src_mtime || e.source_mtime_ns == 0)
                .unwrap_or(false)
        {
            // 上次确认该 talker 表不在此分片，且源文件未变
            continue;
        }

        let opened = match db.open_query_conn(rel_key).await? {
            Some(v) => v,
            None => continue,
        };
        scanned += 1;
        let (conn, cache_mode) = opened;
        let tname = table_name.clone();
        let stats: (bool, Option<i64>, Option<i64>, Option<i64>) =
            tokio::task::spawn_blocking(move || {
                let table_exists: bool = conn
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
                        [&tname],
                        |row| row.get::<_, i64>(0),
                    )
                    .is_ok();
                if !table_exists {
                    return Ok::<_, anyhow::Error>((false, None, None, None));
                }
                let max_ts: Option<i64> = conn
                    .query_row(
                        &format!("SELECT MAX(create_time) FROM [{}]", tname),
                        [],
                        |row| row.get(0),
                    )
                    .ok()
                    .flatten();
                let min_ts: Option<i64> = conn
                    .query_row(
                        &format!("SELECT MIN(create_time) FROM [{}]", tname),
                        [],
                        |row| row.get(0),
                    )
                    .ok()
                    .flatten();
                let shard_start: Option<i64> = conn
                    .query_row("SELECT timestamp FROM Timestamp LIMIT 1", [], |row| {
                        row.get(0)
                    })
                    .ok();
                Ok((true, min_ts, max_ts, shard_start))
            })
            .await??;

        let (exists, min_ts, max_ts, shard_start) = stats;
        if !exists {
            let e = meta_file.shards.entry(rel_key.clone()).or_default();
            if !e.missing_tables.iter().any(|t| t == &table_name) {
                e.missing_tables.push(table_name.clone());
            }
            e.source_mtime_ns = src_mtime;
            meta_dirty = true;
            continue;
        }

        super::shard_meta::record_open(
            &mut meta_file,
            rel_key,
            &src_path,
            &table_name,
            min_ts,
            max_ts,
            shard_start,
        );
        meta_dirty = true;

        // 打开后二次时间窗过滤（meta 可能首次建立）
        if let (Some(s), Some(hi)) = (since, max_ts) {
            if hi < s {
                continue;
            }
        }
        if let (Some(u), Some(lo)) = (until, min_ts.or(shard_start)) {
            if lo > u {
                continue;
            }
        }

        if let Some(ts) = max_ts {
            results.push(MessageShard {
                rel_key: rel_key.clone(),
                path: src_path.clone(),
                table: table_name.clone(),
                max_ts: ts,
                cache_mode,
            });
        }
    }

    if meta_dirty {
        super::shard_meta::save(&meta_file);
    }

    // 按最大时间戳降序排列（最新的优先）
    results.sort_by_key(|s| std::cmp::Reverse(s.max_ts));
    Ok((results, scanned))
}

#[allow(dead_code)] // tests still open by path
fn query_messages(
    db_path: &std::path::Path,
    table: &str,
    chat_username: &str,
    is_group: bool,
    names_map: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
    since: Option<i64>,
    until: Option<i64>,
    msg_type: Option<i64>,
    limit: usize,
    offset: usize,
) -> Result<Vec<Value>> {
    let conn = Connection::open(db_path)?;
    query_messages_conn(
        &conn,
        table,
        chat_username,
        is_group,
        names_map,
        group_nicknames,
        None,
        since,
        until,
        None,
        None,
        msg_type,
        limit,
        offset,
    )
}

fn query_messages_conn(
    conn: &Connection,
    table: &str,
    chat_username: &str,
    is_group: bool,
    names_map: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
    emoticon_captions: Option<&HashMap<String, String>>,
    since: Option<i64>,
    until: Option<i64>,
    // create_time < after_ts（向更旧翻页）
    after_ts: Option<i64>,
    // create_time > before_ts（向更新翻页）
    before_ts: Option<i64>,
    msg_type: Option<i64>,
    limit: usize,
    offset: usize,
) -> Result<Vec<Value>> {
    let id2u = load_id2u(conn);

    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(s) = since {
        clauses.push("create_time >= ?".into());
        params.push(Box::new(s));
    }
    if let Some(u) = until {
        clauses.push("create_time <= ?".into());
        params.push(Box::new(u));
    }
    if let Some(a) = after_ts {
        clauses.push("create_time < ?".into());
        params.push(Box::new(a));
    }
    if let Some(b) = before_ts {
        clauses.push("create_time > ?".into());
        params.push(Box::new(b));
    }
    if let Some(t) = msg_type {
        push_msg_type_filter(&mut clauses, &mut params, t);
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };

    let sql = format!(
        "SELECT local_id, local_type, create_time, real_sender_id,
                message_content, WCDB_CT_message_content
         FROM [{}] {} ORDER BY create_time DESC LIMIT ? OFFSET ?",
        table, where_clause
    );

    params.push(Box::new(limit as i64));
    params.push(Box::new(offset as i64));

    let params_ref: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                get_content_bytes(row, 4),
                row.get::<_, i64>(5).unwrap_or(0),
            ))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();

    let mut result = Vec::new();
    for (local_id, local_type, ts, real_sender_id, content_bytes, ct) in rows {
        let content = decompress_message(&content_bytes, ct);
        let sender_username = sender_username(real_sender_id, &content, is_group, chat_username, &id2u);
        let sender = sender_label(
            real_sender_id,
            &content,
            is_group,
            chat_username,
            &id2u,
            names_map,
            group_nicknames,
        );
        let text = fmt_content_with_captions(
            local_id,
            local_type,
            &content,
            is_group,
            emoticon_captions,
        );
        let url = appmsg_url_for_message(local_type, &content);

        let mut msg = json!({
            "timestamp": ts,
            "time": fmt_time(ts, "%Y-%m-%d %H:%M"),
            "sender": sender,
            "content": text,
            "type": fmt_type(local_type),
            "local_id": local_id,
        });
        attach_type_fields(&mut msg, local_type, &content);
        add_sender_identity(&mut msg, is_group, &sender_username, names_map, group_nicknames);
        if let Some(u) = url {
            msg["url"] = serde_json::Value::String(u);
        }
        result.push(msg);
    }
    Ok(result)
}

#[cfg(test)]
fn search_in_table(
    conn: &Connection,
    table: &str,
    chat_username: &str,
    is_group: bool,
    names_map: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
    keyword: &str,
    since: Option<i64>,
    until: Option<i64>,
    msg_type: Option<i64>,
    limit: usize,
) -> Result<Vec<Value>> {
    search_in_table_with_captions(
        conn,
        table,
        chat_username,
        is_group,
        names_map,
        group_nicknames,
        None,
        keyword,
        since,
        until,
        msg_type,
        limit,
    )
}

fn search_in_table_with_captions(
    conn: &Connection,
    table: &str,
    chat_username: &str,
    is_group: bool,
    names_map: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
    emoticon_captions: Option<&HashMap<String, String>>,
    keyword: &str,
    since: Option<i64>,
    until: Option<i64>,
    msg_type: Option<i64>,
    limit: usize,
) -> Result<Vec<Value>> {
    let id2u = load_id2u(conn);
    // 转义 LIKE 通配符，使用 '\' 作为 ESCAPE 字符
    let escaped_kw = keyword
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let search_decoded_content = msg_type == Some(49);
    let keyword_lower = keyword.to_lowercase();
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if !search_decoded_content {
        clauses.push("message_content LIKE ? ESCAPE '\\'".to_string());
        params.push(Box::new(format!("%{}%", escaped_kw)));
    }
    if let Some(s) = since {
        clauses.push("create_time >= ?".into());
        params.push(Box::new(s));
    }
    if let Some(u) = until {
        clauses.push("create_time <= ?".into());
        params.push(Box::new(u));
    }
    if let Some(t) = msg_type {
        push_msg_type_filter(&mut clauses, &mut params, t);
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let limit_clause = if search_decoded_content {
        ""
    } else {
        " LIMIT ?"
    };
    let sql = format!(
        "SELECT local_id, local_type, create_time, real_sender_id,
                message_content, WCDB_CT_message_content
         FROM [{}] {} ORDER BY create_time DESC{}",
        table, where_clause, limit_clause
    );
    if !search_decoded_content {
        params.push(Box::new(limit as i64));
    }

    let params_ref: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                get_content_bytes(row, 4),
                row.get::<_, i64>(5).unwrap_or(0),
            ))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();

    let mut result = Vec::new();
    for (local_id, local_type, ts, real_sender_id, content_bytes, ct) in rows {
        let content = decompress_message(&content_bytes, ct);
        let sender_username = sender_username(real_sender_id, &content, is_group, chat_username, &id2u);
        let sender = sender_label(
            real_sender_id,
            &content,
            is_group,
            chat_username,
            &id2u,
            names_map,
            group_nicknames,
        );
        let text = fmt_content_with_captions(
            local_id,
            local_type,
            &content,
            is_group,
            emoticon_captions,
        );
        if search_decoded_content && !matches_search_text(&content, &text, keyword, &keyword_lower)
        {
            continue;
        }
        let url = appmsg_url_for_message(local_type, &content);

        let mut msg = json!({
            "timestamp": ts,
            "time": fmt_time(ts, "%Y-%m-%d %H:%M"),
            "chat": "",
            "sender": sender,
            "content": text,
            "type": fmt_type(local_type),
        });
        attach_type_fields(&mut msg, local_type, &content);
        add_sender_identity(&mut msg, is_group, &sender_username, names_map, group_nicknames);
        if let Some(u) = url {
            msg["url"] = serde_json::Value::String(u);
        }
        result.push(msg);
        if search_decoded_content && result.len() >= limit {
            break;
        }
    }
    Ok(result)
}

fn push_msg_type_filter(
    clauses: &mut Vec<String>,
    params: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    msg_type: i64,
) {
    clauses.push("(local_type & 4294967295) = ?".into());
    params.push(Box::new(msg_type));
}

fn matches_search_text(raw: &str, formatted: &str, keyword: &str, keyword_lower: &str) -> bool {
    contains_search_text(raw, keyword, keyword_lower)
        || contains_search_text(formatted, keyword, keyword_lower)
}

fn contains_search_text(haystack: &str, keyword: &str, keyword_lower: &str) -> bool {
    haystack.contains(keyword)
        || (!keyword_lower.is_empty() && haystack.to_lowercase().contains(keyword_lower))
}

fn load_id2u(conn: &Connection) -> HashMap<i64, String> {
    let mut map = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT rowid, user_name FROM Name2Id") {
        let _ = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map(|rows| {
                for r in rows.flatten() {
                    map.insert(r.0, r.1);
                }
            });
    }
    map
}

async fn load_group_nicknames(
    db: &DbCache,
    chat_username: &str,
) -> Result<HashMap<String, String>> {
    if !chat_username.contains("@chatroom") {
        return Ok(HashMap::new());
    }
    let Some(contact_p) = db.get("contact/contact.db").await? else {
        return Ok(HashMap::new());
    };
    let chat = chat_username.to_string();
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&contact_p)?;
        Ok::<_, anyhow::Error>(load_group_nickname_map_from_conn(&conn, &chat, None))
    })
    .await?
}

async fn load_group_nickname_maps(
    db: &DbCache,
    chat_usernames: HashSet<String>,
) -> Result<HashMap<String, HashMap<String, String>>> {
    if chat_usernames.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(contact_p) = db.get("contact/contact.db").await? else {
        return Ok(HashMap::new());
    };
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&contact_p)?;
        let mut out = HashMap::new();
        for chat in chat_usernames {
            let nicknames = load_group_nickname_map_from_conn(&conn, &chat, None);
            if !nicknames.is_empty() {
                out.insert(chat, nicknames);
            }
        }
        Ok::<_, anyhow::Error>(out)
    })
    .await?
}

fn load_group_nickname_map_from_conn(
    conn: &Connection,
    chat_username: &str,
    targets: Option<&HashSet<String>>,
) -> HashMap<String, String> {
    if !chat_username.contains("@chatroom") {
        return HashMap::new();
    }
    let ext = load_group_ext_buffer(conn, chat_username);

    let owned_targets = if targets.is_none() {
        load_group_member_username_set(conn, chat_username)
    } else {
        None
    };
    let targets = targets.or(owned_targets.as_ref());

    ext.as_deref()
        .map(|buf| parse_group_nickname_map(buf, targets))
        .unwrap_or_default()
}

fn load_group_ext_buffer(conn: &Connection, chat_username: &str) -> Option<Vec<u8>> {
    [
        "SELECT ext_buffer FROM chat_room WHERE username = ? LIMIT 1",
        "SELECT ext_buffer FROM chat_room WHERE chat_room_name = ? LIMIT 1",
        "SELECT ext_buffer FROM chat_room WHERE name = ? LIMIT 1",
    ]
    .iter()
    .find_map(|sql| {
        conn.query_row(sql, [chat_username], |row| row.get::<_, Option<Vec<u8>>>(0))
            .ok()
            .flatten()
    })
}

fn load_group_member_username_set(
    conn: &Connection,
    chat_username: &str,
) -> Option<HashSet<String>> {
    let room_id: i64 = [
        "SELECT id FROM chat_room WHERE username = ?",
        "SELECT id FROM chat_room WHERE chat_room_name = ?",
        "SELECT id FROM chat_room WHERE name = ?",
    ]
    .iter()
    .find_map(|sql| {
        conn.query_row(sql, [chat_username], |row| row.get::<_, i64>(0))
            .ok()
    })
    .unwrap_or(0);

    if room_id == 0 {
        return None;
    }

    let mut stmt = conn
        .prepare(
            "SELECT c.username
         FROM chatroom_member cm
         LEFT JOIN contact c ON c.id = cm.member_id
         WHERE cm.room_id = ?",
        )
        .ok()?;
    let usernames: HashSet<String> = stmt
        .query_map([room_id], |row| row.get::<_, String>(0))
        .ok()?
        .filter_map(|r| r.ok())
        .filter(|uid| !uid.is_empty())
        .collect();

    if usernames.is_empty() {
        None
    } else {
        Some(usernames)
    }
}

fn decode_proto_varint(raw: &[u8], offset: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut pos = offset;
    while pos < raw.len() {
        let byte = raw[pos];
        pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn proto_len_fields<'a>(raw: &'a [u8]) -> Vec<(u64, &'a [u8])> {
    let mut fields = Vec::new();
    let mut idx = 0usize;
    while idx < raw.len() {
        let Some((tag, next)) = decode_proto_varint(raw, idx) else {
            break;
        };
        if next <= idx {
            break;
        }
        idx = next;
        let field_no = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let Some((_, next)) = decode_proto_varint(raw, idx) else {
                    break;
                };
                if next <= idx {
                    break;
                }
                idx = next;
            }
            1 => {
                let Some(next) = idx.checked_add(8) else {
                    break;
                };
                if next > raw.len() {
                    break;
                }
                idx = next;
            }
            2 => {
                let Some((size, next)) = decode_proto_varint(raw, idx) else {
                    break;
                };
                if next <= idx {
                    break;
                }
                idx = next;
                let Ok(size) = usize::try_from(size) else {
                    break;
                };
                let Some(end) = idx.checked_add(size) else {
                    break;
                };
                if end > raw.len() {
                    break;
                }
                fields.push((field_no, &raw[idx..end]));
                idx = end;
            }
            5 => {
                let Some(next) = idx.checked_add(4) else {
                    break;
                };
                if next > raw.len() {
                    break;
                }
                idx = next;
            }
            _ => break,
        }
    }
    fields
}

fn proto_string_fields(raw: &[u8]) -> Vec<(u64, String)> {
    proto_len_fields(raw)
        .into_iter()
        .filter_map(|(field_no, value)| {
            if value.is_empty() || value.len() > 256 {
                return None;
            }
            let text = std::str::from_utf8(value).ok()?.trim().to_string();
            if text.is_empty() || text.chars().any(char::is_control) {
                return None;
            }
            Some((field_no, text))
        })
        .collect()
}

fn is_strong_username_hint(value: &str) -> bool {
    value.starts_with("wxid_")
        || value.ends_with("@chatroom")
        || value.starts_with("gh_")
        || value.contains('@')
}

fn looks_like_username(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if is_strong_username_hint(value) {
        return true;
    }
    if value.len() < 6 || value.len() > 32 || value.chars().any(char::is_whitespace) {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn pick_member_username(
    strings: &[(u64, String)],
    targets: Option<&HashSet<String>>,
) -> Option<String> {
    if let Some(targets) = targets {
        return strings
            .iter()
            .find(|(_, value)| targets.contains(value))
            .map(|(_, value)| value.clone());
    }

    for field_no in [1u64, 4u64] {
        if let Some((_, value)) = strings
            .iter()
            .find(|(f, value)| *f == field_no && looks_like_username(value))
        {
            return Some(value.clone());
        }
    }

    strings
        .iter()
        .find(|(_, value)| is_strong_username_hint(value))
        .or_else(|| strings.iter().find(|(_, value)| looks_like_username(value)))
        .map(|(_, value)| value.clone())
}

fn pick_group_nickname(strings: &[(u64, String)], username: &str) -> Option<String> {
    let mut best_score = i64::MIN;
    let mut best = String::new();

    for (idx, (field_no, value)) in strings.iter().enumerate() {
        // In current WeChat 4.x ext_buffer member chunks, field 2 is the group
        // card/nickname. Field 4 is often another username-like value such as an
        // inviter/owner and must not be promoted to a nickname.
        if *field_no != 2 {
            continue;
        }
        let value = value.trim();
        if value.is_empty()
            || value == username
            || is_strong_username_hint(value)
            || value.contains('\n')
            || value.contains('\r')
            || value.len() > 64
        {
            continue;
        }

        let mut score = 0i64;
        if !looks_like_username(value) {
            score += 20;
        }
        score += (32usize.saturating_sub(value.len())) as i64;
        score = score * 1000 - idx as i64;

        if score > best_score {
            best_score = score;
            best = value.to_string();
        }
    }

    if best.is_empty() {
        None
    } else {
        Some(best)
    }
}

fn parse_group_nickname_map(
    ext_buffer: &[u8],
    targets: Option<&HashSet<String>>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if ext_buffer.is_empty() {
        return out;
    }

    for (_, chunk) in proto_len_fields(ext_buffer) {
        let strings = proto_string_fields(chunk);
        if strings.is_empty() {
            continue;
        }
        let Some(username) = pick_member_username(&strings, targets) else {
            continue;
        };
        if out.contains_key(&username) {
            continue;
        }
        if let Some(nickname) = pick_group_nickname(&strings, &username) {
            out.insert(username, nickname);
        }
    }

    out
}

fn contact_display(
    uid: &str,
    nick: &str,
    remark: &str,
    names_map: &HashMap<String, String>,
) -> String {
    if !remark.is_empty() {
        remark.to_string()
    } else if !nick.is_empty() {
        nick.to_string()
    } else {
        names_map
            .get(uid)
            .cloned()
            .unwrap_or_else(|| uid.to_string())
    }
}

fn sender_display(
    username: &str,
    fallback_sender_name: &str,
    names: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
) -> String {
    if username.is_empty() {
        return String::new();
    }
    group_nicknames
        .get(username)
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| names.get(username).cloned())
        .or_else(|| {
            if fallback_sender_name.is_empty() {
                None
            } else {
                Some(fallback_sender_name.to_string())
            }
        })
        .unwrap_or_else(|| username.to_string())
}

fn group_top_senders(
    sender_counts: &HashMap<String, i64>,
    names: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
    limit: usize,
) -> Vec<Value> {
    let mut top_senders: Vec<Value> = sender_counts
        .iter()
        .map(|(username, count)| {
            let mut row = json!({
                "sender": sender_display(username, "", names, group_nicknames),
                "count": count,
            });
            add_sender_identity(&mut row, true, username, names, group_nicknames);
            row
        })
        .collect();
    top_senders.sort_by(|a, b| {
        b["count"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["count"].as_i64().unwrap_or(0))
            .then_with(|| {
                a["sender"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["sender"].as_str().unwrap_or(""))
            })
    });
    top_senders.truncate(limit);
    top_senders
}

fn sender_username(
    real_sender_id: i64,
    content: &str,
    is_group: bool,
    chat_username: &str,
    id2u: &HashMap<i64, String>,
) -> String {
    let sender_uname = id2u.get(&real_sender_id).cloned().unwrap_or_default();
    if !is_group {
        if !sender_uname.is_empty() && sender_uname != chat_username {
            return sender_uname;
        }
        return String::new();
    }
    if !sender_uname.is_empty() && sender_uname != chat_username {
        return sender_uname;
    }
    if content.contains(":\n") {
        return content.splitn(2, ":\n").next().unwrap_or("").to_string();
    }
    String::new()
}

fn add_sender_identity(
    row: &mut Value,
    is_group: bool,
    username: &str,
    names: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
) {
    if !is_group || username.is_empty() {
        return;
    }
    row["sender_username"] = Value::String(username.to_string());
    row["sender_contact_display"] = Value::String(
        names.get(username).cloned().unwrap_or_else(|| username.to_string())
    );
    row["sender_group_nickname"] = Value::String(
        group_nicknames.get(username).cloned().unwrap_or_default()
    );
}

fn sender_label(
    real_sender_id: i64,
    content: &str,
    is_group: bool,
    chat_username: &str,
    id2u: &HashMap<i64, String>,
    names: &HashMap<String, String>,
    group_nicknames: &HashMap<String, String>,
) -> String {
    let sender_uname = id2u.get(&real_sender_id).cloned().unwrap_or_default();
    if is_group {
        if !sender_uname.is_empty() && sender_uname != chat_username {
            return sender_display(&sender_uname, "", names, group_nicknames);
        }
        if content.contains(":\n") {
            let raw = content.splitn(2, ":\n").next().unwrap_or("");
            return sender_display(raw, "", names, group_nicknames);
        }
        return String::new();
    }
    if !sender_uname.is_empty() && sender_uname != chat_username {
        return names.get(&sender_uname).cloned().unwrap_or(sender_uname);
    }
    String::new()
}

/// 读取消息内容列（兼容 TEXT 和 BLOB 两种存储类型）
///
/// SQLite 中 message_content 在未压缩时为 TEXT，zstd 压缩后为 BLOB。
/// rusqlite 的 Vec<u8> FromSql 只接受 BLOB，读 TEXT 会静默返回空。
fn get_content_bytes(row: &rusqlite::Row<'_>, idx: usize) -> Vec<u8> {
    // 先尝试 BLOB，再 fallback 到 TEXT→bytes
    row.get::<_, Vec<u8>>(idx)
        .or_else(|_| row.get::<_, String>(idx).map(|s| s.into_bytes()))
        .unwrap_or_default()
}

fn decompress_message(data: &[u8], ct: i64) -> String {
    if ct == 4 && !data.is_empty() {
        // zstd 压缩
        if let Ok(dec) = zstd::decode_all(data) {
            return String::from_utf8_lossy(&dec).into_owned();
        }
    }
    String::from_utf8_lossy(data).into_owned()
}

fn decompress_or_str(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    // 尝试 zstd 解压
    if let Ok(dec) = zstd::decode_all(data) {
        if let Ok(s) = String::from_utf8(dec) {
            return s;
        }
    }
    String::from_utf8_lossy(data).into_owned()
}

fn strip_group_prefix(s: &str) -> String {
    if s.contains(":\n") {
        s.splitn(2, ":\n").nth(1).unwrap_or(s).to_string()
    } else {
        s.to_string()
    }
}

/// WeChat `local_type` 低 32 位（高位常是 WCDB/业务 flag）。
pub fn type_code(t: i64) -> i64 {
    (t as u64 & 0xFFFFFFFF) as i64
}

/// Agent 稳定英文 slug（与 CLI `--type` 对齐）；未知类型为 `type_<code>`。
pub fn type_id(t: i64) -> String {
    match type_code(t) {
        1 => "text".into(),
        3 => "image".into(),
        34 => "voice".into(),
        42 => "card".into(),
        43 => "video".into(),
        47 => "sticker".into(),
        48 => "location".into(),
        49 => "appmsg".into(), // 链接/文件/引用/合并… 见 appmsg_type
        50 => "call".into(),
        10000 => "system".into(),
        10002 => "revoke".into(),
        n => format!("type_{}", n),
    }
}

pub fn fmt_type(t: i64) -> String {
    let base = type_code(t);
    match base {
        1 => "文本".into(),
        3 => "图片".into(),
        34 => "语音".into(),
        42 => "名片".into(),
        43 => "视频".into(),
        47 => "表情".into(),
        48 => "位置".into(),
        49 => "链接/文件".into(),
        50 => "通话".into(),
        10000 => "系统".into(),
        10002 => "撤回".into(),
        _ => format!("type={}", base),
    }
}

/// 从 appmsg XML 提取 `<type>` 子类型（57=引用, 6=文件, 5=链接…）。
pub fn appmsg_type_code(content: &str) -> Option<i64> {
    let xml = strip_group_prefix(content);
    if !xml.contains("<appmsg") {
        return None;
    }
    extract_xml_text(&xml, "type")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&n| n > 0)
}

/// 写入 Agent 友好的类型字段（不覆盖已有 `type` 显示名）。
pub fn attach_type_fields(msg: &mut Value, local_type: i64, content: &str) {
    let code = type_code(local_type);
    if let Some(obj) = msg.as_object_mut() {
        obj.insert("type_code".into(), json!(code));
        obj.insert("type_id".into(), json!(type_id(local_type)));
        if code == 49 {
            if let Some(at) = appmsg_type_code(content) {
                obj.insert("appmsg_type".into(), json!(at));
            }
        }
    }
}

fn fmt_content_with_captions(
    local_id: i64,
    local_type: i64,
    content: &str,
    is_group: bool,
    emoticon_captions: Option<&HashMap<String, String>>,
) -> String {
    let base = (local_type as u64 & 0xFFFFFFFF) as i64;
    match base {
        3 => return format!("[图片] local_id={}", local_id),
        34 => return "[语音]".into(),
        43 => return "[视频]".into(),
        47 => {
            if let Some(captions) = emoticon_captions {
                if let Some(md5) = extract_xml_attr(content, "emoji", "md5") {
                    if let Some(cap) = captions.get(&md5.to_ascii_lowercase()) {
                        return format!("[表情: {}]", cap);
                    }
                }
            }
            return "[表情]".into();
        }
        50 => return "[通话]".into(),
        10000 => return parse_sysmsg(content).unwrap_or_else(|| "[系统消息]".into()),
        10002 => return parse_revoke(content).unwrap_or_else(|| "[撤回了一条消息]".into()),
        _ => {}
    }

    let text = if is_group && content.contains(":\n") {
        content.splitn(2, ":\n").nth(1).unwrap_or(content)
    } else {
        content
    };

    if base == 49 && text.contains("<appmsg") {
        if let Some(parsed) = parse_appmsg(text) {
            return parsed;
        }
    }
    text.to_string()
}

/// 解析撤回消息 XML，提取被撤回的内容摘要
/// `<sysmsg type="revokemsg"><revokemsg><content>...</content></revokemsg></sysmsg>`
fn parse_revoke(xml: &str) -> Option<String> {
    let inner = extract_xml_text(xml, "content")?;
    // 有时 content 是 "xxx recalled a message" 英文，有时是中文
    if inner.is_empty() {
        return Some("[撤回了一条消息]".into());
    }
    // 尝试简化：如果是 XML 格式的撤回内容，直接显示摘要
    Some(format!(
        "[撤回] {}",
        inner.chars().take(30).collect::<String>()
    ))
}

/// 解析系统消息 XML（群通知等）
fn parse_sysmsg(xml: &str) -> Option<String> {
    // 常见格式：<sysmsg type="...">...</sysmsg>
    // 尝试提取 content 标签
    if let Some(s) = extract_xml_text(xml, "content") {
        if !s.is_empty() {
            return Some(format!("[系统] {}", s.chars().take(50).collect::<String>()));
        }
    }
    // 纯文本系统消息（无 XML）
    if !xml.starts_with('<') {
        return Some(format!(
            "[系统] {}",
            xml.chars().take(50).collect::<String>()
        ));
    }
    Some("[系统消息]".into())
}

fn parse_appmsg(text: &str) -> Option<String> {
    if let Some(parsed) = parse_appmsg_dom(text) {
        return Some(parsed);
    }
    parse_appmsg_legacy(text)
}

fn parse_appmsg_dom(text: &str) -> Option<String> {
    let doc = Document::parse(text).ok()?;
    let appmsg = doc.descendants().find(|node| node.has_tag_name("appmsg"))?;
    let title = xml_text(xml_child(appmsg, "title")).unwrap_or_default();
    let atype = xml_text(xml_child(appmsg, "type")).unwrap_or_default();
    match atype.as_str() {
        "6" => Some(format_file_appmsg(appmsg, &title)),
        "19" => Some(format_record_appmsg(appmsg, &title)),
        "2000" => Some(format_transfer_appmsg(appmsg, &title)),
        "2001" => Some(format_red_packet_appmsg(appmsg, &title)),
        _ => None,
    }
}

fn transfer_status_label(subtype: i64) -> &'static str {
    match subtype {
        1 => "发起转账",
        3 => "已收款",
        4 => "已退还",
        7 => "待收款",
        8 => "已收款",
        _ => "转账",
    }
}

fn parse_amount_yuan(fee_desc: &str) -> Option<f64> {
    let cleaned: String = fee_desc
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        cleaned.parse::<f64>().ok()
    }
}

fn format_transfer_appmsg<'a, 'input>(appmsg: Node<'a, 'input>, title: &str) -> String {
    let pay = xml_child(appmsg, "wcpayinfo");
    let fee = pay
        .and_then(|p| xml_text(xml_child(p, "feedesc")))
        .unwrap_or_default();
    let memo = pay
        .and_then(|p| xml_text(xml_child(p, "pay_memo")))
        .unwrap_or_default();
    let subtype = pay
        .and_then(|p| xml_text(xml_child(p, "paysubtype")))
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let status = transfer_status_label(subtype);
    let mut out = if fee.is_empty() {
        format!("[转账] {}", if title.is_empty() { status } else { title })
    } else {
        format!("[转账 {}] ({})", fee, status)
    };
    if !memo.is_empty() {
        out.push_str(&format!(" {}", memo));
    }
    out
}

fn format_red_packet_appmsg<'a, 'input>(appmsg: Node<'a, 'input>, title: &str) -> String {
    let pay = xml_child(appmsg, "wcpayinfo");
    let greeting = pay
        .and_then(|p| {
            xml_text(xml_child(p, "sendertitle"))
                .or_else(|| xml_text(xml_child(p, "receivertitle")))
        })
        .unwrap_or_else(|| title.to_string());
    if greeting.is_empty() {
        "[红包]".into()
    } else {
        format!("[红包] {}", greeting)
    }
}

fn parse_appmsg_legacy(text: &str) -> Option<String> {
    let title = extract_xml_text(text, "title")?;
    let atype = extract_xml_text(text, "type").unwrap_or_default();
    match atype.as_str() {
        "6" => Some(if !title.is_empty() {
            format!("[文件] {}", title)
        } else {
            "[文件]".into()
        }),
        "57" => {
            let ref_content = quote_refermsg_content(text)
                .or_else(|| {
                    extract_xml_text(text, "content").and_then(|s| quote_content_text(&s, 40))
                })
                .unwrap_or_default();
            let quote = if !title.is_empty() {
                format!("[引用] {}", title)
            } else {
                "[引用]".into()
            };
            if !ref_content.is_empty() {
                Some(format!("{}\n  \u{21b3} {}", quote, ref_content))
            } else {
                Some(quote)
            }
        }
        "33" | "36" | "44" => Some(if !title.is_empty() {
            format!("[小程序] {}", title)
        } else {
            "[小程序]".into()
        }),
        _ => Some(if !title.is_empty() {
            format!("[链接] {}", title)
        } else {
            "[链接/文件]".into()
        }),
    }
}

fn format_file_appmsg<'a, 'input>(appmsg: Node<'a, 'input>, title: &str) -> String {
    let mut meta = Vec::new();
    if let Some(size) = xml_child(appmsg, "appattach")
        .and_then(|attach| xml_text(xml_child(attach, "totallen")))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|size| *size > 0)
    {
        meta.push(format_byte_size(size));
    }
    if let Some(ext) = xml_child(appmsg, "appattach")
        .and_then(|attach| xml_text(xml_child(attach, "fileext")))
        .filter(|ext| !ext.is_empty())
    {
        meta.push(ext);
    }

    let base = if !title.is_empty() {
        format!("[文件] {}", title)
    } else {
        "[文件]".into()
    };
    if meta.is_empty() {
        base
    } else {
        format!("{} ({})", base, meta.join(", "))
    }
}

fn format_record_appmsg<'a, 'input>(appmsg: Node<'a, 'input>, title: &str) -> String {
    let items = record_item_lines(appmsg);
    let mut header = if !title.is_empty() {
        format!("[合并聊天记录] {}", title)
    } else {
        "[合并聊天记录]".into()
    };
    if !items.is_empty() {
        header.push_str(&format!(" ({}条)", items.len()));
    }

    let mut lines = vec![header];
    if items.is_empty() {
        if let Some(desc) = xml_text(xml_child(appmsg, "des")).filter(|desc| !desc.is_empty()) {
            lines.push(format!("  {}", collapse_text(&desc, 120)));
        }
    } else {
        for item in items.iter().take(10) {
            lines.push(format!("  - {}", item));
        }
        if items.len() > 10 {
            lines.push(format!("  - ... 还有{}条", items.len() - 10));
        }
    }
    lines.join("\n")
}

fn record_item_lines<'a, 'input>(appmsg: Node<'a, 'input>) -> Vec<String> {
    let mut lines = record_item_lines_from_node(appmsg);
    if !lines.is_empty() {
        return lines;
    }

    let Some(record_xml) =
        xml_text(xml_child(appmsg, "recorditem")).filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    let unescaped = unescape_html(&record_xml);
    for candidate in [&record_xml, &unescaped] {
        if let Ok(doc) = Document::parse(candidate) {
            lines = record_item_lines_from_node(doc.root_element());
            if !lines.is_empty() {
                break;
            }
        }
    }
    lines
}

fn record_item_lines_from_node<'a, 'input>(node: Node<'a, 'input>) -> Vec<String> {
    node.descendants()
        .filter(|child| child.has_tag_name("dataitem"))
        .filter_map(format_record_item)
        .collect()
}

fn format_record_item<'a, 'input>(item: Node<'a, 'input>) -> Option<String> {
    let name = first_child_text(item, &["sourcename", "datasrcname", "sourceusername"]);
    let desc = first_child_text(item, &["datadesc", "datatitle", "datafmt"]).or_else(|| {
        item.attribute("datatype")
            .and_then(record_datatype_label)
            .map(str::to_string)
    })?;
    let desc = collapse_text(&desc, 100);
    if let Some(name) = name.filter(|value| !value.is_empty()) {
        Some(format!("{}: {}", name, desc))
    } else {
        Some(desc)
    }
}

fn first_child_text<'a, 'input>(node: Node<'a, 'input>, tags: &[&str]) -> Option<String> {
    tags.iter()
        .find_map(|tag| xml_text(xml_child(node, tag)))
        .filter(|value| !value.is_empty())
}

fn record_datatype_label(datatype: &str) -> Option<&'static str> {
    match datatype {
        "1" => Some("[文本]"),
        "2" => Some("[图片]"),
        "3" => Some("[语音]"),
        "4" => Some("[视频]"),
        "6" => Some("[文件]"),
        "17" => Some("[链接]"),
        _ => None,
    }
}

fn quote_refermsg_content(text: &str) -> Option<String> {
    let refer = extract_xml_text(text, "refermsg")?;
    let content = extract_xml_text(&refer, "content")
        .and_then(|s| quote_content_text(&s, 80))
        .or_else(|| {
            extract_xml_text(&refer, "type")
                .and_then(|t| quote_refermsg_type_label(&t).map(str::to_string))
        })?;
    match extract_xml_text(&refer, "displayname") {
        Some(name) if !name.is_empty() => Some(format!("{}: {}", name, content)),
        _ => Some(content),
    }
}

fn quote_content_text(raw: &str, max_chars: usize) -> Option<String> {
    let unescaped = unescape_html(raw);
    if unescaped.contains("<appmsg") {
        if let Some(parsed) = parse_appmsg(&unescaped) {
            return Some(parsed);
        }
    }
    let collapsed = collapse_text(&unescaped, max_chars);
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn quote_refermsg_type_label(t: &str) -> Option<&'static str> {
    match t {
        "1" => None,
        "3" => Some("[图片]"),
        "34" => Some("[语音]"),
        "43" => Some("[视频]"),
        "47" => Some("[表情]"),
        "49" => Some("[链接/文件]"),
        _ => None,
    }
}

fn collapse_text(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > max_chars {
        format!(
            "{}...",
            collapsed.chars().take(max_chars).collect::<String>()
        )
    } else {
        collapsed
    }
}

fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bytes_f = bytes as f64;
    if bytes_f >= GB {
        format_decimal_unit(bytes_f / GB, "GB")
    } else if bytes_f >= MB {
        format_decimal_unit(bytes_f / MB, "MB")
    } else if bytes_f >= KB {
        format_decimal_unit(bytes_f / KB, "KB")
    } else {
        format!("{} B", bytes)
    }
}

fn format_decimal_unit(value: f64, unit: &str) -> String {
    let mut s = format!("{:.1}", value);
    if s.ends_with(".0") {
        s.truncate(s.len() - 2);
    }
    format!("{} {}", s, unit)
}

fn extract_xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)?;
    let content_start = start + open.len();
    let end = xml[content_start..].find(&close)?;
    Some(xml[content_start..content_start + end].trim().to_string())
}

fn appmsg_url_for_message(local_type: i64, content: &str) -> Option<String> {
    if (local_type as u64 & 0xFFFFFFFF) != 49 {
        return None;
    }
    extract_appmsg_url(content)
}

fn extract_favorite_url(content: &str) -> Option<String> {
    let url = extract_xml_text(content, "link").map(|s| unescape_html(strip_xml_cdata(&s)))?;
    if url.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    Some(url)
}

fn strip_xml_cdata(s: &str) -> &str {
    s.strip_prefix("<![CDATA[")
        .and_then(|inner| inner.strip_suffix("]]>"))
        .unwrap_or(s)
}

/// 从 appmsg XML 中提取链接 URL（优先取 <url>，fallback 到 <url1>）
fn extract_appmsg_url(text: &str) -> Option<String> {
    let xml = strip_group_prefix(text);
    if !xml.contains("<appmsg") {
        return None;
    }
    if extract_xml_text(&xml, "type").as_deref() == Some("57") {
        return None;
    }
    let url = extract_xml_text(&xml, "url")
        .or_else(|| extract_xml_text(&xml, "url1"))
        .map(|s| unescape_html(strip_xml_cdata(&s)))?;
    if url.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    Some(url)
}

fn extract_xml_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let start = xml.find(&open)?;
    let tag_end = start + xml[start..].find('>')?;
    let attr_pat = format!(r#"{}=""#, attr);
    let attr_start = start + xml[start..tag_end].find(&attr_pat)? + attr_pat.len();
    let attr_end = attr_start + xml[attr_start..tag_end].find('"')?;
    let value = xml[attr_start..attr_end].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn unescape_html(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod type_fields_tests {
    use super::{appmsg_type_code, attach_type_fields, type_code, type_id};
    use serde_json::json;

    #[test]
    fn type_code_masks_high_bits() {
        // high flags set (common WCDB pattern)
        let raw = 1i64 | (1i64 << 32);
        assert_eq!(type_code(raw), 1);
        assert_eq!(type_id(raw), "text");
    }

    #[test]
    fn type_id_matches_cli_slugs() {
        assert_eq!(type_id(49), "appmsg");
        assert_eq!(type_id(10002), "revoke");
        assert_eq!(type_id(999), "type_999");
    }

    #[test]
    fn appmsg_type_from_xml() {
        let xml = r#"<msg><appmsg><type>57</type><title>hi</title></appmsg></msg>"#;
        assert_eq!(appmsg_type_code(xml), Some(57));
        assert_eq!(appmsg_type_code("plain text"), None);
    }

    #[test]
    fn attach_type_fields_sets_agent_keys() {
        let mut msg = json!({"type": "链接/文件"});
        let xml = r#"wxid_x:\n<msg><appmsg><type>6</type></appmsg></msg>"#;
        attach_type_fields(&mut msg, 49, xml);
        assert_eq!(msg["type_code"], 49);
        assert_eq!(msg["type_id"], "appmsg");
        assert_eq!(msg["appmsg_type"], 6);
    }
}

#[cfg(test)]
mod timeline_helpers_tests {
    use super::{
        history_can_early_stop, timeline_can_early_stop, timeline_per_chat, timeline_session_cap,
        timeline_top_needed_min_ts,
    };

    #[test]
    fn history_early_stop_requires_next_shard_colder_than_heap_floor() {
        // needed=2, heap full, next shard max still hot → must NOT stop
        assert!(!history_can_early_stop(2, 2, Some(10), Some(99)));
        // next shard strictly colder → safe
        assert!(history_can_early_stop(2, 2, Some(100), Some(99)));
        // no more shards → stop
        assert!(history_can_early_stop(2, 2, Some(100), None));
        // heap not full → never
        assert!(!history_can_early_stop(3, 2, Some(100), Some(1)));
    }

    #[test]
    fn session_cap_bounds_and_scales_with_needed() {
        assert_eq!(timeline_session_cap(1), 8);
        assert_eq!(timeline_session_cap(10), 20);
        assert_eq!(timeline_session_cap(1000), 48);
        assert!(timeline_session_cap(50) <= 48);
        assert!(timeline_session_cap(50) >= 8);
    }

    #[test]
    fn per_chat_bounds() {
        assert_eq!(timeline_per_chat(1), 10);
        assert_eq!(timeline_per_chat(40), 20);
        assert_eq!(timeline_per_chat(1000), 80);
    }

    #[test]
    fn top_needed_min_ts_requires_full_heap() {
        let ts = [100, 90, 80, 70];
        assert_eq!(timeline_top_needed_min_ts(&ts, 3), Some(80));
        assert_eq!(timeline_top_needed_min_ts(&ts, 5), None);
        assert_eq!(timeline_top_needed_min_ts(&[], 1), None);
    }

    #[test]
    fn early_stop_only_when_heap_full_and_remaining_colder() {
        assert!(!timeline_can_early_stop(10, 5, Some(100), 50));
        assert!(!timeline_can_early_stop(10, 10, None, 50));
        // remaining session still as hot as heap min → cannot stop
        assert!(!timeline_can_early_stop(10, 10, Some(100), 100));
        // remaining strictly colder than heap floor → stop
        assert!(timeline_can_early_stop(10, 10, Some(100), 99));
    }
}

#[cfg(test)]
mod appmsg_tests {
    use super::*;

    #[test]
    fn parse_forwarded_chat_record_expands_record_items() {
        let xml = r#"
<msg>
  <appmsg appid="" sdkver="0">
    <title>群聊的聊天记录</title>
    <des>张三: 早上好
李四: 收到</des>
    <type>19</type>
    <recorditem>&lt;recordinfo&gt;&lt;datalist count="2"&gt;&lt;dataitem datatype="1"&gt;&lt;sourcename&gt;张三&lt;/sourcename&gt;&lt;sourcetime&gt;1710000000&lt;/sourcetime&gt;&lt;datadesc&gt;早上好 &amp;amp; coffee&lt;/datadesc&gt;&lt;/dataitem&gt;&lt;dataitem datatype="2"&gt;&lt;sourcename&gt;李四&lt;/sourcename&gt;&lt;sourcetime&gt;1710000060&lt;/sourcetime&gt;&lt;datafmt&gt;图片&lt;/datafmt&gt;&lt;datadesc&gt;[图片]&lt;/datadesc&gt;&lt;/dataitem&gt;&lt;/datalist&gt;&lt;/recordinfo&gt;</recorditem>
  </appmsg>
</msg>
        "#;

        assert_eq!(
            parse_appmsg(xml).as_deref(),
            Some(
                "[合并聊天记录] 群聊的聊天记录 (2条)\n  - 张三: 早上好 & coffee\n  - 李四: [图片]"
            )
        );
    }

    #[test]
    fn parse_file_appmsg_includes_attachment_metadata() {
        let xml = r#"
<msg>
  <appmsg appid="" sdkver="0">
    <title>report.pdf</title>
    <type>6</type>
    <appattach>
      <totallen>1536</totallen>
      <fileext>pdf</fileext>
    </appattach>
    <md5>abcdef123456</md5>
  </appmsg>
</msg>
        "#;

        assert_eq!(
            parse_appmsg(xml).as_deref(),
            Some("[文件] report.pdf (1.5 KB, pdf)")
        );
    }

    #[test]
    fn parse_quote_appmsg_reads_refermsg_content() {
        let xml = r#"
<msg>
  <appmsg appid="" sdkver="0">
    <title>我也没有用ai啊</title>
    <type>57</type>
    <content />
    <refermsg>
      <type>1</type>
      <displayname>不再熬夜</displayname>
      <content>昨天用 claude 爬小红书数据来着</content>
    </refermsg>
  </appmsg>
</msg>
        "#;

        assert_eq!(
            parse_appmsg(xml).as_deref(),
            Some("[引用] 我也没有用ai啊\n  \u{21b3} 不再熬夜: 昨天用 claude 爬小红书数据来着")
        );
    }

    #[test]
    fn query_messages_filters_appmsg_by_base_type() {
        let path = temp_db_path("query_messages_filters_appmsg_by_base_type");
        {
            let conn = Connection::open(&path).expect("open temp db");
            conn.execute(
                "CREATE TABLE Msg_test (
                    local_id INTEGER,
                    local_type INTEGER,
                    create_time INTEGER,
                    real_sender_id INTEGER,
                    message_content TEXT,
                    WCDB_CT_message_content INTEGER
                )",
                [],
            )
            .expect("create message table");
            conn.execute(
                "INSERT INTO Msg_test VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    1_i64,
                    ((57_i64) << 32) | 49_i64,
                    1775146911_i64,
                    0_i64,
                    r#"<msg><appmsg><title>我也没有用ai啊</title><type>57</type><content /><refermsg><displayname>不再熬夜</displayname><content>昨天用 claude 爬小红书数据来着</content></refermsg></appmsg></msg>"#,
                    0_i64
                ],
            )
            .expect("insert quote message");
        }

        let rows = query_messages(
            &path,
            "Msg_test",
            "wxid_r605h38n08mv22",
            false,
            &HashMap::new(),
            &HashMap::new(),
            None,
            None,
            Some(49),
            10,
            0,
        )
        .expect("query messages");

        let _ = std::fs::remove_file(&path);

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["content"].as_str(),
            Some("[引用] 我也没有用ai啊\n  \u{21b3} 不再熬夜: 昨天用 claude 爬小红书数据来着")
        );
    }

    #[test]
    fn query_messages_includes_stable_group_sender_identity() {
        let path = temp_db_path("query_messages_includes_stable_group_sender_identity");
        {
            let conn = Connection::open(&path).expect("open temp db");
            conn.execute(
                "CREATE TABLE Name2Id (
                    user_name TEXT
                )",
                [],
            )
            .expect("create Name2Id table");
            conn.execute(
                "INSERT INTO Name2Id(rowid, user_name) VALUES (?1, ?2)",
                rusqlite::params![42_i64, "wxid_alice"],
            )
            .expect("insert Name2Id row");
            conn.execute(
                "CREATE TABLE Msg_test (
                    local_id INTEGER,
                    local_type INTEGER,
                    create_time INTEGER,
                    real_sender_id INTEGER,
                    message_content TEXT,
                    WCDB_CT_message_content INTEGER
                )",
                [],
            )
            .expect("create message table");
            conn.execute(
                "INSERT INTO Msg_test VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    1_i64,
                    1_i64,
                    1775146911_i64,
                    42_i64,
                    "hello",
                    0_i64
                ],
            )
            .expect("insert text message");
        }

        let names = HashMap::from([("wxid_alice".to_string(), "Alice Contact".to_string())]);
        let group_nicknames = HashMap::from([("wxid_alice".to_string(), "同名".to_string())]);
        let rows = query_messages(
            &path,
            "Msg_test",
            "123@chatroom",
            true,
            &names,
            &group_nicknames,
            None,
            None,
            None,
            10,
            0,
        )
        .expect("query messages");

        let _ = std::fs::remove_file(&path);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sender"].as_str(), Some("同名"));
        assert_eq!(rows[0]["sender_username"].as_str(), Some("wxid_alice"));
        assert_eq!(rows[0]["sender_contact_display"].as_str(), Some("Alice Contact"));
        assert_eq!(rows[0]["sender_group_nickname"].as_str(), Some("同名"));
    }

    #[test]
    fn search_in_table_includes_stable_group_sender_identity() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute(
            "CREATE TABLE Name2Id (
                user_name TEXT
            )",
            [],
        )
        .expect("create Name2Id table");
        conn.execute(
            "INSERT INTO Name2Id(rowid, user_name) VALUES (?1, ?2)",
            rusqlite::params![42_i64, "wxid_alice"],
        )
        .expect("insert Name2Id row");
        conn.execute(
            "CREATE TABLE Msg_test (
                local_id INTEGER,
                local_type INTEGER,
                create_time INTEGER,
                real_sender_id INTEGER,
                message_content TEXT,
                WCDB_CT_message_content INTEGER
            )",
            [],
        )
        .expect("create message table");
        conn.execute(
            "INSERT INTO Msg_test VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![1_i64, 1_i64, 1775146911_i64, 42_i64, "needle", 0_i64],
        )
        .expect("insert text message");

        let names = HashMap::from([("wxid_alice".to_string(), "Alice Contact".to_string())]);
        let group_nicknames = HashMap::from([("wxid_alice".to_string(), "同名".to_string())]);
        let rows = search_in_table(
            &conn,
            "Msg_test",
            "123@chatroom",
            true,
            &names,
            &group_nicknames,
            "needle",
            None,
            None,
            None,
            10,
        )
        .expect("search messages");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sender"].as_str(), Some("同名"));
        assert_eq!(rows[0]["sender_username"].as_str(), Some("wxid_alice"));
        assert_eq!(rows[0]["sender_contact_display"].as_str(), Some("Alice Contact"));
        assert_eq!(rows[0]["sender_group_nickname"].as_str(), Some("同名"));
    }

    /// q_attachments 是异步 + 依赖 DbCache，无法直接 unit-test 整条 pipeline。
    /// 这里锁住 attachment row 复用 `add_sender_identity` 后的最终 JSON 形状：
    /// 两个 group nickname 同为 "同名" 的成员，attachment 行可以通过 sender_username 区分。
    #[test]
    fn attachment_row_gets_stable_group_sender_identity_via_helper() {
        let names: HashMap<String, String> = HashMap::from([
            ("wxid_alice".to_string(), "Alice Contact".to_string()),
            ("wxid_bob".to_string(), "Bob Contact".to_string()),
        ]);
        let group_nicknames: HashMap<String, String> = HashMap::from([
            ("wxid_alice".to_string(), "同名".to_string()),
            ("wxid_bob".to_string(), "同名".to_string()),
        ]);

        let mut alice_row = json!({
            "attachment_id": "abc",
            "kind": "image",
            "type": "Image",
            "local_id": 1,
            "timestamp": 1775146911,
            "time": "2026-04-30 12:00",
            "sender": "同名",
        });
        add_sender_identity(&mut alice_row, true, "wxid_alice", &names, &group_nicknames);
        assert_eq!(alice_row["sender"].as_str(), Some("同名"));
        assert_eq!(alice_row["sender_username"].as_str(), Some("wxid_alice"));
        assert_eq!(alice_row["sender_contact_display"].as_str(), Some("Alice Contact"));
        assert_eq!(alice_row["sender_group_nickname"].as_str(), Some("同名"));

        let mut bob_row = json!({
            "attachment_id": "def",
            "kind": "image",
            "type": "Image",
            "local_id": 2,
            "timestamp": 1775146922,
            "time": "2026-04-30 12:00",
            "sender": "同名",
        });
        add_sender_identity(&mut bob_row, true, "wxid_bob", &names, &group_nicknames);
        assert_eq!(bob_row["sender_username"].as_str(), Some("wxid_bob"));
        // 同样 sender_group_nickname 都是 "同名"，但 sender_username 能区分
        assert_ne!(
            alice_row["sender_username"], bob_row["sender_username"],
            "sender_username 必须区分两位同名成员"
        );

        // 非群 chat 不该追加 identity 字段（行为对齐 history/search/new-messages）
        let mut private_row = json!({"attachment_id": "ghi", "sender": ""});
        add_sender_identity(&mut private_row, false, "wxid_alice", &names, &group_nicknames);
        assert!(private_row.get("sender_username").is_none());
        assert!(private_row.get("sender_contact_display").is_none());
        assert!(private_row.get("sender_group_nickname").is_none());

        // group 但 sender_username 解析为空（非常老的格式、id2u 没命中、content 也没 wxid_xxx:\n 前缀）：
        // 不要伪造空字段，整段 identity 也不追加
        let mut unknown_row = json!({"attachment_id": "jkl", "sender": ""});
        add_sender_identity(&mut unknown_row, true, "", &names, &group_nicknames);
        assert!(unknown_row.get("sender_username").is_none());
        assert!(unknown_row.get("sender_contact_display").is_none());
        assert!(unknown_row.get("sender_group_nickname").is_none());
    }

    #[test]
    fn search_in_table_filters_appmsg_by_base_type() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute(
            "CREATE TABLE Msg_test (
                local_id INTEGER,
                local_type INTEGER,
                create_time INTEGER,
                real_sender_id INTEGER,
                message_content TEXT,
                WCDB_CT_message_content INTEGER
            )",
            [],
        )
        .expect("create message table");
        conn.execute(
            "INSERT INTO Msg_test VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                1_i64,
                ((57_i64) << 32) | 49_i64,
                1775146911_i64,
                0_i64,
                r#"<msg><appmsg><title>我也没有用ai啊</title><type>57</type><content /><refermsg><displayname>不再熬夜</displayname><content>昨天用 claude 爬小红书数据来着</content></refermsg></appmsg></msg>"#,
                0_i64
            ],
        )
        .expect("insert quote message");

        let rows = search_in_table(
            &conn,
            "Msg_test",
            "wxid_r605h38n08mv22",
            false,
            &HashMap::new(),
            &HashMap::new(),
            "claude",
            None,
            None,
            Some(49),
            10,
        )
        .expect("search messages");

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["content"].as_str(),
            Some("[引用] 我也没有用ai啊\n  \u{21b3} 不再熬夜: 昨天用 claude 爬小红书数据来着")
        );
    }

    #[test]
    fn search_in_table_matches_decompressed_formatted_appmsg_content() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute(
            "CREATE TABLE Msg_test (
                local_id INTEGER,
                local_type INTEGER,
                create_time INTEGER,
                real_sender_id INTEGER,
                message_content BLOB,
                WCDB_CT_message_content INTEGER
            )",
            [],
        )
        .expect("create message table");
        let xml = r#"<msg><appmsg><title>我也没有用ai啊</title><type>57</type><content /><refermsg><displayname>不再熬夜</displayname><content>昨天用 claude 爬小红书数据来着</content></refermsg></appmsg></msg>"#;
        let compressed = zstd::encode_all(xml.as_bytes(), 0).expect("compress appmsg xml");
        conn.execute(
            "INSERT INTO Msg_test VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                1_i64,
                ((57_i64) << 32) | 49_i64,
                1775146911_i64,
                0_i64,
                compressed,
                4_i64
            ],
        )
        .expect("insert compressed quote message");

        let rows = search_in_table(
            &conn,
            "Msg_test",
            "wxid_r605h38n08mv22",
            false,
            &HashMap::new(),
            &HashMap::new(),
            "claude",
            None,
            None,
            Some(49),
            10,
        )
        .expect("search messages");

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["content"].as_str(),
            Some("[引用] 我也没有用ai啊\n  \u{21b3} 不再熬夜: 昨天用 claude 爬小红书数据来着")
        );
    }

    fn temp_db_path(name: &str) -> std::path::PathBuf {
        let unique = format!(
            "wx-cli-{}-{}-{}.db",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock before unix epoch")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }
}

fn fmt_time(ts: i64, fmt: &str) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format(fmt).to_string())
        .unwrap_or_else(|| ts.to_string())
}

// ─── 新增命令查询函数 ──────────────────────────────────────────────────────────

/// 查询有未读消息的会话
///
/// `filter`：按 chat_type 过滤，None 或空 Vec 等价于 "all"。
/// 可选值：`private` / `group` / `official` / `folded` / `all`。
/// 多选支持在 CLI 层用逗号分隔后传入多个元素。
pub async fn q_unread(
    db: &DbCache,
    names: &Names,
    limit: usize,
    filter: Option<Vec<String>>,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    let path = db
        .get("session/session.db")
        .await?
        .context("无法解密 session.db")?;

    // 归一化 filter：小写 + 去除别名。返回 None 代表"不过滤"。
    let filter_set: Option<std::collections::HashSet<&'static str>> = filter.and_then(|v| {
        let mut set = std::collections::HashSet::new();
        for raw in v {
            match raw.trim().to_lowercase().as_str() {
                "" | "all" => return None,
                "private" => {
                    set.insert("private");
                }
                "group" => {
                    set.insert("group");
                }
                "official" | "official_account" => {
                    set.insert("official_account");
                }
                "folded" | "fold" => {
                    set.insert("folded");
                }
                _ => {} // 未知值忽略，避免拼错导致什么都不返回
            }
        }
        if set.is_empty() {
            None
        } else {
            Some(set)
        }
    });

    // 有 filter 时必须全表扫：SQL LIMIT 会把想要的公众号先筛掉。
    // 无 filter 时保留 LIMIT，避免重度用户的大量未读会话拖慢默认路径。
    let has_filter = filter_set.is_some();
    let limit_val = limit;
    let rows: Vec<(String, i64, Vec<u8>, i64, i64, String, String)> =
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&path)?;
            let sql = if has_filter {
                "SELECT username, unread_count, summary, last_timestamp,
                    last_msg_type, last_msg_sender, last_sender_display_name
             FROM SessionTable WHERE unread_count > 0
             ORDER BY last_timestamp DESC"
            } else {
                "SELECT username, unread_count, summary, last_timestamp,
                    last_msg_type, last_msg_sender, last_sender_display_name
             FROM SessionTable WHERE unread_count > 0
             ORDER BY last_timestamp DESC LIMIT ?"
            };
            let mut stmt = conn.prepare(sql)?;
            let map_row = |row: &rusqlite::Row<'_>| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1).unwrap_or(0),
                    get_content_bytes(row, 2),
                    row.get::<_, i64>(3).unwrap_or(0),
                    row.get::<_, i64>(4).unwrap_or(0),
                    row.get::<_, String>(5).unwrap_or_default(),
                    row.get::<_, String>(6).unwrap_or_default(),
                ))
            };
            let rows = if has_filter {
                stmt.query_map([], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                stmt.query_map([limit_val as i64], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok::<_, anyhow::Error>(rows)
        })
        .await??;

    let mut results = Vec::new();
    let mut group_nickname_cache: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (username, unread, summary_bytes, ts, msg_type, sender, sender_name) in rows {
        let chat_type = chat_type_of(&username, names);
        if let Some(ref set) = filter_set {
            if !set.contains(chat_type) {
                continue;
            }
        }
        if results.len() >= limit {
            break;
        }

        let display = names.display(&username);
        let is_group = chat_type == "group";
        let summary = decompress_or_str(&summary_bytes);
        let summary = strip_group_prefix(&summary);
        let sender_display = if is_group && !sender.is_empty() {
            if !group_nickname_cache.contains_key(&username) {
                let nicknames = load_group_nicknames(db, &username)
                    .await
                    .unwrap_or_default();
                group_nickname_cache.insert(username.clone(), nicknames);
            }
            let empty = HashMap::new();
            let group_nicknames = group_nickname_cache.get(&username).unwrap_or(&empty);
            sender_display(&sender, &sender_name, &names.map, group_nicknames)
        } else {
            String::new()
        };
        results.push(json!({
            "chat": display,
            "username": username,
            "is_group": is_group,
            "chat_type": chat_type,
            "unread": unread,
            "last_msg_type": fmt_type(msg_type),
            "last_sender": sender_display,
            "summary": summary,
            "timestamp": ts,
            "time": fmt_time(ts, "%m-%d %H:%M"),
        }));
    }
    let total = results.len();
    let latest_ts = results
        .first()
        .and_then(|v| v.get("timestamp"))
        .and_then(|v| v.as_i64());
    let unknown_shards = current_unknown_shards(db, names);
    let meta = Meta {
        chat_latest_timestamp: latest_ts,
        chat_latest_db: latest_ts.map(|_| "session/session.db".to_string()),
        session_last_timestamp: None,
        shards_scanned: 0,
        shards_hit: 0,
        unknown_shards: unknown_shards.clone(),
        status: derive_status(latest_ts, None, &unknown_shards, false),
        per_shard_latest: if with_meta || debug_source {
            Some(HashMap::new())
        } else {
            None
        },
        cache_mode_per_shard: None,
        shard_paths: None,
    };
    Ok(json!({ "sessions": results, "total": total, "meta": meta }))
}

/// 查询群成员：优先从 contact.db 的 chatroom_member/chat_room 表获取完整列表，
/// 若表不存在则退化为从消息记录聚合有发言记录的成员
pub async fn q_members(db: &DbCache, names: &Names, chat: &str) -> Result<Value> {
    let username =
        resolve_username(chat, names)?.with_context(|| format!("找不到联系人: {}", chat))?;

    if !username.contains("@chatroom") {
        anyhow::bail!("'{}' 不是群聊，无法查看群成员", names.display(&username));
    }

    let display = names.display(&username);
    let names_map = names.map.clone();

    // 优先路径：contact.db → chatroom_member + chat_room（完整成员列表）
    if let Some(contact_p) = db.get("contact/contact.db").await? {
        let uname2 = username.clone();
        let names_map2 = names_map.clone();

        let members_opt: Option<Vec<Value>> = tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&contact_p)?;

            let has_table: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='chatroom_member'",
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);

            if !has_table {
                return Ok::<_, anyhow::Error>(None);
            }

            // 从 chat_room 表获取整数 room_id 和群主
            // WeChat 不同版本列名可能不同：username / chat_room_name / name
            let (room_id, owner): (i64, String) = [
                "SELECT id, owner FROM chat_room WHERE username = ?",
                "SELECT id, owner FROM chat_room WHERE chat_room_name = ?",
                "SELECT id, owner FROM chat_room WHERE name = ?",
            ]
            .iter()
            .find_map(|sql| {
                conn.query_row(sql, [&uname2], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1).unwrap_or_default(),
                    ))
                })
                .ok()
            })
            .unwrap_or((0, String::new()));

            if room_id == 0 {
                return Ok::<_, anyhow::Error>(None);
            }

            let mut stmt = conn.prepare(
                "SELECT c.username, c.nick_name, c.remark
                 FROM chatroom_member cm
                 LEFT JOIN contact c ON c.id = cm.member_id
                 WHERE cm.room_id = ?",
            )?;
            let raw: Vec<(String, String, String)> = stmt
                .query_map([room_id], |row| {
                    Ok((
                        row.get::<_, String>(0).unwrap_or_default(),
                        row.get::<_, String>(1).unwrap_or_default(),
                        row.get::<_, String>(2).unwrap_or_default(),
                    ))
                })?
                .filter_map(|r| r.ok())
                .filter(|(uid, _, _)| !uid.is_empty())
                .collect();

            if raw.is_empty() {
                return Ok(None);
            }

            let target_usernames: HashSet<String> =
                raw.iter().map(|(uid, _, _)| uid.clone()).collect();
            let group_nicknames =
                load_group_nickname_map_from_conn(&conn, &uname2, Some(&target_usernames));

            let mut members: Vec<Value> = raw
                .iter()
                .map(|(uid, nick, remark)| {
                    let contact_display = contact_display(uid, nick, remark, &names_map2);
                    let group_nickname = group_nicknames.get(uid).cloned().unwrap_or_default();
                    let disp = if group_nickname.is_empty() {
                        contact_display.clone()
                    } else {
                        group_nickname.clone()
                    };
                    let is_owner = uid == &owner && !owner.is_empty();
                    json!({
                        "username": uid,
                        "display": disp,
                        "contact_display": contact_display,
                        "group_nickname": group_nickname,
                        "is_owner": is_owner,
                    })
                })
                .collect();

            // 群主排首位，其余按 display 字典序
            members.sort_by(|a, b| {
                let ao = a["is_owner"].as_bool().unwrap_or(false);
                let bo = b["is_owner"].as_bool().unwrap_or(false);
                if ao != bo {
                    return bo.cmp(&ao);
                }
                a["display"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["display"].as_str().unwrap_or(""))
            });

            Ok(Some(members))
        })
        .await??;

        if let Some(members) = members_opt {
            return Ok(json!({
                "chat": display,
                "username": username,
                "count": members.len(),
                "members": members,
            }));
        }
    }

    // 降级路径：从消息记录中聚合发言过的成员（必须 open_query_conn，path 是加密源）
    let (shards, _) = find_msg_shards(db, names, &username, None, None).await?;
    if shards.is_empty() {
        return Ok(json!({
            "chat": display,
            "username": username,
            "count": 0,
            "members": [],
        }));
    }

    let mut sender_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    for shard in &shards {
        let Some((conn, _)) = db.open_query_conn(&shard.rel_key).await? else {
            continue;
        };
        let tname = shard.table.clone();
        let uname = username.clone();

        let senders: Vec<String> = tokio::task::spawn_blocking(move || {
            let id2u = load_id2u(&conn);
            let mut stmt = conn.prepare(&format!(
                "SELECT DISTINCT real_sender_id FROM [{}] WHERE real_sender_id > 0",
                tname
            ))?;
            let ids: Vec<i64> = stmt
                .query_map([], |row| row.get(0))?
                .filter_map(|r| r.ok())
                .collect();
            let senders: Vec<String> = ids
                .iter()
                .filter_map(|id| id2u.get(id))
                .filter(|u| *u != &uname)
                .cloned()
                .collect();
            Ok::<_, anyhow::Error>(senders)
        })
        .await??;

        sender_set.extend(senders);
    }

    let group_nicknames = load_group_nicknames(db, &username)
        .await
        .unwrap_or_default();
    let mut members: Vec<Value> = sender_set
        .iter()
        .map(|u| {
            let contact_display = names_map.get(u).cloned().unwrap_or_else(|| u.clone());
            let group_nickname = group_nicknames.get(u).cloned().unwrap_or_default();
            let display = if group_nickname.is_empty() {
                contact_display.clone()
            } else {
                group_nickname.clone()
            };
            json!({
                "username": u,
                "display": display,
                "contact_display": contact_display,
                "group_nickname": group_nickname,
                "is_owner": false,
            })
        })
        .collect();
    members.sort_by(|a, b| {
        a["display"]
            .as_str()
            .unwrap_or("")
            .cmp(b["display"].as_str().unwrap_or(""))
    });

    Ok(json!({
        "chat": display,
        "username": username,
        "count": members.len(),
        "members": members,
    }))
}

/// 查询新消息：以 session.db 的 last_timestamp 作为 inbox 索引，
/// 只查询 last_timestamp > state[username] 的会话，精确且高效
pub async fn q_new_messages(
    db: &DbCache,
    names: &Names,
    state: Option<HashMap<String, i64>>,
    limit: usize,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    // 首次运行（state=None）或未见过的会话，用 24h 前作为起点，
    // 避免第一次运行时把全量历史消息涌入
    let fallback_ts = chrono::Utc::now().timestamp() - 86400;

    // 1. 从 session.db 读取所有会话的当前 last_timestamp
    let session_path = db
        .get("session/session.db")
        .await?
        .context("无法解密 session.db")?;

    let all_sessions: Vec<(String, i64)> = tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&session_path)?;
        let mut stmt = conn.prepare(
            "SELECT username, last_timestamp FROM SessionTable WHERE last_timestamp > 0",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1).unwrap_or(0)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok::<_, anyhow::Error>(rows)
    })
    .await??;

    // 2. 记录 session.db 的当前快照（用于构建 new_state 基础）
    let session_ts_map: HashMap<String, i64> = all_sessions
        .iter()
        .map(|(u, ts)| (u.clone(), *ts))
        .collect();

    // 3. 找出有新消息的会话
    // 不在 state 中的会话（首次运行或新会话）以 fallback_ts 为基准
    let changed: Vec<(String, i64)> = all_sessions
        .into_iter()
        .filter(|(uname, ts)| {
            let last_known = state
                .as_ref()
                .and_then(|m| m.get(uname))
                .copied()
                .unwrap_or(fallback_ts);
            *ts > last_known
        })
        .collect();

    let unknown_shards = current_unknown_shards(db, names);

    if changed.is_empty() {
        let meta = meta_for_global_query(
            0,
            0,
            unknown_shards,
            true,
            with_meta,
            debug_source,
            Some(HashMap::new()),
            Some(HashMap::new()),
        );
        return Ok(json!({
            "count": 0,
            "messages": [],
            "new_state": session_ts_map,
            "meta": meta,
        }));
    }

    // 4. 只查询有新消息的会话的消息表
    // per_table_limit 取 limit*5 防止单表截断，最终由全局 truncate 收尾
    let per_table_limit = limit.saturating_mul(5).max(200);
    let mut all_msgs: Vec<Value> = Vec::new();
    let mut scanned_rel_keys: HashSet<String> = HashSet::new();
    let mut hit_rel_keys: HashSet<String> = HashSet::new();
    let mut cache_modes: HashMap<String, String> = HashMap::new();
    let mut shard_paths: HashMap<String, String> = HashMap::new();

    for (uname, _) in &changed {
        let since_ts = state
            .as_ref()
            .and_then(|m| m.get(uname))
            .copied()
            .unwrap_or(fallback_ts);
        // 用 since 做分片时间路由，跳过冷库
        let since_for_route = Some(since_ts.saturating_add(1));
        let (shards, _) = find_msg_shards(db, names, uname, since_for_route, None).await?;
        if shards.is_empty() {
            continue;
        }
        for shard in &shards {
            scanned_rel_keys.insert(shard.rel_key.clone());
            cache_modes.insert(shard.rel_key.clone(), shard.cache_mode.as_str().to_string());
            shard_paths.insert(
                shard.rel_key.clone(),
                shard.path.to_string_lossy().into_owned(),
            );
        }

        let display = names.display(uname);
        let chat_type = chat_type_of(uname, names);
        let is_group = chat_type == "group";
        let group_nicknames = if is_group {
            load_group_nicknames(db, uname).await.unwrap_or_default()
        } else {
            HashMap::new()
        };

        for shard in &shards {
            let rel = shard.rel_key.clone();
            let tname = shard.table.clone();
            let uname2 = uname.clone();
            let display2 = display.clone();
            let names_map = names.map.clone();
            let emoticon_captions2 = names.emoticon_captions.clone();
            let group_nicknames2 = group_nicknames.clone();
            let tname_for_log = tname.clone();
            let rel_key_for_hit = shard.rel_key.clone();

            let Some((conn, _)) = db.open_query_conn(&rel).await? else {
                eprintln!("[new-messages] open failed for {}", rel);
                continue;
            };

            let msgs: Vec<Value> = match tokio::task::spawn_blocking(move || {
                let id2u = load_id2u(&conn);

                let sql = format!(
                    "SELECT local_id, local_type, create_time, real_sender_id,
                            message_content, WCDB_CT_message_content
                     FROM [{}] WHERE create_time > ? ORDER BY create_time ASC LIMIT ?",
                    tname
                );
                let rows: Vec<_> = conn
                    .prepare(&sql)
                    .and_then(|mut stmt| {
                        stmt.query_map(rusqlite::params![since_ts, per_table_limit as i64], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, i64>(2)?,
                                row.get::<_, i64>(3)?,
                                get_content_bytes(row, 4),
                                row.get::<_, i64>(5).unwrap_or(0),
                            ))
                        })
                        .map(|it| it.filter_map(|r| r.ok()).collect())
                    })
                    .unwrap_or_default();

                let mut result = Vec::new();
                for (local_id, local_type, ts, real_sender_id, content_bytes, ct) in rows {
                    let content = decompress_message(&content_bytes, ct);
                    let sender_username = sender_username(real_sender_id, &content, is_group, &uname2, &id2u);
                    let sender = sender_label(
                        real_sender_id,
                        &content,
                        is_group,
                        &uname2,
                        &id2u,
                        &names_map,
                        &group_nicknames2,
                    );
                    let text = fmt_content_with_captions(
                        local_id,
                        local_type,
                        &content,
                        is_group,
                        Some(&emoticon_captions2),
                    );
                    let url = appmsg_url_for_message(local_type, &content);
                    let mut msg = json!({
                        "chat": display2,
                        "username": uname2,
                        "is_group": is_group,
                        "chat_type": chat_type,
                        "timestamp": ts,
                        "time": fmt_time(ts, "%Y-%m-%d %H:%M"),
                        "sender": sender,
                        "content": text,
                        "type": fmt_type(local_type),
                    });
                    attach_type_fields(&mut msg, local_type, &content);
                    add_sender_identity(&mut msg, is_group, &sender_username, &names_map, &group_nicknames2);
                    if let Some(u) = url {
                        msg["url"] = serde_json::Value::String(u);
                    }
                    result.push(msg);
                }
                Ok::<_, anyhow::Error>(result)
            })
            .await
            {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    eprintln!("[new-messages] skip {}: {}", tname_for_log, e);
                    continue;
                }
                Err(e) => {
                    eprintln!("[new-messages] task error: {}", e);
                    continue;
                }
            };

            if !msgs.is_empty() {
                hit_rel_keys.insert(rel_key_for_hit);
            }
            all_msgs.extend(msgs);
        }
    }

    all_msgs.sort_by_key(|m| m["timestamp"].as_i64().unwrap_or(0));
    all_msgs.truncate(limit);

    // 5. 重建 new_state，防止全局 limit 截断导致消息永久丢失：
    //    - 未变化的会话：沿用 session.db 的 last_timestamp（即 session_ts_map）
    //    - 变化但全被截断（无消息在最终结果中）：
    //        * 后续调用 (state=Some)：保留旧 since_ts，下次重试拿这部分消息
    //        * 首次调用 (state=None)：advance 到 session_ts，避免 since_ts 锁死在
    //          fallback_ts 导致后续每次都回扫 24h。窗口会随调用次数 + 时间累积扩大，
    //          性能持续衰退。代价：首次 + 被截断会话的老消息看不到，需走 `wx history`。
    //    - 变化且有消息返回：advance 到该会话在结果中的最大 timestamp（增量 fetch 标准语义）
    let returned_max_ts: HashMap<String, i64> = {
        let mut m: HashMap<String, i64> = HashMap::new();
        for msg in &all_msgs {
            if let (Some(u), Some(ts)) = (msg["username"].as_str(), msg["timestamp"].as_i64()) {
                let e = m.entry(u.to_string()).or_insert(0);
                if ts > *e {
                    *e = ts;
                }
            }
        }
        m
    };
    let mut new_state = session_ts_map;
    for (uname, _) in &changed {
        let in_results = returned_max_ts.contains_key(uname);
        let prev = state.as_ref().and_then(|m| m.get(uname)).copied();
        let next_ts = match (in_results, prev) {
            (true, _) => {
                // 有消息返回：advance 到 returned_max；返回的最大 ts 通常 ≤ session_ts，
                // 这样下次查 `since > returned_max` 仍能拿到 returned_max..session_ts 的截断尾巴。
                returned_max_ts[uname]
            }
            (false, Some(prev)) => prev, // 后续 + 截断：保持旧 since
            (false, None) => {
                // 首次 + 截断：advance 到 session_ts 兜底，避免 since_ts 锁死。
                new_state.get(uname).copied().unwrap_or(fallback_ts)
            }
        };
        new_state.insert(uname.clone(), next_ts);
    }

    let meta = meta_for_global_query(
        scanned_rel_keys.len(),
        hit_rel_keys.len(),
        unknown_shards,
        true,
        with_meta,
        debug_source,
        Some(cache_modes),
        Some(shard_paths),
    );

    Ok(json!({
        "count": all_msgs.len(),
        "messages": all_msgs,
        "new_state": new_state,
        "meta": meta,
    }))
}

/// 查询收藏内容（favorite/favorite.db 的 fav_db_item 表）
pub async fn q_favorites(
    db: &DbCache,
    limit: usize,
    fav_type: Option<i64>,
    query: Option<String>,
) -> Result<Value> {
    let path = db
        .get("favorite/favorite.db")
        .await?
        .context("找不到 favorite.db，请确认微信数据目录")?;

    let rows: Vec<Value> = tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&path)?;

        let mut clauses: Vec<&'static str> = Vec::new();
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(t) = fav_type {
            clauses.push("type = ?");
            params.push(Box::new(t));
        }
        let like_str: Option<String> = query.map(|q| {
            let esc = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{}%", esc)
        });
        if let Some(ref s) = like_str {
            clauses.push("content LIKE ? ESCAPE '\\'");
            params.push(Box::new(s.clone()));
        }

        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        params.push(Box::new(limit as i64));

        let sql = format!(
            "SELECT local_id, type, update_time, content, fromusr, realchatname
             FROM fav_db_item {} ORDER BY update_time DESC LIMIT ?",
            where_clause
        );

        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<Value> = stmt
            .query_map(params_ref.as_slice(), |row| {
                Ok((
                    row.get::<_, i64>(0).unwrap_or(0),
                    row.get::<_, i64>(1).unwrap_or(0),
                    row.get::<_, i64>(2).unwrap_or(0),
                    row.get::<_, String>(3).unwrap_or_default(),
                    row.get::<_, String>(4).unwrap_or_default(),
                    row.get::<_, String>(5).unwrap_or_default(),
                ))
            })?
            .filter_map(|r| r.ok())
            .map(|(local_id, ftype, ts, content, fromusr, chatname)| {
                let type_str = match ftype {
                    1 => "文本",
                    2 => "图片",
                    5 => "文章",
                    19 => "名片",
                    20 => "视频",
                    _ => "其他",
                };
                // 安全截断（按 Unicode 字符而非字节）
                let preview: String = content.chars().take(100).collect();
                let preview = if content.chars().count() > 100 {
                    format!("{}...", preview)
                } else {
                    preview
                };
                // WeChat 部分版本的 update_time 为毫秒，10位以上判定为毫秒后转秒
                let ts_secs = if ts > 9_999_999_999 { ts / 1000 } else { ts };
                let mut item = json!({
                    "id": local_id,
                    "type": type_str,
                    "type_num": ftype,
                    "time": fmt_time(ts_secs, "%Y-%m-%d %H:%M"),
                    "timestamp": ts_secs,
                    "preview": preview,
                    "from": fromusr,
                    "chat": chatname,
                });
                if ftype == 5 {
                    if let Some(url) = extract_favorite_url(&content) {
                        item["url"] = Value::String(url);
                    }
                }
                item
            })
            .collect();

        Ok::<_, anyhow::Error>(rows)
    })
    .await??;

    Ok(json!({
        "count": rows.len(),
        "items": rows,
    }))
}

/// 聊天统计：消息总数、类型分布、发言排行、24小时分布
pub async fn q_stats(
    db: &DbCache,
    names: &Names,
    chat: &str,
    since: Option<i64>,
    until: Option<i64>,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    let username =
        resolve_username(chat, names)?.with_context(|| format!("找不到联系人: {}", chat))?;
    let display = names.display(&username);
    let chat_type = chat_type_of(&username, names);
    let is_group = chat_type == "group";

    let (shards, scanned) = find_msg_shards(db, names, &username, None, None).await?;
    if shards.is_empty() {
        anyhow::bail!("找不到 {} 的消息记录", display);
    }

    // 跨所有分片 DB 累计统计
    let mut total: i64 = 0;
    let mut type_counts: HashMap<String, i64> = HashMap::new();
    let mut sender_counts: HashMap<String, i64> = HashMap::new();
    let mut hour_counts = [0i64; 24];
    let group_nicknames = if is_group {
        load_group_nicknames(db, &username)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };
    let mut shard_hits = 0usize;

    for shard in &shards {
        let rel = shard.rel_key.clone();
        let tname = shard.table.clone();
        let uname = username.clone();
        let is_group2 = is_group;

        let Some((conn, _)) = db.open_query_conn(&rel).await? else {
            continue;
        };

        // 用 SQL GROUP BY 在数据库侧聚合，避免把全量消息内容加载进内存
        let result: (i64, HashMap<String, i64>, HashMap<String, i64>, [i64; 24]) =
            tokio::task::spawn_blocking(move || {
                let id2u = load_id2u(&conn);

                let mut clauses = Vec::new();
                let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                if let Some(s) = since {
                    clauses.push("create_time >= ?");
                    params.push(Box::new(s));
                }
                if let Some(u) = until {
                    clauses.push("create_time <= ?");
                    params.push(Box::new(u));
                }
                let where_clause = if clauses.is_empty() {
                    String::new()
                } else {
                    format!("WHERE {}", clauses.join(" AND "))
                };
                let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                    params.iter().map(|p| p.as_ref()).collect();

                // 1. 总数
                let count: i64 = conn.query_row(
                    &format!("SELECT COUNT(*) FROM [{}] {}", tname, where_clause),
                    params_ref.as_slice(),
                    |row| row.get(0),
                ).unwrap_or(0);

                // 2. 类型分布：SQL GROUP BY，不加载消息内容
                let type_sql = format!(
                    "SELECT (local_type & 0xFFFFFFFF), COUNT(*) FROM [{}] {} GROUP BY (local_type & 0xFFFFFFFF)",
                    tname, where_clause
                );
                let mut type_c: HashMap<String, i64> = HashMap::new();
                if let Ok(mut stmt) = conn.prepare(&type_sql) {
                    let _ = stmt.query_map(params_ref.as_slice(), |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    }).map(|rows| {
                        for r in rows.flatten() {
                            *type_c.entry(fmt_type(r.0)).or_insert(0) += r.1;
                        }
                    });
                }

                // 3. 小时分布：只取时间戳，不加载消息内容
                let hour_sql = format!(
                    "SELECT create_time FROM [{}] {}",
                    tname, where_clause
                );
                let mut hour_c = [0i64; 24];
                if let Ok(mut stmt) = conn.prepare(&hour_sql) {
                    let _ = stmt.query_map(params_ref.as_slice(), |row| row.get::<_, i64>(0))
                        .map(|rows| {
                            for ts in rows.flatten() {
                                if let Some(dt) = Local.timestamp_opt(ts, 0).single() {
                                    let h = dt.hour() as usize;
                                    if h < 24 { hour_c[h] += 1; }
                                }
                            }
                        });
                }

                // 4. 发言排行：只取 real_sender_id，不加载消息内容
                // where_clause 可能已含 WHERE，用 AND 追加而非重复写 WHERE
                let sender_filter = if where_clause.is_empty() {
                    "WHERE real_sender_id > 0".to_string()
                } else {
                    format!("{} AND real_sender_id > 0", where_clause)
                };
                let sender_sql = format!(
                    "SELECT real_sender_id, COUNT(*) FROM [{}] {} GROUP BY real_sender_id",
                    tname, sender_filter
                );
                let mut sender_c: HashMap<String, i64> = HashMap::new();
                if is_group2 {
                    if let Ok(mut stmt) = conn.prepare(&sender_sql) {
                        let _ = stmt.query_map(params_ref.as_slice(), |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                        }).map(|rows| {
                            for (id, cnt) in rows.flatten() {
                                if let Some(u) = id2u.get(&id) {
                                    if u != &uname {
                                        *sender_c.entry(u.clone()).or_insert(0) += cnt;
                                    }
                                }
                            }
                        });
                    }
                }

                Ok::<_, anyhow::Error>((count, type_c, sender_c, hour_c))
            }).await??;

        let (count, type_c, sender_c, hour_c) = result;
        if count > 0 {
            shard_hits += 1;
        }
        total += count;
        for (k, v) in type_c {
            *type_counts.entry(k).or_insert(0) += v;
        }
        for (k, v) in sender_c {
            *sender_counts.entry(k).or_insert(0) += v;
        }
        for i in 0..24 {
            hour_counts[i] += hour_c[i];
        }
    }

    // 类型分布，按数量降序
    let mut by_type: Vec<Value> = type_counts
        .iter()
        .map(|(t, c)| json!({ "type": t, "count": c }))
        .collect();
    by_type.sort_by_key(|v| std::cmp::Reverse(v["count"].as_i64().unwrap_or(0)));

    // 发言排行，Top 10
    let top_senders = group_top_senders(&sender_counts, &names.map, &group_nicknames, 10);

    // 24小时分布
    let by_hour: Vec<Value> = hour_counts
        .iter()
        .enumerate()
        .map(|(h, c)| json!({ "hour": h, "count": c }))
        .collect();
    let windowed = since.is_some() || until.is_some();
    let unknown_shards = current_unknown_shards(db, names);
    let session_ts = session_last_timestamp(db, &username).await;
    let meta = meta_for_shards(
        scanned,
        &shards,
        shard_hits,
        unknown_shards,
        session_ts,
        windowed,
        with_meta,
        debug_source,
    );

    Ok(json!({
        "chat": display,
        "username": username,
        "is_group": is_group,
        "chat_type": chat_type,
        "total": total,
        "by_type": by_type,
        "top_senders": top_senders,
        "by_hour": by_hour,
        "meta": meta,
    }))
}

/// 查询朋友圈互动通知（点赞 + 评论），对应微信 app 右上角的红点入口。
/// 空 `content` 是点赞，非空是评论正文。
pub async fn q_sns_notifications(
    db: &DbCache,
    names: &Names,
    limit: usize,
    since: Option<i64>,
    until: Option<i64>,
    include_read: bool,
) -> Result<Value> {
    let path = db.get("sns/sns.db").await?.context("无法解密 sns.db")?;

    let path2 = path.clone();
    type Row = (i64, i64, i64, i64, String, String, String, String, String);
    let rows: Vec<Row> = tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&path2)?;
        let mut clauses: Vec<&str> = Vec::new();
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if !include_read {
            clauses.push("is_unread = 1");
        }
        if let Some(s) = since {
            clauses.push("create_time >= ?");
            params.push(Box::new(s));
        }
        if let Some(u) = until {
            clauses.push("create_time <= ?");
            params.push(Box::new(u));
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT local_id, create_time, type, feed_id, from_username, from_nickname, content,
                    to_username, to_nickname
             FROM SnsMessage_tmp3 {} ORDER BY create_time DESC LIMIT ?",
            where_clause
        );
        params.push(Box::new(limit as i64));
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2).unwrap_or(0),
                    row.get::<_, i64>(3).unwrap_or(0),
                    row.get::<_, String>(4).unwrap_or_default(),
                    row.get::<_, String>(5).unwrap_or_default(),
                    row.get::<_, String>(6).unwrap_or_default(),
                    row.get::<_, String>(7).unwrap_or_default(),
                    row.get::<_, String>(8).unwrap_or_default(),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok::<_, anyhow::Error>(rows)
    })
    .await??;

    // 一次性取出涉及的 feed 原帖，避免 N+1 查询
    let feed_ids: Vec<i64> = {
        let mut v: Vec<i64> = rows.iter().map(|r| r.3).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let path3 = path.clone();
    let feed_ids_clone = feed_ids.clone();
    let feeds: HashMap<i64, (String, String)> = tokio::task::spawn_blocking(move || {
        if feed_ids_clone.is_empty() {
            return Ok::<_, anyhow::Error>(HashMap::new());
        }
        let conn = Connection::open(&path3)?;
        let placeholders = std::iter::repeat("?")
            .take(feed_ids_clone.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT tid, user_name, content FROM SnsTimeLine WHERE tid IN ({})",
            placeholders
        );
        let params: Vec<&dyn rusqlite::types::ToSql> = feed_ids_clone
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let mut map = HashMap::new();
        let mut rows2 = stmt.query(params.as_slice())?;
        while let Some(row) = rows2.next()? {
            let tid: i64 = row.get(0)?;
            let author: String = row.get::<_, String>(1).unwrap_or_default();
            let content: String = row.get::<_, String>(2).unwrap_or_default();
            let preview = extract_xml_text(&content, "contentDesc")
                .map(|s| s.chars().take(60).collect::<String>())
                .unwrap_or_default();
            // 原帖 user_name 偶尔为空（转发帖），再从 XML 兜一下
            let author = if author.is_empty() {
                extract_xml_text(&content, "username").unwrap_or_default()
            } else {
                author
            };
            map.insert(tid, (author, preview));
        }
        Ok(map)
    })
    .await??;

    let mut out = Vec::with_capacity(rows.len());
    for (_local_id, ct, _typ, fid, from_u, from_nick, content, to_u, to_nick) in rows {
        let kind = if content.trim().is_empty() {
            "like"
        } else {
            "comment"
        };
        let display = if !from_nick.is_empty() {
            from_nick.clone()
        } else {
            names.display(&from_u)
        };
        let (feed_author_u, feed_preview) = feeds.get(&fid).cloned().unwrap_or_default();
        let feed_author_display = if feed_author_u.is_empty() {
            String::new()
        } else {
            names.display(&feed_author_u)
        };
        let mut item = json!({
            "type": kind,
            "time": fmt_time(ct, "%m-%d %H:%M"),
            "timestamp": ct,
            "from_username": from_u,
            "from_nickname": display,
            "content": content,
            "feed_id": fid,
            "feed_author_username": feed_author_u,
            "feed_author": feed_author_display,
            "feed_preview": feed_preview,
        });
        if !to_u.is_empty() {
            item["to_username"] = Value::String(to_u.clone());
            let to_disp = if !to_nick.is_empty() {
                to_nick
            } else {
                names.display(&to_u)
            };
            item["to_nickname"] = Value::String(to_disp);
        } else if !to_nick.is_empty() {
            item["to_nickname"] = Value::String(to_nick);
        }
        out.push(item);
    }
    let total = out.len();
    Ok(json!({ "notifications": out, "total": total }))
}

// 朋友圈扫描的硬上限：单次查询最多解析这么多行 SnsTimeLine，
// 防止用户传超大 limit 或者底层数据异常时把 daemon 卡住。
// 当前账号 ~10k+ 帖子，5w 上限留足缓冲。
const SNS_MAX_LIMIT: usize = 10_000;
const SNS_MAX_SCAN: usize = 50_000;

/// 转义 SQL LIKE 模式中的元字符。配合 `ESCAPE '\\'` 使用。
/// 反斜杠必须最先转义，否则后续替换出的 `\%` / `\_` 会被再次吞掉。
fn escape_like_pattern(s: &str) -> String {
    s.replace('\\', r"\\")
        .replace('%', r"\%")
        .replace('_', r"\_")
}

fn xml_child<'a, 'input>(node: Node<'a, 'input>, tag: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.has_tag_name(tag))
}

fn xml_text<'a, 'input>(node: Option<Node<'a, 'input>>) -> Option<String> {
    node.and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn xml_attr<'a, 'input>(node: Option<Node<'a, 'input>>, attr: &str) -> Option<String> {
    node.and_then(|n| n.attribute(attr))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn insert_media_string(out: &mut serde_json::Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        out.insert(key.to_string(), Value::String(value));
    }
}

fn insert_media_i64(out: &mut serde_json::Map<String, Value>, key: &str, value: Option<i64>) {
    if let Some(value) = value {
        out.insert(key.to_string(), Value::from(value));
    }
}

/// 从已经定位到的 `<TimelineObject>` 节点里抽 `<mediaList>/<media>` 数组。
/// 字段名与 artifacts 仓库 `wechat_sns_dump.py::_parse_media` 对齐，
/// 便于跨实现 diff。缺失字段直接省略（不输出 null），供下游代理图片 / 离线渲染。
fn parse_media_from_timeline(timeline: Node) -> Vec<Value> {
    let Some(media_list) =
        xml_child(timeline, "ContentObject").and_then(|node| xml_child(node, "mediaList"))
    else {
        return Vec::new();
    };

    media_list
        .children()
        .filter(|node| node.is_element() && node.has_tag_name("media"))
        .map(|media| {
            let url_el = xml_child(media, "url");
            let thumb_el = xml_child(media, "thumb");
            let size_el = xml_child(media, "size");
            let enc_el = xml_child(media, "enc");
            let mut out = serde_json::Map::new();

            insert_media_string(&mut out, "id", xml_text(xml_child(media, "id")));
            insert_media_string(&mut out, "type", xml_text(xml_child(media, "type")));
            insert_media_string(&mut out, "sub_type", xml_text(xml_child(media, "sub_type")));
            insert_media_string(&mut out, "url", xml_text(url_el));
            insert_media_string(&mut out, "thumb", xml_text(thumb_el));
            insert_media_string(&mut out, "md5", xml_attr(url_el, "md5"));
            insert_media_string(&mut out, "url_key", xml_attr(url_el, "key"));
            insert_media_string(&mut out, "url_token", xml_attr(url_el, "token"));
            insert_media_string(&mut out, "url_enc_idx", xml_attr(url_el, "enc_idx"));
            insert_media_string(&mut out, "enc_key", xml_attr(enc_el, "key"));
            insert_media_string(&mut out, "thumb_key", xml_attr(thumb_el, "key"));
            insert_media_string(&mut out, "thumb_token", xml_attr(thumb_el, "token"));
            insert_media_string(&mut out, "thumb_enc_idx", xml_attr(thumb_el, "enc_idx"));
            insert_media_i64(
                &mut out,
                "width",
                xml_attr(size_el, "width").and_then(|v| v.parse::<i64>().ok()),
            );
            insert_media_i64(
                &mut out,
                "height",
                xml_attr(size_el, "height").and_then(|v| v.parse::<i64>().ok()),
            );
            insert_media_i64(
                &mut out,
                "total_size",
                xml_attr(size_el, "totalSize").and_then(|v| v.parse::<i64>().ok()),
            );
            insert_media_string(
                &mut out,
                "video_md5",
                xml_attr(url_el, "videomd5").or_else(|| xml_text(xml_child(media, "videomd5"))),
            );
            insert_media_i64(
                &mut out,
                "video_duration",
                xml_text(xml_child(media, "videoDuration")).and_then(|v| v.parse::<i64>().ok()),
            );
            if let Some(live_media) =
                xml_child(media, "LivePhoto").and_then(|lp| xml_child(lp, "liveMedia"))
            {
                let lp_url = xml_child(live_media, "url");
                let lp_enc = xml_child(live_media, "enc");
                insert_media_string(&mut out, "live_photo_url", xml_text(lp_url));
                insert_media_string(
                    &mut out,
                    "live_photo_enc_key",
                    xml_attr(lp_enc, "key").or_else(|| xml_attr(lp_url, "key")),
                );
            }

            Value::Object(out)
        })
        .collect()
}

/// 从 `SnsTimeLine.content` 整段 XML 抽 media[]。仅供单测使用 —— 生产路径走
/// `parse_post_xml`，那边已经把整份 doc parse 一次直接复用 timeline 节点。
#[cfg(test)]
fn parse_post_media(xml: &str) -> Vec<Value> {
    let Ok(doc) = Document::parse(xml) else {
        return Vec::new();
    };
    let Some(timeline) = doc.descendants().find(|n| n.has_tag_name("TimelineObject")) else {
        return Vec::new();
    };
    parse_media_from_timeline(timeline)
}

/// SnsTimeLine 行解析产物。不含 display name（依赖 Names，需要出 spawn_blocking 再补）。
struct ParsedPost {
    tid: i64,
    create_time: i64,
    author_username: String,
    content: String,
    content_type: String,
    link_title: String,
    link_url: String,
    link_desc: String,
    finder_feed: Option<Value>,
    app_name: String,
    music: Option<Value>,
    media: Vec<Value>,
    location: String,
    location_detail: Option<Value>,
}

fn parse_location_detail(timeline: Node) -> (String, Option<Value>) {
    let Some(loc) = xml_child(timeline, "location") else {
        return (String::new(), None);
    };
    let poi_name = xml_attr(Some(loc), "poiName");
    let city = xml_attr(Some(loc), "city");
    let country = xml_attr(Some(loc), "country");
    let poi_address = xml_attr(Some(loc), "poiAddress");
    // 微信 XML 的 location 属性把经纬度写反了：latitude 实际是经度，longitude 实际是纬度
    let lng = xml_attr(Some(loc), "latitude")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| *v != 0.0);
    let lat = xml_attr(Some(loc), "longitude")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| *v != 0.0);

    let display = poi_name
        .clone()
        .or_else(|| city.clone())
        .unwrap_or_default();

    let mut detail = serde_json::Map::new();
    insert_media_string(&mut detail, "country", country);
    insert_media_string(&mut detail, "city", city);
    insert_media_string(&mut detail, "poi_name", poi_name);
    insert_media_string(&mut detail, "poi_address", poi_address);
    if let (Some(lat), Some(lng)) = (lat, lng) {
        detail.insert("lat".into(), json!(lat));
        detail.insert("lng".into(), json!(lng));
    }
    let detail_val = if detail.is_empty() {
        None
    } else {
        Some(Value::Object(detail))
    };
    (display, detail_val)
}

fn parse_music_share(content_obj: Node) -> Option<Value> {
    let ms = xml_child(content_obj, "musicShareItem")?;
    let mut out = serde_json::Map::new();
    insert_media_string(&mut out, "singer", xml_text(xml_child(ms, "mvSingerName")));
    insert_media_string(&mut out, "album", xml_text(xml_child(ms, "mvAlbumName")));
    insert_media_i64(
        &mut out,
        "duration_ms",
        xml_text(xml_child(ms, "musicDuration")).and_then(|v| v.parse::<i64>().ok()),
    );
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn parse_finder_feed(content_obj: Node) -> Option<Value> {
    let ff = xml_child(content_obj, "finderFeed")?;
    let mut out = serde_json::Map::new();
    insert_media_string(&mut out, "nickname", xml_text(xml_child(ff, "nickname")));
    insert_media_string(&mut out, "desc", xml_text(xml_child(ff, "desc")));
    insert_media_string(&mut out, "object_id", xml_text(xml_child(ff, "objectId")));
    insert_media_i64(
        &mut out,
        "media_count",
        xml_text(xml_child(ff, "mediaCount")).and_then(|v| v.parse::<i64>().ok()),
    );
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn parse_post_xml_fallback(tid: i64, user_name_column: &str, content: &str) -> ParsedPost {
    let create_time = extract_xml_text(content, "createTime")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let text = extract_xml_text(content, "contentDesc")
        .map(|s| unescape_html(&s))
        .unwrap_or_default();
    let author_username = if user_name_column.is_empty() {
        extract_xml_text(content, "username")
            .map(|s| unescape_html(&s))
            .unwrap_or_default()
    } else {
        user_name_column.to_string()
    };
    let location = extract_xml_attr(content, "location", "poiName")
        .or_else(|| extract_xml_attr(content, "location", "city"))
        .map(|s| unescape_html(&s))
        .unwrap_or_default();

    ParsedPost {
        tid,
        create_time,
        author_username,
        content: text,
        content_type: String::new(),
        link_title: String::new(),
        link_url: String::new(),
        link_desc: String::new(),
        finder_feed: None,
        app_name: String::new(),
        music: None,
        media: Vec::new(),
        location,
        location_detail: None,
    }
}

/// 纯 XML 解析，无 Names 依赖，可以在 spawn_blocking 里跑。
/// user_name_column 为空时从 TimelineObject/<username> 兜底（转发帖）。
///
/// 单 roxmltree DOM 解析一次出全部字段（createTime / contentDesc / username / media / location），
/// 取代旧版 regex + DOM 双解析。XML entity 解码（`&lt;` / `&amp;` 等）由 roxmltree 自动处理，
/// 旧版 `extract_xml_text` 是字符串扫描不解码 —— 因此 `content` / `location` / `username` 字段
/// 现在会输出解码后的文本，对下游是更正确的语义。
/// 如果 XML 已损坏到无法 DOM parse，或缺少 `TimelineObject`，则退回轻量 string
/// fallback，尽量保住 createTime / contentDesc / username / location，避免一条帖子
/// 因为局部坏 XML 被整体打成零值，影响排序 / 搜索 / 作者过滤语义。
fn parse_post_xml(tid: i64, user_name_column: &str, content: &str) -> ParsedPost {
    let Ok(doc) = Document::parse(content) else {
        return parse_post_xml_fallback(tid, user_name_column, content);
    };
    let Some(timeline) = doc.descendants().find(|n| n.has_tag_name("TimelineObject")) else {
        return parse_post_xml_fallback(tid, user_name_column, content);
    };

    let create_time = xml_text(xml_child(timeline, "createTime"))
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let text = xml_text(xml_child(timeline, "contentDesc")).unwrap_or_default();
    let author_username = if user_name_column.is_empty() {
        xml_text(xml_child(timeline, "username")).unwrap_or_default()
    } else {
        user_name_column.to_string()
    };
    let media = parse_media_from_timeline(timeline);
    let (location, location_detail) = parse_location_detail(timeline);
    let app_name = xml_child(timeline, "appInfo")
        .and_then(|ai| xml_text(xml_child(ai, "appName")))
        .unwrap_or_default();

    let content_obj = xml_child(timeline, "ContentObject");
    let content_type = content_obj
        .and_then(|co| xml_text(xml_child(co, "contentStyle")).or_else(|| xml_text(xml_child(co, "type"))))
        .unwrap_or_default();
    let raw_link_url = content_obj
        .and_then(|co| xml_text(xml_child(co, "contentUrl")))
        .unwrap_or_default();
    let is_sight_boilerplate =
        content_type == "15" && raw_link_url.contains("mmsupport-bin/readtemplate");
    let (link_title, link_url, link_desc) = if is_sight_boilerplate {
        (String::new(), String::new(), String::new())
    } else {
        (
            content_obj
                .and_then(|co| xml_text(xml_child(co, "title")))
                .unwrap_or_default(),
            raw_link_url,
            content_obj
                .and_then(|co| xml_text(xml_child(co, "description")))
                .unwrap_or_default(),
        )
    };
    let finder_feed = content_obj.and_then(parse_finder_feed);
    let music = content_obj.and_then(parse_music_share);

    ParsedPost {
        tid,
        create_time,
        author_username,
        content: text,
        content_type,
        link_title,
        link_url,
        link_desc,
        finder_feed,
        app_name,
        music,
        media,
        location,
        location_detail,
    }
}

fn post_to_value(p: ParsedPost, names: &Names) -> Value {
    let author = if p.author_username.is_empty() {
        String::new()
    } else {
        names.display(&p.author_username)
    };
    let mut obj = serde_json::Map::new();
    obj.insert("tid".into(), json!(p.tid));
    obj.insert("timestamp".into(), json!(p.create_time));
    obj.insert("time".into(), json!(fmt_time(p.create_time, "%Y-%m-%d %H:%M")));
    obj.insert("author_username".into(), json!(p.author_username));
    obj.insert("author".into(), json!(author));
    obj.insert("content".into(), json!(p.content));
    if !p.content_type.is_empty() {
        obj.insert("content_type".into(), json!(p.content_type));
    }
    if !p.link_title.is_empty() {
        obj.insert("link_title".into(), json!(p.link_title));
    }
    if !p.link_url.is_empty() {
        obj.insert("link_url".into(), json!(p.link_url));
    }
    if !p.link_desc.is_empty() {
        obj.insert("link_desc".into(), json!(p.link_desc));
    }
    if let Some(ff) = p.finder_feed {
        obj.insert("finder_feed".into(), ff);
    }
    if !p.app_name.is_empty() {
        obj.insert("app_name".into(), json!(p.app_name));
    }
    if let Some(music) = p.music {
        obj.insert("music".into(), music);
    }
    obj.insert("media_count".into(), json!(p.media.len() as i64));
    obj.insert("media".into(), json!(p.media));
    obj.insert("location".into(), json!(p.location));
    if let Some(loc_detail) = p.location_detail {
        obj.insert("location_detail".into(), loc_detail);
    }
    Value::Object(obj)
}

/// 查询朋友圈时间线：按时间/作者筛选。用于浏览自己或好友的朋友圈。
pub async fn q_sns_feed(
    db: &DbCache,
    names: &Names,
    limit: usize,
    since: Option<i64>,
    until: Option<i64>,
    user: Option<&str>,
) -> Result<Value> {
    let path = db.get("sns/sns.db").await?.context("无法解密 sns.db")?;

    let limit = limit.min(SNS_MAX_LIMIT);
    let user_uname = match user {
        Some(q) => {
            Some(resolve_username(q, names)?.with_context(|| format!("找不到联系人: {}", q))?)
        }
        None => None,
    };

    // user 过滤不在 SQL 层做：SnsTimeLine.user_name 列对部分（转发）帖子是空，
    // 真正作者只在 XML <username> 里。SQL 层 `user_name = ?` 会把这部分提前漏掉，
    // 让 parse_post_xml 的 fallback 失效。所以扫全表 → parse → 用 ParsedPost.author_username 过滤。
    // (createTime 也不是列，本来就要扫全表 parse XML 才能正确按时间排序。)
    let path2 = path.clone();
    let parsed: Vec<ParsedPost> = tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&path2)?;
        let sql = "SELECT tid, user_name, content FROM SnsTimeLine ORDER BY tid DESC";
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, String>(2).unwrap_or_default(),
        )))?;

        let mut scanned = 0usize;
        let mut out: Vec<ParsedPost> = Vec::new();
        for row in rows {
            scanned += 1;
            if scanned > SNS_MAX_SCAN {
                eprintln!(
                    "[sns_feed] scan 超过硬上限 {}，结果可能不完整。建议加 --user / --since 缩小范围。",
                    SNS_MAX_SCAN
                );
                break;
            }
            let (tid, uname, content) = row?;
            let p = parse_post_xml(tid, &uname, &content);
            if let Some(u) = user_uname.as_ref() { if &p.author_username != u { continue; } }
            if let Some(s) = since { if p.create_time < s { continue; } }
            if let Some(u) = until { if p.create_time > u { continue; } }
            out.push(p);
        }
        // tid DESC 不严格等于 createTime DESC（不同账号 tid 生成算法不同），
        // 所以要先收齐全部匹配的、按 create_time 排序，再 truncate —— 否则会丢帖。
        out.sort_by_key(|p| std::cmp::Reverse(p.create_time));
        out.truncate(limit);
        Ok::<_, anyhow::Error>(out)
    }).await??;

    let posts: Vec<Value> = parsed
        .into_iter()
        .map(|p| post_to_value(p, names))
        .collect();
    let total = posts.len();
    Ok(json!({ "posts": posts, "total": total }))
}

/// 搜索朋友圈全文：在 contentDesc（正文）里匹配 keyword，可叠加时间 / 作者过滤。
pub async fn q_sns_search(
    db: &DbCache,
    names: &Names,
    keyword: &str,
    limit: usize,
    since: Option<i64>,
    until: Option<i64>,
    user: Option<&str>,
) -> Result<Value> {
    if keyword.trim().is_empty() {
        anyhow::bail!("搜索关键词不能为空");
    }
    let path = db.get("sns/sns.db").await?.context("无法解密 sns.db")?;

    let limit = limit.min(SNS_MAX_LIMIT);
    let user_uname = match user {
        Some(q) => {
            Some(resolve_username(q, names)?.with_context(|| format!("找不到联系人: {}", q))?)
        }
        None => None,
    };

    // SQL LIKE 在 content 上粗筛 keyword（这步省掉绝大多数行的 XML parse 开销）。
    // user 不在 SQL 层过滤，原因同 q_sns_feed：SnsTimeLine.user_name 列对部分（转发）
    // 帖子为空，真实作者只在 XML <username> 里。
    let like_pattern = format!("%{}%", escape_like_pattern(keyword));
    let keyword_owned = keyword.to_string();

    let path2 = path.clone();
    let parsed: Vec<ParsedPost> = tokio::task::spawn_blocking(move || {
        let conn = Connection::open(&path2)?;
        let sql = "SELECT tid, user_name, content FROM SnsTimeLine \
                   WHERE content LIKE ? ESCAPE '\\' ORDER BY tid DESC";
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([&like_pattern], |row| Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, String>(2).unwrap_or_default(),
        )))?;

        let needle = keyword_owned.to_lowercase();
        let mut scanned = 0usize;
        let mut out: Vec<ParsedPost> = Vec::new();
        for row in rows {
            scanned += 1;
            if scanned > SNS_MAX_SCAN {
                eprintln!(
                    "[sns_search] scan 超过硬上限 {}，结果可能不完整。建议缩小 keyword 或加 --user / --since。",
                    SNS_MAX_SCAN
                );
                break;
            }
            let (tid, uname, content) = row?;
            let desc = extract_xml_text(&content, "contentDesc").unwrap_or_default();
            if !desc.to_lowercase().contains(&needle) { continue; }

            let p = parse_post_xml(tid, &uname, &content);
            if let Some(u) = user_uname.as_ref() { if &p.author_username != u { continue; } }
            if let Some(s) = since { if p.create_time < s { continue; } }
            if let Some(u) = until { if p.create_time > u { continue; } }
            out.push(p);
        }
        out.sort_by_key(|p| std::cmp::Reverse(p.create_time));
        out.truncate(limit);
        Ok::<_, anyhow::Error>(out)
    }).await??;

    let posts: Vec<Value> = parsed
        .into_iter()
        .map(|p| post_to_value(p, names))
        .collect();
    let total = posts.len();
    Ok(json!({ "keyword": keyword, "posts": posts, "total": total }))
}

// ─── 公众号文章查询 ───────────────────────────────────────────────────────────

/// 一条公众号文章的解析产物
#[derive(Debug)]
struct BizArticle {
    /// 接收该推送的时间戳（即消息的 create_time）
    recv_time: i64,
    /// 公众号 username
    account_username: String,
    /// 文章标题
    title: String,
    /// 文章链接
    url: String,
    /// 摘要
    digest: String,
    /// 封面图
    cover: String,
    /// 文章发布时间（pub_time，单位秒）
    pub_time: i64,
}

/// 从 biz_message 表的单条 XML 解析出全部 article items
fn parse_biz_xml_items(recv_time: i64, account_username: &str, xml: &str) -> Vec<BizArticle> {
    let mut items = Vec::new();
    let mut search_from = 0;
    loop {
        let Some(item_start) = xml[search_from..].find("<item>") else {
            break;
        };
        let abs_start = search_from + item_start;
        let Some(item_end) = xml[abs_start..].find("</item>") else {
            break;
        };
        let abs_end = abs_start + item_end + 7;
        let item_xml = &xml[abs_start..abs_end];

        let title = extract_cdata(item_xml, "title").unwrap_or_default();
        let url = extract_cdata(item_xml, "url").unwrap_or_default();
        // Skip items with no URL or empty title (e.g. payment entries)
        if url.is_empty() || title.is_empty() {
            search_from = abs_end;
            continue;
        }
        let digest = extract_cdata(item_xml, "digest").unwrap_or_default();
        let cover = extract_cdata(item_xml, "cover").unwrap_or_default();
        let pub_time = extract_xml_text(item_xml, "pub_time")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(recv_time);

        items.push(BizArticle {
            recv_time,
            account_username: account_username.to_string(),
            title,
            url,
            digest,
            cover,
            pub_time,
        });
        search_from = abs_end;
    }
    items
}

/// 提取 CDATA 或普通文本内容： `<tag><![CDATA[...]]></tag>` 或 `<tag>...</tag>`
///
/// 注意: 内容匹配到 `</tag>` 之前的内容。CDATA 块中的 "]]"已在 "]]\x3e" 之前，
/// 所以 inner 为 `<![CDATA[content]]>` 或 `<![CDATA[content]]` （如果 ">" 被 close tag 吸掉）
fn extract_cdata(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    let inner = xml[start..start + end].trim();
    if inner.starts_with("<![CDATA[") {
        // inner = `<![CDATA[content]]>` → strip 9-char `<![CDATA[` prefix + 3-char `]]>` suffix
        let body = &inner[9..];
        // Strip `]]>` (normal) or `]]` (edge case)
        let cdata_end = b"]]>";
        let cdata_end2 = b"]]";
        let content: &str = if body.as_bytes().ends_with(cdata_end) {
            &body[..body.len() - 3]
        } else if body.as_bytes().ends_with(cdata_end2) {
            &body[..body.len() - 2]
        } else {
            body
        };
        let content = content.trim();
        if content.is_empty() {
            None
        } else {
            Some(content.to_string())
        }
    } else if inner.is_empty() {
        None
    } else {
        Some(unescape_html(inner))
    }
}

/// 查询公众号文章推送（biz_message_*.db 分片）
///
/// 每条消息可能包含多篇文章（多图文推送）。返回所有文章展开就的平底列表。
pub async fn q_biz_articles(
    db: &DbCache,
    names: &Names,
    limit: usize,
    account: Option<String>,
    since: Option<i64>,
    until: Option<i64>,
    unread: bool,
) -> Result<Value> {
    let mut biz_paths = Vec::new();
    for rel_key in &names.biz_msg_db_keys {
        if let Some(path) = db.get(rel_key).await? {
            biz_paths.push(path);
        }
    }
    if biz_paths.is_empty() {
        return Err(anyhow::anyhow!(
            "无法解密任何 biz_message_*.db，请确认 all_keys.json 包含对应密钥"
        ));
    }

    // 开启 --unread：从 session.db 拿“公众号 + unread_count>0”的 username 子集，
    // 作为合集过滤（与 --account 取交集），后续结果按 account_username 去重取顶 1 篇。
    let unread_usernames: Option<std::collections::HashSet<String>> = if unread {
        let session_path = db
            .get("session/session.db")
            .await?
            .context("无法解密 session.db")?;
        let session_path2 = session_path.clone();
        let unread_rows: Vec<String> = tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&session_path2)?;
            let mut stmt =
                conn.prepare("SELECT username FROM SessionTable WHERE unread_count > 0")?;
            let rows: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .filter_map(|r| r.ok())
                .collect();
            Ok::<_, anyhow::Error>(rows)
        })
        .await??;
        // 仅保留公众号类型的未读会话
        let set: std::collections::HashSet<String> = unread_rows
            .into_iter()
            .filter(|u| chat_type_of(u, names) == "official_account")
            .collect();
        if set.is_empty() {
            // 没有未读公众号 → 直接空返回，避免打 biz 表扫描
            return Ok(json!({ "count": 0, "articles": [] }));
        }
        Some(set)
    } else {
        None
    };

    // 1. 从全部 biz shard 的 Name2Id 表收集 username，再推导 md5 -> username
    let biz_paths2 = biz_paths.clone();
    let biz_usernames: HashSet<String> = tokio::task::spawn_blocking(move || {
        let mut usernames = HashSet::new();
        for biz_path in biz_paths2 {
            let conn = Connection::open(&biz_path)?;
            let mut stmt = conn.prepare(
                "SELECT DISTINCT user_name FROM Name2Id \
                 WHERE user_name IS NOT NULL AND user_name != ''",
            )?;
            let rows: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .filter_map(|r| r.ok())
                .collect();
            usernames.extend(rows);
        }
        Ok::<_, anyhow::Error>(usernames)
    })
    .await??;

    // 构建 md5(username) -> username 映射
    let md5_to_uname: HashMap<String, String> = biz_usernames
        .iter()
        .map(|u| (format!("{:x}", md5::compute(u.as_bytes())), u.clone()))
        .collect();

    // 2. 如果 指定了 --account，找到匹配的 username 列表
    let account_low = account.as_deref().map(|s| s.to_lowercase());
    let mut target_usernames: Option<Vec<String>> = account_low.as_ref().map(|low| {
        biz_usernames
            .iter()
            .filter(|u| {
                let display = names.display(u);
                display.to_lowercase().contains(low.as_str())
                    || u.to_lowercase().contains(low.as_str())
            })
            .cloned()
            .collect()
    });

    // --unread 与 --account 取交集（进一步缩小范围）
    if let Some(ref unread_set) = unread_usernames {
        target_usernames = Some(match target_usernames.take() {
            Some(acc_list) => acc_list
                .into_iter()
                .filter(|u| unread_set.contains(u))
                .collect(),
            None => unread_set.iter().cloned().collect(),
        });
        // 交集为空 → 提前返回
        if target_usernames
            .as_ref()
            .map(|v| v.is_empty())
            .unwrap_or(false)
        {
            return Ok(json!({ "count": 0, "articles": [] }));
        }
    }

    // 3. 进行数据库查询
    let biz_paths3 = biz_paths;
    let since2 = since;
    let until2 = until;
    let target_hashes: Option<Vec<String>> = target_usernames.as_ref().map(|unames| {
        unames
            .iter()
            .map(|u| format!("{:x}", md5::compute(u.as_bytes())))
            .collect()
    });

    let rows: Vec<(String, i64, i64, Vec<u8>, i64)> = tokio::task::spawn_blocking(move || {
        let re = regex::Regex::new(r"^Msg_[0-9a-f]{32}$").unwrap();
        let mut all_rows: Vec<(String, i64, i64, Vec<u8>, i64)> = Vec::new();

        for biz_path in biz_paths3 {
            let conn = Connection::open(&biz_path)?;
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'",
            )?;
            let table_names: Vec<String> = stmt
                .query_map([], |row| row.get(0))?
                .filter_map(|r| r.ok())
                .collect();

            for tname in &table_names {
                if !re.is_match(tname) {
                    continue;
                }
                let hash = &tname[4..];

                // account 过滤
                if let Some(ref hashes) = target_hashes {
                    if !hashes.iter().any(|h| h == hash) {
                        continue;
                    }
                }

                let username = md5_to_uname.get(hash).cloned().unwrap_or_default();

                // 构建过滤条件
                let mut clauses: Vec<String> = Vec::new();
                let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                // local_type & 0xFFFFFFFF = 49 是 appmsg（公众号文章）
                clauses.push("(local_type & 4294967295) = 49".to_string());
                if let Some(s) = since2 {
                    clauses.push("create_time >= ?".to_string());
                    params.push(Box::new(s));
                }
                if let Some(u) = until2 {
                    clauses.push("create_time <= ?".to_string());
                    params.push(Box::new(u));
                }
                let where_clause = format!("WHERE {}", clauses.join(" AND "));

                let sql = format!(
                    "SELECT create_time, WCDB_CT_message_content, message_content \
                     FROM [{}] {} ORDER BY create_time DESC",
                    tname, where_clause
                );

                let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                    params.iter().map(|p| p.as_ref()).collect();
                if let Ok(mut inner_stmt) = conn.prepare(&sql) {
                    let msg_rows: Vec<_> = inner_stmt
                        .query_map(params_ref.as_slice(), |row| {
                            Ok((
                                username.clone(),
                                row.get::<_, i64>(0)?,
                                row.get::<_, i64>(1).unwrap_or(0),
                                get_content_bytes(row, 2),
                                0i64,
                            ))
                        })
                        .map(|it| it.filter_map(|r| r.ok()).collect())
                        .unwrap_or_default();
                    all_rows.extend(msg_rows);
                }
            }
        }
        Ok::<_, anyhow::Error>(all_rows)
    })
    .await??;

    // 4. 解压并解析 XML
    let mut articles: Vec<BizArticle> = Vec::new();
    for (username, recv_time, ct, content_bytes, _) in rows {
        let content = decompress_message(&content_bytes, ct);
        if content.is_empty() {
            continue;
        }
        let items = parse_biz_xml_items(recv_time, &username, &content);
        articles.extend(items);
    }

    // 5. 按 pub_time DESC 排序
    articles.sort_by_key(|a| std::cmp::Reverse(a.pub_time));

    // --unread 语义 A：每个公众号只保留最新 1 篇（已按 pub_time 排序，取首条即可）
    if unread {
        let mut seen = std::collections::HashSet::<String>::new();
        articles.retain(|a| seen.insert(a.account_username.clone()));
    }

    articles.truncate(limit);

    let results: Vec<Value> = articles
        .into_iter()
        .map(|a| {
            let account_display = names.display(&a.account_username);
            json!({
                "time": fmt_time(a.pub_time, "%Y-%m-%d %H:%M"),
                "timestamp": a.pub_time,
                "recv_time": a.recv_time,
                "recv_time_str": fmt_time(a.recv_time, "%Y-%m-%d %H:%M"),
                "account": account_display,
                "account_username": a.account_username,
                "title": a.title,
                "url": a.url,
                "digest": a.digest,
                "cover_url": a.cover,
            })
        })
        .collect();

    Ok(json!({ "count": results.len(), "articles": results }))
}

// ─── 附件（当前先支持图片）查询与提取 ─────────────────────────────────
//
// 设计要点：
// - `q_attachments` 只走 `Msg_<chat_md5>` 表，按 `local_type & 0xFFFFFFFF IN (...)` 过滤
//   出附件消息行，再编出 `attachment_id`。**不**去翻 `message_resource.db`，因为列出动作
//   要可枚举几千条；resource lookup 留到 `q_extract` 才做。
// - `q_extract` 走完整链：`AttachmentId` → `message_resource.db` 查 md5 →
//   `<wxchat_base>/msg/attach/...` 找 .dat → 按 magic 分发到 v1/v2 decoder → 写盘。
// - V2 image AES key 通过 `image_key::default_provider()` 拿（codex 后续填实现）。
//   缺 key 时 V2 解码会返回明确错误，CLI 直接抛给用户。

/// 列出某会话内的附件消息（当前仅 image）。返回每条的 `attachment_id`，
/// 后续传给 `Extract` 才真正读 message_resource.db + 解密 .dat。
pub async fn q_attachments(
    db: &DbCache,
    names: &Names,
    chat: &str,
    kinds: Option<Vec<String>>,
    limit: usize,
    offset: usize,
    since: Option<i64>,
    until: Option<i64>,
    with_meta: bool,
    debug_source: bool,
) -> Result<Value> {
    use crate::attachment::{AttachmentId, AttachmentKind};

    let username =
        resolve_username(chat, names)?.with_context(|| format!("找不到联系人: {}", chat))?;
    let display = names.display(&username);
    let chat_type = chat_type_of(&username, names);
    let is_group = chat_type == "group";

    // 解析 kinds → 低 32 bit local_type 集合
    let kind_filters: Vec<(AttachmentKind, i64)> = parse_attachment_kinds(kinds.as_deref())?;
    if kind_filters.is_empty() {
        anyhow::bail!("kinds 为空 — 当前至少传一种 image");
    }
    let lo32_types: Vec<i64> = kind_filters.iter().map(|(_, t)| *t).collect();
    // local_type → AttachmentKind 反查（mask 完后定 kind）
    let type_to_kind: HashMap<i64, AttachmentKind> =
        kind_filters.iter().map(|(k, t)| (*t, *k)).collect();

    let (shards, scanned) = find_msg_shards(db, names, &username, None, None).await?;
    if shards.is_empty() {
        anyhow::bail!("找不到 {} 的消息记录", display);
    }

    // 群聊需要 sender 显示名
    let group_nicknames = if is_group {
        load_group_nicknames(db, &username)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    struct AttachmentRow {
        local_id: i64,
        lo32: i64,
        ts: i64,
        sender: String,
        sender_uname: String,
        md5: Option<String>,
        file_name: Option<String>,
        file_size: Option<i64>,
    }

    let mut all_rows: Vec<AttachmentRow> = Vec::new();
    let mut shard_hits = 0usize;
    for shard in &shards {
        let rel = shard.rel_key.clone();
        let tname = shard.table.clone();
        let uname = username.clone();
        let is_group2 = is_group;
        let names_map = names.map.clone();
        let group_nicknames2 = group_nicknames.clone();
        let lo32_types2 = lo32_types.clone();
        let since2 = since;
        let until2 = until;
        // 包含 type=49(file) 时过滤掉非文件 appmsg，多读一些再过滤避免漏项
        let has_file_filter = lo32_types2.contains(&49);
        let per_db_cap = (offset + limit).max(limit) * if has_file_filter { 6 } else { 2 };

        let Some((conn, _)) = db.open_query_conn(&rel).await? else {
            continue;
        };

        let rows: Vec<AttachmentRow> = tokio::task::spawn_blocking(move || {
            let id2u = load_id2u(&conn);

            let placeholders = lo32_types2
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            let mut clauses: Vec<String> =
                vec![format!("(local_type & 4294967295) IN ({})", placeholders)];
            let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = lo32_types2
                .iter()
                .map(|t| Box::new(*t) as Box<dyn rusqlite::types::ToSql>)
                .collect();
            if let Some(s) = since2 {
                clauses.push("create_time >= ?".into());
                params.push(Box::new(s));
            }
            if let Some(u) = until2 {
                clauses.push("create_time <= ?".into());
                params.push(Box::new(u));
            }
            let where_clause = format!("WHERE {}", clauses.join(" AND "));

            let sql = format!(
                "SELECT local_id, local_type, create_time, real_sender_id,
                        message_content, WCDB_CT_message_content
                 FROM [{}] {} ORDER BY create_time DESC LIMIT ?",
                tname, where_clause
            );
            params.push(Box::new(per_db_cap as i64));

            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                params.iter().map(|p| p.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows: Vec<AttachmentRow> = stmt
                .query_map(params_ref.as_slice(), |row| {
                    let local_id: i64 = row.get(0)?;
                    let raw_type: i64 = row.get(1)?;
                    let lo32 = (raw_type as u64 & 0xFFFFFFFF) as i64;
                    let ts: i64 = row.get(2)?;
                    let real_sender_id: i64 = row.get(3)?;
                    let content_bytes = get_content_bytes(row, 4);
                    let ct: i64 = row.get::<_, i64>(5).unwrap_or(0);
                    let content = decompress_message(&content_bytes, ct);
                    Ok((local_id, lo32, ts, real_sender_id, content))
                })?
                .filter_map(|r| r.ok())
                .filter_map(|(local_id, lo32, ts, real_sender_id, content)| {
                    // type=49 为 appmsg 混合类型，附件列表仅保留文件（subtype=6）
                    if lo32 == 49 && appmsg_type_code(&content) != Some(6) {
                        return None;
                    }
                    let (md5, file_name, file_size) = match lo32 {
                        43 => {
                            let md5 = extract_xml_attr(&content, "videomsg", "md5")
                                .or_else(|| extract_xml_attr(&content, "videomsg", "rawmd5"))
                                .filter(|s| !s.is_empty());
                            let sz = extract_xml_attr(&content, "videomsg", "length")
                                .and_then(|s| s.parse::<i64>().ok());
                            (md5, None, sz)
                        }
                        49 => {
                            let fname = extract_xml_text(&content, "title")
                                .map(|s| unescape_html(&s))
                                .filter(|s| !s.is_empty());
                            let md5 = extract_xml_text(&content, "md5")
                                .filter(|s| !s.is_empty());
                            let sz = extract_xml_text(&content, "totallen")
                                .and_then(|s| s.parse::<i64>().ok());
                            (md5, fname, sz)
                        }
                        _ => (None, None, None),
                    };
                    let (sender, sender_uname) = if is_group2 {
                        (
                            sender_label(
                                real_sender_id,
                                &content,
                                true,
                                &uname,
                                &id2u,
                                &names_map,
                                &group_nicknames2,
                            ),
                            sender_username(real_sender_id, &content, true, &uname, &id2u),
                        )
                    } else {
                        (String::new(), String::new())
                    };
                    Some(AttachmentRow {
                        local_id,
                        lo32,
                        ts,
                        sender,
                        sender_uname,
                        md5,
                        file_name,
                        file_size,
                    })
                })
                .collect();
            Ok::<_, anyhow::Error>(rows)
        })
        .await??;
        if !rows.is_empty() {
            shard_hits += 1;
        }
        all_rows.extend(rows);
    }

    // 全局按 ts DESC 排序后分页
    all_rows.sort_by_key(|r| std::cmp::Reverse(r.ts));
    let paged: Vec<_> = all_rows.into_iter().skip(offset).take(limit).collect();

    // 翻成 JSON
    let mut results: Vec<Value> = Vec::with_capacity(paged.len());
    for item in paged {
        let kind = type_to_kind
            .get(&item.lo32)
            .copied()
            .unwrap_or(AttachmentKind::Image);
        let id = AttachmentId {
            v: 1,
            chat: username.clone(),
            local_id: item.local_id,
            create_time: item.ts,
            kind,
            db: None,
            md5: item.md5.clone(),
            file_name: item.file_name.clone(),
        };
        let id_str = id.encode()?;

        let mut row = json!({
            "attachment_id": id_str,
            "kind": kind.as_str(),
            "type": if kind == AttachmentKind::File { "文件".to_string() } else { fmt_type(item.lo32) },
            "local_id": item.local_id,
            "timestamp": item.ts,
            "time": fmt_time(item.ts, "%Y-%m-%d %H:%M"),
        });
        if let Some(ref fname) = item.file_name {
            row["file_name"] = Value::String(fname.clone());
        }
        if let Some(sz) = item.file_size {
            row["file_size"] = json!(sz);
        }
        if let Some(ref md5) = item.md5 {
            row["md5"] = Value::String(md5.clone());
        }
        if is_group && !item.sender.is_empty() {
            row["sender"] = Value::String(item.sender);
        }
        add_sender_identity(
            &mut row,
            is_group,
            &item.sender_uname,
            &names.map,
            &group_nicknames,
        );
        results.push(row);
    }
    let unknown_shards = current_unknown_shards(db, names);
    let session_ts = session_last_timestamp(db, &username).await;
    let meta = meta_for_shards(
        scanned,
        &shards,
        shard_hits,
        unknown_shards,
        session_ts,
        true,
        with_meta,
        debug_source,
    );

    Ok(json!({
        "chat": display,
        "username": username,
        "is_group": is_group,
        "chat_type": chat_type,
        "count": results.len(),
        "attachments": results,
        "meta": meta,
    }))
}

/// 解码 attachment_id → 查 message_resource.db → 找本地 .dat → 解密 → 写盘。
pub async fn q_extract(
    db: &DbCache,
    _names: &Names,
    attachment_id: &str,
    output: Option<&str>,
    output_dir: Option<&str>,
    overwrite: bool,
    raw: bool,
) -> Result<Value> {
    use crate::attachment::{
        attachment_id::AttachmentId,
        decoder::{self, V2KeyMaterial},
        image_key, resolver,
    };

    let id = AttachmentId::decode(attachment_id)
        .context("解析 attachment_id 失败（不是合法 base64url(json)？）")?;

    let explicit_output = output.map(std::path::PathBuf::from);
    if let Some(ref output_path) = explicit_output {
        if output_path.exists() && !overwrite {
            anyhow::bail!(
                "目标已存在：{}（加 --overwrite 覆盖）",
                output_path.display()
            );
        }
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("创建输出目录失败：{}", parent.display()))?;
            }
        }
    }

    // 推 wxchat_base = db_dir.parent()
    let wxchat_base = db
        .db_dir()
        .parent()
        .ok_or_else(|| anyhow::anyhow!("db_dir 没有 parent，无法推断 xwechat_files 根目录"))?
        .to_path_buf();

    // Video / File 走 hardlink.db（明文原文件在 msg/video 或 msg/file 下）
    if matches!(
        id.kind,
        crate::attachment::AttachmentKind::Video | crate::attachment::AttachmentKind::File
    ) {
        let hardlink_path = db
            .get("hardlink/hardlink.db")
            .await?
            .context("无法解密 hardlink/hardlink.db（请确认 all_keys.json 包含该 DB 的密钥）")?;
        let explicit_output2 = explicit_output.clone();
        let output_dir2 = output_dir.map(std::path::PathBuf::from);
        let report = tokio::task::spawn_blocking(move || {
            extract_via_hardlink(
                &id,
                &hardlink_path,
                &wxchat_base,
                explicit_output2,
                output_dir2,
                overwrite,
            )
        })
        .await??;
        return Ok(report);
    }

    // 1) 拿 message_resource.db（图片路径）
    let resource_path = db
        .get("message/message_resource.db")
        .await?
        .context("无法解密 message_resource.db（请确认 all_keys.json 包含该 DB 的密钥）")?;

    // 2) 拼 attach_root
    let attach_root = resolver::attach_root_for(&wxchat_base);

    // 3) blocking pool 跑 resolver + 读盘 + 解码
    let id_for_task = id.clone();
    let resource_path2 = resource_path.clone();
    let attach_root2 = attach_root.clone();
    let wxchat_base2 = wxchat_base.clone();
    let explicit_output2 = explicit_output.clone();
    let output_dir2 = output_dir.map(std::path::PathBuf::from);

    let report: Value = tokio::task::spawn_blocking(move || -> Result<Value> {
        let resolved = resolver::resolve_blocking(&id_for_task, &resource_path2, &attach_root2)?;

        let dat_bytes = std::fs::read(&resolved.dat_path)
            .with_context(|| format!("读取 .dat 失败：{}", resolved.dat_path.display()))?;

        // V2 image key — 平台相关。`ImageKeyMaterial` 同时给 aes_key + xor_key。
        // xor_key 不能硬编码 0x88：实测 macOS 真实账号上是 `uin & 0xff` 派生的（0xa2 等），
        // 所以这里桥接时必须把 provider 的 xor_key 透传给 V2KeyMaterial。
        // 缺 key 时让 decoder 自己抛带诊断的错。
        let provider = image_key::default_provider();
        let mut key_error: Option<String> = None;
        let key_material = if let Some(p) = provider.as_ref() {
            // 从 wxchat_base 末段拿 wxid
            let wxid = wxchat_base2
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            if wxid.is_empty() {
                None
            } else {
                match p.get_key(&wxid) {
                    Ok(km) => Some(km),
                    Err(e) => {
                        eprintln!(
                            "[extract] image key 提取失败 (wxid={}): {} — V2 文件将无法解码",
                            wxid, e
                        );
                        key_error = Some(e.to_string());
                        None
                    }
                }
            }
        } else {
            None
        };
        let v2_key = match key_material.as_ref() {
            Some(km) => V2KeyMaterial {
                aes_key: Some(&km.aes_key),
                xor_key: km.xor_key,
            },
            None => V2KeyMaterial::default(),
        };

        let decoded = decoder::dispatch(&dat_bytes, v2_key).map_err(|err| {
            if key_material.is_none() && dat_bytes.starts_with(&decoder::V2_MAGIC) {
                if let Some(reason) = key_error.as_deref() {
                    return anyhow::anyhow!("{}: {}", err, reason);
                }
            }
            err
        })?;

        let (out_bytes, out_format, transcoded, source_format) =
            if !raw && decoded.format == "hevc" {
                let target = explicit_output2
                    .as_deref()
                    .map(decoder::wxgf::target_format_for_output)
                    .unwrap_or("jpg");
                let jpg_or_png = decoder::wxgf::transcode_to_image(&decoded.data, target)?;
                let detected = decoder::detect_image_format(&jpg_or_png);
                (jpg_or_png, detected, true, Some(decoded.format))
            } else {
                (decoded.data, decoded.format, false, None)
            };

        let output_path2 = match explicit_output2 {
            Some(path) => path,
            None => {
                let ext = if out_format == "hevc" && out_bytes.starts_with(b"wxgf") {
                    "wxgf"
                } else {
                    out_format
                };
                let base_dir = output_dir2.unwrap_or_else(|| std::path::PathBuf::from("."));
                std::fs::create_dir_all(&base_dir)
                    .with_context(|| format!("创建输出目录失败：{}", base_dir.display()))?;
                let path = base_dir.join(format!("{}.{}", resolved.md5, ext));
                if path.exists() && !overwrite {
                    anyhow::bail!(
                        "目标已存在：{}（加 --overwrite 覆盖）",
                        path.display()
                    );
                }
                path
            }
        };

        // 写盘
        std::fs::write(&output_path2, &out_bytes)
            .with_context(|| format!("写出文件失败：{}", output_path2.display()))?;

        // 注意：不要在这里塞 `ok: true`。dispatch 会用 Response::ok(v) 包一层，
        // Response 的 `data: Value` 字段是 #[serde(flatten)] 写出的，本 payload
        // 的 `ok` 会和 Response 自带的 `ok` 在线上拼成两个同名 key，CLI 反序列化时
        // serde_json 直接报 "duplicate field"，业务请求看上去像 daemon 解析失败。
        let mut payload = json!({
            "kind": id_for_task.kind.as_str(),
            "md5": resolved.md5,
            "dat_path": resolved.dat_path.display().to_string(),
            "dat_size": resolved.size,
            "output": output_path2.display().to_string(),
            "output_size": out_bytes.len(),
            "format": out_format,
            "decoder": decoded.decoder,
            "transcoded": transcoded,
        });
        if let Some(src_fmt) = source_format {
            payload["source_format"] = json!(src_fmt);
        }
        Ok(payload)
    })
    .await??;

    Ok(report)
}

/// 通过 `hardlink/hardlink.db` 定位聊天中的明文视频或文件，并复制到输出路径。
fn extract_via_hardlink(
    id: &crate::attachment::AttachmentId,
    hardlink_path: &std::path::Path,
    wxchat_base: &std::path::Path,
    explicit_output: Option<std::path::PathBuf>,
    output_dir: Option<std::path::PathBuf>,
    overwrite: bool,
) -> Result<Value> {
    use crate::attachment::AttachmentKind;

    let (table, sub_dir) = match id.kind {
        AttachmentKind::Video => ("video_hardlink_info_v4", "video"),
        AttachmentKind::File => ("file_hardlink_info_v4", "file"),
        other => anyhow::bail!("hardlink 不支持附件类型 {:?}", other),
    };

    let conn = Connection::open(hardlink_path)
        .with_context(|| format!("打开 hardlink.db 失败: {}", hardlink_path.display()))?;
    let mut dir2id: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT rowid, username FROM dir2id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows.flatten() {
            dir2id.insert(row.0, row.1);
        }
    }

    let sql = format!(
        "SELECT md5, file_name, file_size, modify_time, dir1, dir2 FROM [{table}]"
    );
    let mut stmt = conn.prepare(&sql)?;
    let candidates: Vec<(String, String, i64, i64, i64, i64)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, i64>(2).unwrap_or(0),
                r.get::<_, i64>(3).unwrap_or(0),
                r.get::<_, i64>(4).unwrap_or(0),
                r.get::<_, i64>(5).unwrap_or(0),
            ))
        })?
        .filter_map(|r| r.ok())
        .collect();

    let resolve_disk_path = |file_name: &str, d1: i64, d2: i64| -> Option<std::path::PathBuf> {
        let base = wxchat_base.join("msg").join(sub_dir);
        let s1 = dir2id.get(&d1).map(String::as_str).unwrap_or("");
        let s2 = dir2id.get(&d2).map(String::as_str).unwrap_or("");
        let mut tries = Vec::new();
        if !s1.is_empty() && !s2.is_empty() {
            tries.push(base.join(s1).join(s2).join(file_name));
        }
        if !s1.is_empty() {
            tries.push(base.join(s1).join(file_name));
        }
        tries.push(base.join(file_name));
        tries.into_iter().find(|p| p.is_file())
    };

    let want_md5 = id.md5.as_deref().map(str::to_ascii_lowercase);
    let want_name = id.file_name.as_deref();

    // 匹配优先级：1) md5 精确命中（视频优先 .mp4 而非 .jpg 封面）；2) 文件名命中 + modify_time 最接近 create_time
    let mut matched: Vec<(u8, i64, String, String, std::path::PathBuf)> = Vec::new();
    for (md5, fname, _fsize, mtime, d1, d2) in &candidates {
        let md5_low = md5.to_ascii_lowercase();
        let md5_hit = want_md5
            .as_deref()
            .map(|w| !w.is_empty() && (md5_low == w || fname.to_ascii_lowercase().starts_with(w)))
            .unwrap_or(false);
        let name_hit = want_name
            .map(|w| !w.is_empty() && fname == w)
            .unwrap_or(false);
        if !md5_hit && !name_hit {
            continue;
        }
        let Some(disk_path) = resolve_disk_path(fname, *d1, *d2) else {
            continue;
        };
        let is_video_mp4 = id.kind == AttachmentKind::Video
            && fname.to_ascii_lowercase().ends_with(".mp4");
        let rank: u8 = match (md5_hit, is_video_mp4) {
            (true, true) => 0,
            (true, false) if id.kind == AttachmentKind::File => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        };
        let delta = (mtime - id.create_time).abs();
        matched.push((rank, delta, md5_low, fname.clone(), disk_path));
    }

    // 兜底：若视频在 hardlink.db 没命中但按 YYYY-MM/<md5>.mp4 在磁盘上存在
    if matched.is_empty() && id.kind == AttachmentKind::Video {
        if let Some(ref wmd5) = want_md5 {
            let month = fmt_time(id.create_time, "%Y-%m");
            for suffix in [".mp4", "_raw.mp4"] {
                let fname = format!("{wmd5}{suffix}");
                let p = wxchat_base.join("msg").join("video").join(&month).join(&fname);
                if p.is_file() {
                    matched.push((0, 0, wmd5.clone(), fname, p));
                    break;
                }
            }
        }
    }

    matched.sort_by_key(|(rank, delta, _, _, _)| (*rank, *delta));
    let Some((_, _, resolved_md5, resolved_fname, src_path)) = matched.into_iter().next() else {
        anyhow::bail!(
            "本地未找到该{}文件（可能尚未在微信客户端点击下载，md5={:?}, file_name={:?}）",
            id.kind.as_str(),
            id.md5,
            id.file_name
        );
    };

    let output_path = match explicit_output {
        Some(p) => p,
        None => {
            let base_dir = output_dir.unwrap_or_else(|| std::path::PathBuf::from("."));
            std::fs::create_dir_all(&base_dir)
                .with_context(|| format!("创建输出目录失败：{}", base_dir.display()))?;
            let safe_name = std::path::Path::new(&resolved_fname)
                .file_name()
                .map(|s| s.to_os_string())
                .unwrap_or_else(|| std::ffi::OsString::from(&resolved_fname));
            let path = base_dir.join(safe_name);
            if path.exists() && !overwrite {
                anyhow::bail!("目标已存在：{}（加 --overwrite 覆盖）", path.display());
            }
            path
        }
    };

    let copied_bytes = std::fs::copy(&src_path, &output_path).with_context(|| {
        format!(
            "复制文件失败：{} -> {}",
            src_path.display(),
            output_path.display()
        )
    })?;
    let format = output_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "bin".into());

    Ok(json!({
        "kind": id.kind.as_str(),
        "md5": resolved_md5,
        "file_name": resolved_fname,
        "source_path": src_path.display().to_string(),
        "output": output_path.display().to_string(),
        "output_size": copied_bytes,
        "format": format,
        "decoder": "hardlink_copy",
    }))
}

/// 解析 `kinds` 参数到 `(AttachmentKind, lo32_local_type)` 列表。
/// 支持 image / video / file / all；省略时默认 image 保持向后兼容。
fn parse_attachment_kinds(
    kinds: Option<&[String]>,
) -> Result<Vec<(crate::attachment::AttachmentKind, i64)>> {
    use crate::attachment::AttachmentKind;
    let raw = kinds.unwrap_or(&[]);
    if raw.is_empty() {
        return Ok(vec![(AttachmentKind::Image, 3)]);
    }
    let mut out: Vec<(AttachmentKind, i64)> = Vec::with_capacity(raw.len());
    let mut seen = HashSet::<&'static str>::new();
    for k in raw {
        match k.to_ascii_lowercase().as_str() {
            "image" | "img" => {
                if seen.insert("image") {
                    out.push((AttachmentKind::Image, 3));
                }
            }
            "video" | "vid" => {
                if seen.insert("video") {
                    out.push((AttachmentKind::Video, 43));
                }
            }
            "file" => {
                if seen.insert("file") {
                    out.push((AttachmentKind::File, 49));
                }
            }
            "all" => {
                for (kind, t) in [
                    (AttachmentKind::Image, 3),
                    (AttachmentKind::Video, 43),
                    (AttachmentKind::File, 49),
                ] {
                    if seen.insert(kind.as_str()) {
                        out.push((kind, t));
                    }
                }
            }
            "voice" | "audio" => {
                anyhow::bail!("语音消息请使用 `wx media` 相关命令提取")
            }
            other => anyhow::bail!("未知附件类型：{}（支持 image / video / file / all）", other),
        }
    }
    Ok(out)
}

fn detect_avatar_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if bytes.starts_with(b"GIF8") {
        "gif"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "jpg"
    }
}

/// 查询或批量导出联系人头像（来自 `head_image/head_image.db`）。
pub async fn q_avatars(
    db: &DbCache,
    names: &Names,
    users: Option<Vec<String>>,
    output_dir: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let path = db
        .get("head_image/head_image.db")
        .await?
        .context("无法解密 head_image/head_image.db（请确认 all_keys.json 包含该 DB 的密钥）")?;

    // 将用户参数解析成目标 username 集合；允许传入原始 username（如 sns-collect 批量导出）
    let target_filter: Option<HashSet<String>> = if let Some(list) = users {
        let mut set = HashSet::with_capacity(list.len());
        for raw in list {
            if names.map.contains_key(&raw)
                || raw.starts_with("wxid_")
                || raw.contains("@chatroom")
                || raw.contains("@stranger")
                || raw.contains("@openim")
            {
                set.insert(raw);
            } else if let Some(u) = resolve_username(&raw, names)? {
                set.insert(u);
            } else {
                set.insert(raw);
            }
        }
        Some(set)
    } else {
        None
    };

    let out_dir_opt = output_dir.map(std::path::PathBuf::from);
    let names_map = names.map.clone();
    let names_for_display = names.clone();

    tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = Connection::open(&path).context("打开 head_image.db 失败")?;
        let mut stmt = conn.prepare(
            "SELECT username, md5, image_buffer, update_time FROM head_image ORDER BY update_time DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, Vec<u8>>(2).unwrap_or_default(),
                r.get::<_, i64>(3).unwrap_or(0),
            ))
        })?;

        if let Some(out_dir) = out_dir_opt {
            std::fs::create_dir_all(&out_dir)
                .with_context(|| format!("创建头像输出目录失败: {}", out_dir.display()))?;
            let mut exported = 0usize;
            let mut skipped = 0usize;
            let mut mapping = serde_json::Map::new();

            for row in rows.flatten() {
                let (uname, _md5, buf, _ts) = row;
                if buf.is_empty() {
                    continue;
                }
                if let Some(ref filter) = target_filter {
                    if !filter.contains(&uname) {
                        continue;
                    }
                } else if mapping.len() >= limit {
                    break;
                }
                let ext = detect_avatar_ext(&buf);
                let hash = format!("{:x}", md5::compute(uname.as_bytes()));
                let fname = format!("{hash}.{ext}");
                let dest = out_dir.join(&fname);
                let already_same = std::fs::metadata(&dest)
                    .map(|m| m.is_file() && m.len() == buf.len() as u64)
                    .unwrap_or(false);
                if already_same {
                    skipped += 1;
                } else {
                    std::fs::write(&dest, &buf)?;
                    exported += 1;
                }
                mapping.insert(uname, Value::String(fname));
            }
            let total_matched = mapping.len();
            return Ok(json!({
                "output_dir": out_dir.to_string_lossy(),
                "exported": exported,
                "skipped": skipped,
                "total_matched": total_matched,
                "avatars": Value::Object(mapping),
            }));
        }

        let mut items = Vec::new();
        for row in rows.flatten() {
            let (uname, md5, buf, ts) = row;
            if buf.is_empty() {
                continue;
            }
            if let Some(ref filter) = target_filter {
                if !filter.contains(&uname) {
                    continue;
                }
            }
            let display = names_map
                .get(&uname)
                .cloned()
                .unwrap_or_else(|| names_for_display.display(&uname));
            items.push(json!({
                "username": uname,
                "display": display,
                "md5": md5,
                "size": buf.len(),
                "format": detect_avatar_ext(&buf),
                "update_time": ts,
                "time": fmt_time(ts, "%Y-%m-%d %H:%M"),
            }));
            if items.len() >= limit {
                break;
            }
        }
        let total = items.len();
        Ok(json!({ "avatars": items, "total": total }))
    })
    .await?
}

/// 查询已安装表情包与自定义收藏表情（来自 `emoticon/emoticon.db`）。
pub async fn q_emoticons(
    db: &DbCache,
    query: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let path = db
        .get("emoticon/emoticon.db")
        .await?
        .context("无法解密 emoticon/emoticon.db（请确认 all_keys.json 包含该 DB 的密钥）")?;
    let needle = query.map(|q| q.trim().to_lowercase()).filter(|s| !s.is_empty());

    tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = Connection::open(&path).context("打开 emoticon.db 失败")?;

        // 1) 商店表情包及文案
        let mut captions_by_pkg: HashMap<String, Vec<Value>> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT package_id_, md5_, caption_ FROM kStoreEmoticonCaptionsTable",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, String>(2).unwrap_or_default(),
                ))
            }) {
                for (pkg_id, md5, cap) in rows.flatten() {
                    captions_by_pkg.entry(pkg_id).or_default().push(json!({
                        "md5": md5,
                        "caption": cap,
                    }));
                }
            }
        }

        let mut packages: Vec<Value> = Vec::new();
        let mut total_stickers = 0usize;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT package_id_, package_name_, author_, store_icon_url_, panel_url_
             FROM kStoreEmoticonPackageTable ORDER BY sort_order_ ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, String>(2).unwrap_or_default(),
                    r.get::<_, String>(3).unwrap_or_default(),
                    r.get::<_, String>(4).unwrap_or_default(),
                ))
            }) {
                for (pkg_id, pkg_name, author, icon_url, panel_url) in rows.flatten() {
                    let stickers = captions_by_pkg.remove(&pkg_id).unwrap_or_default();
                    if let Some(ref q) = needle {
                        let pkg_hit = pkg_name.to_lowercase().contains(q)
                            || author.to_lowercase().contains(q)
                            || pkg_id.to_lowercase().contains(q);
                        let matched_stickers: Vec<Value> = if pkg_hit {
                            stickers
                        } else {
                            stickers
                                .into_iter()
                                .filter(|s| {
                                    s["caption"]
                                        .as_str()
                                        .unwrap_or("")
                                        .to_lowercase()
                                        .contains(q)
                                        || s["md5"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_lowercase()
                                            .contains(q)
                                })
                                .collect()
                        };
                        if !pkg_hit && matched_stickers.is_empty() {
                            continue;
                        }
                        total_stickers += matched_stickers.len();
                        let mut obj = serde_json::Map::new();
                        obj.insert("package_id".into(), json!(pkg_id));
                        obj.insert("name".into(), json!(pkg_name));
                        if !author.is_empty() {
                            obj.insert("author".into(), json!(author));
                        }
                        if !icon_url.is_empty() {
                            obj.insert("icon_url".into(), json!(icon_url));
                        }
                        if !panel_url.is_empty() {
                            obj.insert("panel_url".into(), json!(panel_url));
                        }
                        obj.insert("sticker_count".into(), json!(matched_stickers.len()));
                        obj.insert("stickers".into(), Value::Array(matched_stickers));
                        packages.push(Value::Object(obj));
                    } else {
                        total_stickers += stickers.len();
                        let mut obj = serde_json::Map::new();
                        obj.insert("package_id".into(), json!(pkg_id));
                        obj.insert("name".into(), json!(pkg_name));
                        if !author.is_empty() {
                            obj.insert("author".into(), json!(author));
                        }
                        if !icon_url.is_empty() {
                            obj.insert("icon_url".into(), json!(icon_url));
                        }
                        if !panel_url.is_empty() {
                            obj.insert("panel_url".into(), json!(panel_url));
                        }
                        obj.insert("sticker_count".into(), json!(stickers.len()));
                        obj.insert("stickers".into(), Value::Array(stickers));
                        packages.push(Value::Object(obj));
                    }
                    if packages.len() >= limit {
                        break;
                    }
                }
            }
        }

        // 2) 自定义/收藏非商店表情
        let mut non_store: Vec<Value> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5, caption, cdn_url, thumb_url, extern_url, product_id
             FROM kNonStoreEmoticonTable",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, String>(2).unwrap_or_default(),
                    r.get::<_, String>(3).unwrap_or_default(),
                    r.get::<_, String>(4).unwrap_or_default(),
                    r.get::<_, String>(5).unwrap_or_default(),
                ))
            }) {
                for (md5, caption, cdn_url, thumb_url, extern_url, product_id) in rows.flatten() {
                    if let Some(ref q) = needle {
                        if !caption.to_lowercase().contains(q) && !md5.to_lowercase().contains(q) {
                            continue;
                        }
                    }
                    let mut obj = serde_json::Map::new();
                    obj.insert("md5".into(), json!(md5));
                    if !caption.is_empty() {
                        obj.insert("caption".into(), json!(caption));
                    }
                    if !cdn_url.is_empty() {
                        obj.insert("cdn_url".into(), json!(cdn_url));
                    }
                    if !thumb_url.is_empty() {
                        obj.insert("thumb_url".into(), json!(thumb_url));
                    }
                    if !extern_url.is_empty() {
                        obj.insert("extern_url".into(), json!(extern_url));
                    }
                    if !product_id.is_empty() {
                        obj.insert("product_id".into(), json!(product_id));
                    }
                    non_store.push(Value::Object(obj));
                    if non_store.len() >= limit {
                        break;
                    }
                }
            }
        }

        Ok(json!({
            "total_packages": packages.len(),
            "total_stickers": total_stickers,
            "total_non_store": non_store.len(),
            "packages": packages,
            "non_store": non_store,
        }))
    })
    .await?
}

/// 列出群聊与群公告（来自 `contact/contact.db` 的 `chat_room` + `chat_room_info_detail` + `chatroom_member`）。
pub async fn q_groups(
    db: &DbCache,
    names: &Names,
    query: Option<&str>,
    with_announcement: bool,
    limit: usize,
) -> Result<Value> {
    let path = db
        .get("contact/contact.db")
        .await?
        .context("无法解密 contact/contact.db")?;
    let needle = query.map(|q| q.trim().to_lowercase()).filter(|s| !s.is_empty());
    let names_clone = names.clone();

    tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = Connection::open(&path).context("打开 contact.db 失败")?;

        let mut member_counts: HashMap<i64, i64> = HashMap::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT room_id, COUNT(*) FROM chatroom_member GROUP BY room_id")
        {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            {
                for (rid, cnt) in rows.flatten() {
                    member_counts.insert(rid, cnt);
                }
            }
        }

        let mut details: HashMap<String, (String, String, i64)> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT username_, announcement_, announcement_editor_, announcement_publish_time_
             FROM chat_room_info_detail",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, String>(2).unwrap_or_default(),
                    r.get::<_, i64>(3).unwrap_or(0),
                ))
            }) {
                for (uname, ann, editor, ts) in rows.flatten() {
                    details.insert(uname, (ann, editor, ts));
                }
            }
        }

        let mut groups: Vec<(bool, i64, Value)> = Vec::new();
        let mut stmt = conn.prepare("SELECT id, username, owner FROM chat_room")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0).unwrap_or(0),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
            ))
        })?;

        for (rid, uname, owner) in rows.flatten() {
            let display = names_clone.display(&uname);
            let owner_display = if owner.is_empty() {
                String::new()
            } else {
                names_clone.display(&owner)
            };
            let (ann, editor, ann_ts) = details.remove(&uname).unwrap_or_default();
            let ann_trimmed = ann.trim().to_string();
            if with_announcement && ann_trimmed.is_empty() {
                continue;
            }
            if let Some(ref q) = needle {
                let hay = format!("{display}\n{uname}\n{owner_display}\n{ann_trimmed}").to_lowercase();
                if !hay.contains(q) {
                    continue;
                }
            }
            let member_count = member_counts.get(&rid).copied().unwrap_or(0);
            let mut obj = serde_json::Map::new();
            obj.insert("username".into(), json!(uname));
            obj.insert("display".into(), json!(display));
            obj.insert("member_count".into(), json!(member_count));
            if !owner.is_empty() {
                obj.insert("owner".into(), json!(owner));
                obj.insert("owner_display".into(), json!(owner_display));
            }
            if !ann_trimmed.is_empty() {
                obj.insert("announcement".into(), json!(ann_trimmed));
                if !editor.is_empty() {
                    obj.insert("announcement_editor".into(), json!(editor));
                    obj.insert(
                        "announcement_editor_display".into(),
                        json!(names_clone.display(&editor)),
                    );
                }
                if ann_ts > 0 {
                    obj.insert("announcement_timestamp".into(), json!(ann_ts));
                    obj.insert(
                        "announcement_time".into(),
                        json!(fmt_time(ann_ts, "%Y-%m-%d %H:%M")),
                    );
                }
            }
            groups.push((!ann_trimmed.is_empty(), ann_ts, Value::Object(obj)));
        }

        // 有公告且最近发布的排前面，其次按成员数/名称稳定排序
        groups.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| {
                    b.2["member_count"]
                        .as_i64()
                        .unwrap_or(0)
                        .cmp(&a.2["member_count"].as_i64().unwrap_or(0))
                })
        });
        let total = groups.len();
        let list: Vec<Value> = groups.into_iter().take(limit).map(|(_, _, v)| v).collect();
        Ok(json!({ "groups": list, "total": total }))
    })
    .await?
}

/// 列出已关注的公众号（来自 `contact/contact.db` 的 `biz_info`）。
pub async fn q_biz_accounts(
    db: &DbCache,
    names: &Names,
    query: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let path = db
        .get("contact/contact.db")
        .await?
        .context("无法解密 contact/contact.db")?;
    let needle = query.map(|q| q.trim().to_lowercase()).filter(|s| !s.is_empty());
    let names_clone = names.clone();

    tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = Connection::open(&path).context("打开 contact.db 失败")?;
        let mut stmt = conn.prepare(
            "SELECT username, type, brand_icon_url, home_url FROM biz_info ORDER BY username ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, i64>(1).unwrap_or(0),
                r.get::<_, String>(2).unwrap_or_default(),
                r.get::<_, String>(3).unwrap_or_default(),
            ))
        })?;

        let mut accounts: Vec<Value> = Vec::new();
        for (uname, btype, icon_url, home_url) in rows.flatten() {
            let display = names_clone.display(&uname);
            let alias = names_clone
                .contact_search
                .get(&uname)
                .map(|f| f.alias.as_str())
                .unwrap_or("");
            if let Some(ref q) = needle {
                let hay = format!("{display}\n{uname}\n{alias}").to_lowercase();
                if !hay.contains(q) {
                    continue;
                }
            }
            let mut obj = serde_json::Map::new();
            obj.insert("username".into(), json!(uname));
            obj.insert("display".into(), json!(display));
            if !alias.is_empty() {
                obj.insert("alias".into(), json!(alias));
            }
            obj.insert("type".into(), json!(btype));
            if !icon_url.is_empty() {
                obj.insert("brand_icon_url".into(), json!(icon_url));
            }
            if !home_url.is_empty() {
                obj.insert("home_url".into(), json!(home_url));
            }
            accounts.push(Value::Object(obj));
        }

        accounts.sort_by(|a, b| {
            a["display"]
                .as_str()
                .unwrap_or("")
                .cmp(b["display"].as_str().unwrap_or(""))
        });
        let total = accounts.len();
        accounts.truncate(limit);
        Ok(json!({ "accounts": accounts, "total": total }))
    })
    .await?
}

fn parse_solitaire_entries(content: &str) -> Vec<String> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| {
            let mut chars = line.chars().peekable();
            let mut digits = 0usize;
            while chars.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                chars.next();
                digits += 1;
            }
            digits > 0 && matches!(chars.next(), Some('.') | Some('、') | Some(')'))
        })
        .map(str::to_string)
        .collect()
}

/// 列出群接龙记录（来自 `solitaire/solitaire.db` 的 `Solitaire_<md5>` 表）。
pub async fn q_solitaires(
    db: &DbCache,
    names: &Names,
    chat: Option<&str>,
    query: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let path = db
        .get("solitaire/solitaire.db")
        .await?
        .context("无法解密 solitaire/solitaire.db（请确认 all_keys.json 包含该 DB 的密钥）")?;

    let target_uname = match chat {
        Some(c) => Some(
            resolve_username(c, names)?
                .with_context(|| format!("找不到联系人/群聊: {}", c))?,
        ),
        None => None,
    };
    let needle = query.map(|q| q.trim().to_lowercase()).filter(|s| !s.is_empty());
    let md5_map = names.md5_to_uname.clone();
    let names_clone = names.clone();

    tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = Connection::open(&path).context("打开 solitaire.db 失败")?;
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Solitaire_%'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .filter(|name| {
                !name.starts_with("SolitaireFold_") && !name.starts_with("SolitaireValid_")
            })
            .collect();

        let mut items: Vec<(i64, Value)> = Vec::new();
        for tname in tables {
            let md5_hex = tname.strip_prefix("Solitaire_").unwrap_or("");
            let uname = md5_map
                .get(md5_hex)
                .cloned()
                .unwrap_or_else(|| md5_hex.to_string());
            if let Some(ref want) = target_uname {
                if &uname != want {
                    continue;
                }
            }
            let display = names_clone.display(&uname);
            let sql = format!(
                "SELECT header, footer, content, active_time FROM [{tname}] ORDER BY active_time DESC"
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, String>(2).unwrap_or_default(),
                    r.get::<_, i64>(3).unwrap_or(0),
                ))
            }) else {
                continue;
            };
            for (header, footer, content, active_time) in rows.flatten() {
                if let Some(ref q) = needle {
                    let hay = format!("{display}\n{header}\n{content}").to_lowercase();
                    if !hay.contains(q) {
                        continue;
                    }
                }
                let entries = parse_solitaire_entries(&content);
                let mut obj = serde_json::Map::new();
                obj.insert("chat".into(), json!(display));
                obj.insert("username".into(), json!(uname));
                obj.insert("header".into(), json!(header));
                if !footer.is_empty() {
                    obj.insert("footer".into(), json!(footer));
                }
                obj.insert("content".into(), json!(content));
                obj.insert("entry_count".into(), json!(entries.len()));
                obj.insert("entries".into(), json!(entries));
                obj.insert("timestamp".into(), json!(active_time));
                obj.insert("time".into(), json!(fmt_time(active_time, "%Y-%m-%d %H:%M")));
                items.push((active_time, Value::Object(obj)));
            }
        }

        items.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
        let total = items.len();
        let list: Vec<Value> = items.into_iter().take(limit).map(|(_, v)| v).collect();
        Ok(json!({ "solitaires": list, "total": total }))
    })
    .await?
}

fn parse_payment_record(xml: &str) -> Option<Value> {
    let doc = Document::parse(xml).ok()?;
    let appmsg = doc.descendants().find(|n| n.has_tag_name("appmsg"))?;
    let atype = xml_text(xml_child(appmsg, "type"))?;
    let pay = xml_child(appmsg, "wcpayinfo")?;

    match atype.as_str() {
        "2000" => {
            let fee_desc = xml_text(xml_child(pay, "feedesc")).unwrap_or_default();
            let amount_yuan = parse_amount_yuan(&fee_desc);
            let subtype = xml_text(xml_child(pay, "paysubtype"))
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let memo = xml_text(xml_child(pay, "pay_memo")).unwrap_or_default();
            let mut obj = serde_json::Map::new();
            obj.insert("kind".into(), json!("transfer"));
            obj.insert("pay_subtype".into(), json!(subtype));
            obj.insert("status".into(), json!(transfer_status_label(subtype)));
            if !fee_desc.is_empty() {
                obj.insert("fee_desc".into(), json!(fee_desc));
            }
            if let Some(amt) = amount_yuan {
                obj.insert("amount_yuan".into(), json!(amt));
            }
            if !memo.is_empty() {
                obj.insert("memo".into(), json!(memo));
            }
            Some(Value::Object(obj))
        }
        "2001" => {
            let title = xml_text(xml_child(pay, "sendertitle"))
                .or_else(|| xml_text(xml_child(pay, "receivertitle")))
                .or_else(|| xml_text(xml_child(appmsg, "title")))
                .unwrap_or_default();
            let mut obj = serde_json::Map::new();
            obj.insert("kind".into(), json!("red_packet"));
            if !title.is_empty() {
                obj.insert("title".into(), json!(title));
            }
            Some(Value::Object(obj))
        }
        _ => None,
    }
}

/// 查询聊天中的转账与红包明细（来自 `message_*.db` 中 `local_type=49` 且含 `wcpayinfo` 的记录）。
pub async fn q_payments(
    db: &DbCache,
    names: &Names,
    chat: Option<&str>,
    since: Option<i64>,
    until: Option<i64>,
    limit: usize,
) -> Result<Value> {
    let target_uname = match chat {
        Some(c) => Some(
            resolve_username(c, names)?
                .with_context(|| format!("找不到联系人/群聊: {}", c))?,
        ),
        None => None,
    };

    let mut items: Vec<(i64, Value)> = Vec::new();
    let shards_to_scan: Vec<(String, Option<String>)> = if let Some(ref uname) = target_uname {
        let (shards, _) = find_msg_shards(db, names, uname, since, until).await?;
        shards
            .into_iter()
            .map(|s| (s.rel_key, Some(s.table)))
            .collect()
    } else {
        names
            .msg_db_keys
            .iter()
            .cloned()
            .map(|k| (k, None))
            .collect()
    };

    for (rel_key, only_table) in shards_to_scan {
        let Some((conn, _)) = db.open_query_conn(&rel_key).await? else {
            continue;
        };
        let md5_map = names.md5_to_uname.clone();
        let names_map = names.map.clone();
        let names_clone = names.clone();
        let target_u = target_uname.clone();

        let shard_rows: Vec<(i64, Value)> = tokio::task::spawn_blocking(move || -> Result<Vec<(i64, Value)>> {
            let id2u = load_id2u(&conn);
            let tables: Vec<String> = match only_table {
                Some(t) => vec![t],
                None => conn
                    .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'")?
                    .query_map([], |r| r.get::<_, String>(0))?
                    .filter_map(|r| r.ok())
                    .collect(),
            };

            let mut found = Vec::new();
            let empty_gn = HashMap::new();
            for tname in tables {
                let md5_hex = tname.strip_prefix("Msg_").unwrap_or("");
                let uname = target_u
                    .clone()
                    .or_else(|| md5_map.get(md5_hex).cloned())
                    .unwrap_or_else(|| md5_hex.to_string());
                let is_group = uname.contains("@chatroom");
                let chat_display = names_clone.display(&uname);

                let mut clauses = vec!["(local_type & 4294967295) = 49".to_string()];
                let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                if let Some(s) = since {
                    clauses.push("create_time >= ?".into());
                    params.push(Box::new(s));
                }
                if let Some(u) = until {
                    clauses.push("create_time <= ?".into());
                    params.push(Box::new(u));
                }
                let sql = format!(
                    "SELECT local_id, create_time, real_sender_id, message_content, WCDB_CT_message_content
                     FROM [{tname}] WHERE {} ORDER BY create_time DESC",
                    clauses.join(" AND ")
                );
                let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                    params.iter().map(|p| p.as_ref()).collect();
                let Ok(mut stmt) = conn.prepare(&sql) else {
                    continue;
                };
                let Ok(rows) = stmt.query_map(params_ref.as_slice(), |r| {
                    Ok((
                        r.get::<_, i64>(0).unwrap_or(0),
                        r.get::<_, i64>(1).unwrap_or(0),
                        r.get::<_, i64>(2).unwrap_or(0),
                        get_content_bytes(r, 3),
                        r.get::<_, i64>(4).unwrap_or(0),
                    ))
                }) else {
                    continue;
                };
                for (local_id, ts, real_sender_id, content_bytes, ct) in rows.flatten() {
                    let raw = decompress_message(&content_bytes, ct);
                    let xml = if is_group && raw.contains(":\n") {
                        raw.splitn(2, ":\n").nth(1).unwrap_or(&raw)
                    } else {
                        &raw
                    };
                    if !xml.contains("<wcpayinfo") {
                        continue;
                    }
                    let Some(mut rec) = parse_payment_record(xml) else {
                        continue;
                    };
                    let sender = sender_label(
                        real_sender_id,
                        &raw,
                        is_group,
                        &uname,
                        &id2u,
                        &names_map,
                        &empty_gn,
                    );
                    if let Some(obj) = rec.as_object_mut() {
                        obj.insert("chat".into(), json!(chat_display));
                        obj.insert("username".into(), json!(uname));
                        obj.insert("sender".into(), json!(sender));
                        obj.insert("local_id".into(), json!(local_id));
                        obj.insert("timestamp".into(), json!(ts));
                        obj.insert("time".into(), json!(fmt_time(ts, "%Y-%m-%d %H:%M")));
                    }
                    found.push((ts, rec));
                }
            }
            Ok(found)
        })
        .await??;
        items.extend(shard_rows);
    }

    items.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
    let mut total_transfers = 0usize;
    let mut total_red_packets = 0usize;
    let mut sum_transfer_yuan = 0.0f64;
    for (_, rec) in &items {
        match rec.get("kind").and_then(|v| v.as_str()) {
            Some("transfer") => {
                total_transfers += 1;
                if let Some(amt) = rec.get("amount_yuan").and_then(|v| v.as_f64()) {
                    sum_transfer_yuan += amt;
                }
            }
            Some("red_packet") => total_red_packets += 1,
            _ => {}
        }
    }
    let total = items.len();
    let list: Vec<Value> = items.into_iter().take(limit).map(|(_, v)| v).collect();
    Ok(json!({
        "total": total,
        "total_transfers": total_transfers,
        "total_red_packets": total_red_packets,
        "sum_transfer_yuan": (sum_transfer_yuan * 100.0).round() / 100.0,
        "payments": list,
    }))
}

#[cfg(test)]
mod biz_tests {
    use super::*;

    #[test]
    fn extract_cdata_normal() {
        let xml = "<title><![CDATA[TencentResearch]]></title>";
        assert_eq!(extract_cdata(xml, "title"), Some("TencentResearch".into()));
    }

    #[test]
    fn extract_cdata_empty() {
        let xml = "<cover><![CDATA[]]></cover>";
        assert_eq!(extract_cdata(xml, "cover"), None);
    }

    #[test]
    fn extract_cdata_url() {
        let xml = "<url><![CDATA[http://mp.weixin.qq.com/s?__biz=abc&mid=123]]></url>";
        let result = extract_cdata(xml, "url");
        assert!(result.is_some());
        let url = result.unwrap();
        assert!(url.starts_with("http://mp.weixin.qq.com"));
        assert!(!url.contains("CDATA"));
    }

    #[test]
    fn extract_cdata_no_cdata_wrapper() {
        let xml = "<pub_time>1700000000</pub_time>";
        assert_eq!(extract_cdata(xml, "pub_time"), Some("1700000000".into()));
    }

    #[test]
    fn parse_biz_xml_items_single_article() {
        let xml = r#"<msg><appmsg><mmreader><category><item>
            <title><![CDATA[Test Article Title]]></title>
            <url><![CDATA[http://mp.weixin.qq.com/s?test=1]]></url>
            <digest><![CDATA[Test Digest]]></digest>
            <cover><![CDATA[https://example.com/cover.jpg]]></cover>
            <pub_time>1700000000</pub_time>
        </item></category></mmreader></appmsg></msg>"#;

        let items = parse_biz_xml_items(1699999999, "gh_test123", xml);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Test Article Title");
        assert_eq!(items[0].url, "http://mp.weixin.qq.com/s?test=1");
        assert_eq!(items[0].digest, "Test Digest");
        assert_eq!(items[0].pub_time, 1700000000);
        assert_eq!(items[0].account_username, "gh_test123");
    }

    #[test]
    fn parse_biz_xml_items_skips_no_url() {
        let xml = r#"<msg><mmreader><category><item>
            <title><![CDATA[Has Title No URL]]></title>
            <url><![CDATA[]]></url>
            <pub_time>1700000001</pub_time>
        </item></category></mmreader></msg>"#;
        let items = parse_biz_xml_items(1700000001, "gh_test", xml);
        assert_eq!(items.len(), 0);
    }

    #[test]
    fn parse_biz_xml_items_multi_article() {
        let xml = r#"<msg><mmreader><category>
        <item>
            <title><![CDATA[Article 1]]></title>
            <url><![CDATA[http://mp.weixin.qq.com/s?a=1]]></url>
            <pub_time>1700000010</pub_time>
        </item>
        <item>
            <title><![CDATA[Article 2]]></title>
            <url><![CDATA[http://mp.weixin.qq.com/s?a=2]]></url>
            <pub_time>1700000020</pub_time>
        </item>
        </category></mmreader></msg>"#;
        let items = parse_biz_xml_items(1700000000, "gh_multi", xml);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Article 1");
        assert_eq!(items[1].title, "Article 2");
    }

    #[test]
    fn parse_biz_xml_items_pub_time_fallback() {
        // When pub_time is missing, should fall back to recv_time
        let xml = r#"<item>
            <title><![CDATA[No PubTime]]></title>
            <url><![CDATA[http://mp.weixin.qq.com/s?x=1]]></url>
        </item>"#;
        let items = parse_biz_xml_items(1700000099, "gh_fallback", xml);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].pub_time, 1700000099); // falls back to recv_time
    }
}

#[cfg(test)]
mod group_nickname_tests {
    use super::*;

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                return out;
            }
        }
    }

    fn len_field(field_no: u64, bytes: &[u8]) -> Vec<u8> {
        let mut out = varint((field_no << 3) | 2);
        out.extend(varint(bytes.len() as u64));
        out.extend(bytes);
        out
    }

    fn string_field(field_no: u64, value: &str) -> Vec<u8> {
        len_field(field_no, value.as_bytes())
    }

    fn member_chunk(username: &str, group_nickname: &str) -> Vec<u8> {
        let mut member = Vec::new();
        member.extend(string_field(1, username));
        member.extend(string_field(2, group_nickname));
        len_field(1, &member)
    }

    #[test]
    fn parses_group_nickname_member_chunks() {
        let mut ext_buffer = Vec::new();
        ext_buffer.extend(member_chunk("wxid_alice", "Alice In Group"));
        ext_buffer.extend(member_chunk("bob_123456", "Bob Card"));

        let nicknames = parse_group_nickname_map(&ext_buffer, None);

        assert_eq!(
            nicknames.get("wxid_alice").map(String::as_str),
            Some("Alice In Group")
        );
        assert_eq!(
            nicknames.get("bob_123456").map(String::as_str),
            Some("Bob Card")
        );
    }

    #[test]
    fn target_filter_anchors_member_username_choice() {
        let mut member = Vec::new();
        member.extend(string_field(3, "candidate_name"));
        member.extend(string_field(4, "wxid_target"));
        member.extend(string_field(2, "Target Card"));
        let ext_buffer = len_field(1, &member);
        let targets = HashSet::from(["wxid_target".to_string()]);

        let nicknames = parse_group_nickname_map(&ext_buffer, Some(&targets));

        assert_eq!(
            nicknames.get("wxid_target").map(String::as_str),
            Some("Target Card")
        );
        assert!(!nicknames.contains_key("candidate_name"));
    }

    #[test]
    fn ignores_non_card_string_fields_as_group_nicknames() {
        let mut ext_buffer = Vec::new();

        let mut member_without_card = Vec::new();
        member_without_card.extend(string_field(1, "wxid_alice"));
        member_without_card.extend(string_field(4, "owner_or_inviter"));
        ext_buffer.extend(len_field(1, &member_without_card));

        let mut member_with_card = Vec::new();
        member_with_card.extend(string_field(1, "wxid_bob"));
        member_with_card.extend(string_field(2, "Bob In Group"));
        member_with_card.extend(string_field(4, "owner_or_inviter"));
        ext_buffer.extend(len_field(1, &member_with_card));

        let nicknames = parse_group_nickname_map(&ext_buffer, None);

        assert!(!nicknames.contains_key("wxid_alice"));
        assert_eq!(
            nicknames.get("wxid_bob").map(String::as_str),
            Some("Bob In Group")
        );
    }

    #[test]
    fn group_top_senders_keeps_duplicate_display_names_separate() {
        let sender_counts =
            HashMap::from([("wxid_alice".to_string(), 7), ("wxid_bob".to_string(), 3)]);
        let names = HashMap::from([
            ("wxid_alice".to_string(), "Alice Contact".to_string()),
            ("wxid_bob".to_string(), "Bob Contact".to_string()),
        ]);
        let group_nicknames = HashMap::from([
            ("wxid_alice".to_string(), "同名".to_string()),
            ("wxid_bob".to_string(), "同名".to_string()),
        ]);

        let top = group_top_senders(&sender_counts, &names, &group_nicknames, 10);

        assert_eq!(top.len(), 2);
        assert_eq!(top[0]["sender"].as_str(), Some("同名"));
        assert_eq!(top[0]["sender_username"].as_str(), Some("wxid_alice"));
        assert_eq!(top[0]["sender_contact_display"].as_str(), Some("Alice Contact"));
        assert_eq!(top[0]["sender_group_nickname"].as_str(), Some("同名"));
        assert_eq!(top[0]["count"].as_i64(), Some(7));
        assert_eq!(top[1]["sender"].as_str(), Some("同名"));
        assert_eq!(top[1]["sender_username"].as_str(), Some("wxid_bob"));
        assert_eq!(top[1]["sender_contact_display"].as_str(), Some("Bob Contact"));
        assert_eq!(top[1]["sender_group_nickname"].as_str(), Some("同名"));
        assert_eq!(top[1]["count"].as_i64(), Some(3));
    }
}

#[cfg(test)]
mod sns_tests {
    use super::*;

    fn make_post_xml(
        create_time: &str,
        desc: &str,
        username_tag: Option<&str>,
        media: usize,
        location: Option<&str>,
    ) -> String {
        let username = username_tag
            .map(|u| format!("<username>{}</username>", u))
            .unwrap_or_default();
        let media_tags = "<media><type>2</type></media>".repeat(media);
        let content_object = if media > 0 {
            format!(
                "<ContentObject><mediaList>{}</mediaList></ContentObject>",
                media_tags
            )
        } else {
            String::new()
        };
        let loc = location
            .map(|p| format!(r#"<location poiName="{}" longitude="0" latitude="0" />"#, p))
            .unwrap_or_default();
        format!(
            "<TimelineObject>{}<createTime>{}</createTime><contentDesc>{}</contentDesc>{}{}</TimelineObject>",
            username, create_time, desc, content_object, loc
        )
    }

    #[test]
    fn parse_uses_user_name_column_when_present() {
        let xml = make_post_xml("1700000000", "hello", Some("wxid_xml"), 0, None);
        let p = parse_post_xml(1, "wxid_column", &xml);
        assert_eq!(p.author_username, "wxid_column");
        assert_eq!(p.create_time, 1700000000);
        assert_eq!(p.content, "hello");
        assert_eq!(p.media.len(), 0);
        assert_eq!(p.location, "");
    }

    #[test]
    fn parse_falls_back_to_xml_username_when_column_empty() {
        let xml = make_post_xml("1700000001", "world", Some("wxid_xml_only"), 0, None);
        let p = parse_post_xml(2, "", &xml);
        assert_eq!(p.author_username, "wxid_xml_only");
    }

    #[test]
    fn parse_handles_missing_create_time() {
        let xml = "<TimelineObject><contentDesc>x</contentDesc></TimelineObject>";
        let p = parse_post_xml(3, "wxid", xml);
        assert_eq!(p.create_time, 0);
        assert_eq!(p.content, "x");
    }

    #[test]
    fn parse_counts_media_and_extracts_location() {
        let xml = make_post_xml("1700000002", "post", None, 3, Some("Wuxi"));
        let p = parse_post_xml(4, "wxid", &xml);
        assert_eq!(p.media.len(), 3);
        assert_eq!(p.location, "Wuxi");
    }

    #[test]
    fn parse_when_both_column_and_xml_username_empty_returns_empty_author() {
        let xml = "<TimelineObject><createTime>1700000003</createTime><contentDesc>orphan</contentDesc></TimelineObject>";
        let p = parse_post_xml(5, "", xml);
        assert_eq!(p.author_username, "");
    }

    #[test]
    fn parse_decodes_xml_entities_in_content() {
        // 单 DOM 解析的副作用：roxmltree 自动把 &lt; / &amp; / &quot; 等还原成原字符；
        // 旧版 extract_xml_text 字符串扫描不解码，会把 "&lt;world&gt;" 原样输出。
        // 新版语义对下游更正确（拿到的就是用户真实内容），把这个行为锁进测试。
        let xml = "<TimelineObject><contentDesc>Hello &lt;world&gt; &amp; friends</contentDesc></TimelineObject>";
        let p = parse_post_xml(6, "wxid", xml);
        assert_eq!(p.content, "Hello <world> & friends");
    }

    #[test]
    fn parse_malformed_xml_falls_back_to_string_fields_when_column_present() {
        let xml = "<TimelineObject><createTime>1700000007</createTime><contentDesc>A &amp; B</contentDesc><location poiName=\"Wuxi &amp; Lake\" /><not valid xml";
        let p = parse_post_xml(7, "wxid_fallback", xml);
        assert_eq!(p.create_time, 1700000007);
        assert_eq!(p.content, "A & B");
        assert_eq!(p.author_username, "wxid_fallback");
        assert!(p.media.is_empty());
        assert_eq!(p.location, "Wuxi & Lake");
    }

    #[test]
    fn parse_malformed_xml_can_still_use_xml_username_when_column_empty() {
        let xml = "<TimelineObject><createTime>1700000008</createTime><contentDesc>broken</contentDesc><username>wxid_xml_only</username><not valid xml";
        let p = parse_post_xml(8, "", xml);
        assert_eq!(p.create_time, 1700000008);
        assert_eq!(p.content, "broken");
        assert_eq!(p.author_username, "wxid_xml_only");
        assert!(p.media.is_empty());
    }

    #[test]
    fn parse_without_timeline_object_falls_back_to_string_fields() {
        let xml = "<SnsDataItem><createTime>1700000009</createTime><contentDesc>still here</contentDesc><username>wxid_outer</username></SnsDataItem>";
        let p = parse_post_xml(9, "", xml);
        assert_eq!(p.create_time, 1700000009);
        assert_eq!(p.content, "still here");
        assert_eq!(p.author_username, "wxid_outer");
        assert!(p.media.is_empty());
    }

    #[test]
    fn escape_like_pattern_escapes_backslash_first() {
        // 反斜杠必须在 % / _ 之前转义；否则后面塞进去的 \% / \_ 会被再次双转义吃掉
        assert_eq!(escape_like_pattern("a\\b"), "a\\\\b");
        assert_eq!(escape_like_pattern("100%"), "100\\%");
        assert_eq!(escape_like_pattern("foo_bar"), "foo\\_bar");
    }

    #[test]
    fn escape_like_pattern_combined() {
        // \%_ 三个元字符同时出现
        let escaped = escape_like_pattern("a\\b%c_d");
        assert_eq!(escaped, "a\\\\b\\%c\\_d");
    }

    #[test]
    fn escape_like_pattern_no_special_chars_unchanged() {
        assert_eq!(escape_like_pattern("hello world"), "hello world");
        assert_eq!(escape_like_pattern("中文关键词"), "中文关键词");
        assert_eq!(escape_like_pattern(""), "");
    }

    #[test]
    fn extract_appmsg_url_unescapes_html_entities() {
        let xml = concat!(
            "<appmsg>",
            "<type>5</type>",
            "<url>https://mp.weixin.qq.com/s?__biz=MzI4&amp;mid=2247&amp;idx=1</url>",
            "</appmsg>"
        );
        assert_eq!(
            extract_appmsg_url(xml).as_deref(),
            Some("https://mp.weixin.qq.com/s?__biz=MzI4&mid=2247&idx=1")
        );
    }

    #[test]
    fn extract_appmsg_url_strips_group_prefix_and_cdata() {
        let xml = concat!(
            "wxid_sender:\n",
            "<appmsg>",
            "<type>5</type>",
            "<url><![CDATA[https://example.com/x?a=1&b=2]]></url>",
            "</appmsg>"
        );
        assert_eq!(
            extract_appmsg_url(xml).as_deref(),
            Some("https://example.com/x?a=1&b=2")
        );
    }

    #[test]
    fn extract_appmsg_url_falls_back_to_url1() {
        let xml = concat!(
            "<appmsg>",
            "<type>5</type>",
            "<url1>https://example.com/fallback</url1>",
            "</appmsg>"
        );
        assert_eq!(
            extract_appmsg_url(xml).as_deref(),
            Some("https://example.com/fallback")
        );
    }

    #[test]
    fn extract_appmsg_url_ignores_non_http_values() {
        let xml = concat!(
            "<appmsg>",
            "<type>5</type>",
            "<url>weixin://bizmsgmenu?msgmenucontent=foo</url>",
            "</appmsg>"
        );
        assert_eq!(extract_appmsg_url(xml), None);
    }

    #[test]
    fn extract_appmsg_url_ignores_refermsg() {
        let xml = concat!(
            "<appmsg>",
            "<type>57</type>",
            "<url>https://example.com/nested</url>",
            "</appmsg>"
        );
        assert_eq!(extract_appmsg_url(xml), None);
    }

    #[test]
    fn extract_favorite_url_reads_link_tag() {
        let xml = concat!(
            "<favitem>",
            "<type>5</type>",
            "<link><![CDATA[https://mp.weixin.qq.com/s?__biz=foo&mid=1]]></link>",
            "</favitem>"
        );
        assert_eq!(
            extract_favorite_url(xml).as_deref(),
            Some("https://mp.weixin.qq.com/s?__biz=foo&mid=1")
        );
    }

    #[test]
    fn extract_favorite_url_ignores_non_http_values() {
        let xml = concat!(
            "<favitem>",
            "<type>5</type>",
            "<link>weixin://favorites/item/1</link>",
            "</favitem>"
        );
        assert_eq!(extract_favorite_url(xml), None);
    }

    fn media_object(value: &Value) -> &serde_json::Map<String, Value> {
        value.as_object().expect("media entry should be an object")
    }

    #[test]
    fn single_image_media() {
        let xml = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <mediaList>
        <media>
          <type>2</type>
          <url enc_idx="1" key="placeholder-key" token="placeholder-token" md5="placeholder-md5">https://szmmsns.qpic.cn/&lt;redacted&gt;/image.jpg</url>
          <thumb enc_idx="0" key="placeholder-thumb-key" token="placeholder-thumb-token">https://szmmsns.qpic.cn/&lt;redacted&gt;/thumb.jpg</thumb>
          <size width="1440" height="1080" totalSize="123456" />
        </media>
      </mediaList>
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;

        let media = parse_post_media(xml);
        assert_eq!(media.len(), 1);

        let item = media_object(&media[0]);
        assert_eq!(item.get("type").and_then(Value::as_str), Some("2"));
        assert_eq!(
            item.get("url").and_then(Value::as_str),
            Some("https://szmmsns.qpic.cn/<redacted>/image.jpg")
        );
        assert_eq!(
            item.get("thumb").and_then(Value::as_str),
            Some("https://szmmsns.qpic.cn/<redacted>/thumb.jpg")
        );
        assert_eq!(item.get("url_enc_idx").and_then(Value::as_str), Some("1"));
        assert_eq!(
            item.get("url_key").and_then(Value::as_str),
            Some("placeholder-key")
        );
        assert_eq!(
            item.get("url_token").and_then(Value::as_str),
            Some("placeholder-token")
        );
        assert_eq!(
            item.get("md5").and_then(Value::as_str),
            Some("placeholder-md5")
        );
        assert_eq!(item.get("width").and_then(Value::as_i64), Some(1440));
        assert_eq!(item.get("height").and_then(Value::as_i64), Some(1080));
        assert_eq!(item.get("total_size").and_then(Value::as_i64), Some(123456));
    }

    #[test]
    fn three_images_media() {
        let xml = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <mediaList>
        <media>
          <type>2</type>
          <sub_type>10</sub_type>
          <url enc_idx="1" key="placeholder-key-1" token="placeholder-token-1">https://szmmsns.qpic.cn/&lt;redacted&gt;/image-1.jpg</url>
          <thumb>https://szmmsns.qpic.cn/&lt;redacted&gt;/thumb-1.jpg</thumb>
          <size width="100" height="200" totalSize="111" />
        </media>
        <media>
          <type>2</type>
          <sub_type>11</sub_type>
          <url enc_idx="0" key="placeholder-key-2" token="placeholder-token-2">https://szmmsns.qpic.cn/&lt;redacted&gt;/image-2.jpg</url>
          <thumb>https://szmmsns.qpic.cn/&lt;redacted&gt;/thumb-2.jpg</thumb>
          <size width="300" height="400" totalSize="222" />
        </media>
        <media>
          <type>6</type>
          <url>https://szmmsns.qpic.cn/&lt;redacted&gt;/image-3.jpg</url>
          <thumb enc_idx="1" key="placeholder-thumb-key-3" token="placeholder-thumb-token-3">https://szmmsns.qpic.cn/&lt;redacted&gt;/thumb-3.jpg</thumb>
          <size width="500" height="600" totalSize="333" />
        </media>
      </mediaList>
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;

        let media = parse_post_media(xml);
        assert_eq!(media.len(), 3);

        let first = media_object(&media[0]);
        assert_eq!(first.get("sub_type").and_then(Value::as_str), Some("10"));
        assert_eq!(
            first.get("url_key").and_then(Value::as_str),
            Some("placeholder-key-1")
        );

        let second = media_object(&media[1]);
        assert_eq!(second.get("sub_type").and_then(Value::as_str), Some("11"));
        assert_eq!(second.get("width").and_then(Value::as_i64), Some(300));

        let third = media_object(&media[2]);
        assert_eq!(third.get("type").and_then(Value::as_str), Some("6"));
        assert_eq!(
            third.get("thumb_key").and_then(Value::as_str),
            Some("placeholder-thumb-key-3")
        );
    }

    #[test]
    fn video_media() {
        let xml = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <mediaList>
        <media>
          <type>15</type>
          <url enc_idx="1" key="placeholder-video-key" token="placeholder-video-token">https://szmmsns.qpic.cn/&lt;redacted&gt;/video.mp4</url>
          <thumb>https://szmmsns.qpic.cn/&lt;redacted&gt;/video-thumb.jpg</thumb>
          <size width="720" height="1280" />
          <videomd5>&lt;placeholder-video-md5&gt;</videomd5>
          <videoDuration>37</videoDuration>
        </media>
      </mediaList>
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;

        let media = parse_post_media(xml);
        assert_eq!(media.len(), 1);

        let item = media_object(&media[0]);
        assert_eq!(
            item.get("video_md5").and_then(Value::as_str),
            Some("<placeholder-video-md5>")
        );
        assert_eq!(item.get("video_duration").and_then(Value::as_i64), Some(37));
        assert!(!item.contains_key("total_size"));
    }

    #[test]
    fn text_only_post() {
        let without_media_list = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <type>1</type>
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;
        let empty_media_list = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <mediaList />
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;

        assert!(parse_post_media(without_media_list).is_empty());
        assert!(parse_post_media(empty_media_list).is_empty());
    }

    #[test]
    fn malformed_xml() {
        let xml = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <mediaList>
        <media>
          <type>2</type>
      </mediaList>
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;

        assert!(parse_post_media(xml).is_empty());
    }

    #[test]
    fn size_without_total_size_omits_total_size_key() {
        let xml = r#"
<SnsDataItem>
  <TimelineObject>
    <ContentObject>
      <mediaList>
        <media>
          <type>2</type>
          <size width="640" height="480" />
        </media>
      </mediaList>
    </ContentObject>
  </TimelineObject>
</SnsDataItem>
        "#;

        let media = parse_post_media(xml);
        assert_eq!(media.len(), 1);
        let item = media_object(&media[0]);
        assert_eq!(item.get("width").and_then(Value::as_i64), Some(640));
        assert_eq!(item.get("height").and_then(Value::as_i64), Some(480));
        assert!(!item.contains_key("total_size"));
    }

    #[test]
    fn parse_post_xml_extracts_links_finder_feed_and_video_enc_key() {
        let xml_link = r#"
<TimelineObject>
  <createTime>1798777433</createTime>
  <username>wxid_u1</username>
  <contentDesc>推荐这篇文章</contentDesc>
  <ContentObject>
    <type>3</type>
    <title>示例文章标题</title>
    <description>摘要</description>
    <contentUrl>https://example.com/post/1</contentUrl>
    <finderFeed>
      <nickname>某视频号</nickname>
      <desc>视频号简介</desc>
      <objectId>123456</objectId>
      <mediaCount>1</mediaCount>
    </finderFeed>
  </ContentObject>
</TimelineObject>
"#;
        let p = parse_post_xml(100, "", xml_link);
        assert_eq!(p.content_type, "3");
        assert_eq!(p.link_title, "示例文章标题");
        assert_eq!(p.link_url, "https://example.com/post/1");
        assert_eq!(p.link_desc, "摘要");
        let ff = p.finder_feed.as_ref().unwrap();
        assert_eq!(ff["nickname"], "某视频号");
        assert_eq!(ff["media_count"], 1);

        let xml_video = r#"
<TimelineObject>
  <createTime>1798777500</createTime>
  <ContentObject>
    <type>15</type>
    <title>Weixin Sight</title>
    <contentUrl>https://support.weixin.qq.com/cgi-bin/mmsupport-bin/readtemplate?t=page</contentUrl>
    <mediaList>
      <media>
        <id>999</id>
        <type>6</type>
        <enc key="1437086259">1</enc>
        <url type="1" md5="abc" videomd5="vmd5">http://video.example/dl</url>
      </media>
    </mediaList>
  </ContentObject>
</TimelineObject>
"#;
        let pv = parse_post_xml(101, "wxid_u2", xml_video);
        assert!(pv.link_title.is_empty());
        assert!(pv.link_url.is_empty());
        assert_eq!(pv.media[0]["id"], "999");
        assert_eq!(pv.media[0]["enc_key"], "1437086259");
        assert_eq!(pv.media[0]["video_md5"], "vmd5");

        let xml_loc_app = r#"
<TimelineObject>
  <createTime>1798777600</createTime>
  <username>wxid_u3</username>
  <location city="上海市" country="中国" latitude="121.4431" longitude="31.2335" poiAddress="常德路800号" />
  <appInfo><appName>哔哩哔哩</appName></appInfo>
  <ContentObject>
    <type>4</type>
    <musicShareItem>
      <mvSingerName>Lana Del Rey</mvSingerName>
      <mvAlbumName>Born To Die</mvAlbumName>
      <musicDuration>227000</musicDuration>
    </musicShareItem>
  </ContentObject>
</TimelineObject>
"#;
        let pl = parse_post_xml(102, "", xml_loc_app);
        assert_eq!(pl.location, "上海市");
        let ld = pl.location_detail.as_ref().unwrap();
        assert_eq!(ld["country"], "中国");
        assert_eq!(ld["poi_address"], "常德路800号");
        assert!((ld["lat"].as_f64().unwrap() - 31.2335).abs() < 1e-4);
        assert!((ld["lng"].as_f64().unwrap() - 121.4431).abs() < 1e-4);
        assert_eq!(pl.app_name, "哔哩哔哩");
        let mu = pl.music.as_ref().unwrap();
        assert_eq!(mu["singer"], "Lana Del Rey");
        assert_eq!(mu["album"], "Born To Die");
    }

    #[test]
    fn fmt_content_enriches_sticker_caption_from_emoticon_map() {
        let mut captions = HashMap::new();
        captions.insert(
            "750254495c59e629938b06cfe58cd528".to_string(),
            "祝福泥".to_string(),
        );
        let xml = r#"<msg><emoji fromusername="a" md5="750254495C59E629938B06CFE58CD528" /></msg>"#;
        assert_eq!(
            fmt_content_with_captions(1, 47, xml, false, Some(&captions)),
            "[表情: 祝福泥]"
        );
        assert_eq!(
            fmt_content_with_captions(1, 47, "<msg><emoji md5=\"unknown\" /></msg>", false, Some(&captions)),
            "[表情]"
        );
    }

    #[test]
    fn parse_attachment_kinds_supports_image_video_file_and_all() {
        use crate::attachment::AttachmentKind;
        let all = parse_attachment_kinds(Some(&["all".into()])).unwrap();
        assert_eq!(
            all,
            vec![
                (AttachmentKind::Image, 3),
                (AttachmentKind::Video, 43),
                (AttachmentKind::File, 49),
            ]
        );
        let vf = parse_attachment_kinds(Some(&["video".into(), "file".into()])).unwrap();
        assert_eq!(vf, vec![(AttachmentKind::Video, 43), (AttachmentKind::File, 49)]);
    }

    #[test]
    fn extract_via_hardlink_copies_file_and_prefers_mp4_for_video() {
        use crate::attachment::{AttachmentId, AttachmentKind};
        let root = std::env::temp_dir().join(format!(
            "wx_hardlink_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let msg_file = root.join("msg").join("file").join("2025-11");
        let msg_vid = root.join("msg").join("video").join("2025-11");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&msg_file).unwrap();
        std::fs::create_dir_all(&msg_vid).unwrap();

        std::fs::write(msg_file.join("report.pdf"), b"%PDF-1.7 test").unwrap();
        std::fs::write(msg_vid.join("clip.jpg"), b"thumb").unwrap();
        std::fs::write(msg_vid.join("clip.mp4"), b"\x00\x00\x00\x1cftypisom").unwrap();

        let hl_db = root.join("hardlink.db");
        {
            let conn = Connection::open(&hl_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE dir2id (username TEXT);
                 INSERT INTO dir2id (rowid, username) VALUES (9, '2025-11');
                 CREATE TABLE file_hardlink_info_v4 (
                     md5_hash INT, md5 TEXT, type INT, file_name TEXT,
                     file_size INT, modify_time INT, dir1 INT, dir2 INT, _rowid_ INT, extra_buffer BLOB
                 );
                 INSERT INTO file_hardlink_info_v4 VALUES (1, 'aaa111', 1, 'report.pdf', 13, 1762847358, 9, 0, 1, x'');
                 CREATE TABLE video_hardlink_info_v4 (
                     md5_hash INT, md5 TEXT, type INT, file_name TEXT,
                     file_size INT, modify_time INT, dir1 INT, dir2 INT, _rowid_ INT, extra_buffer BLOB
                 );
                 INSERT INTO video_hardlink_info_v4 VALUES (2, 'bbb222', 3, 'clip.jpg', 5, 1762847360, 9, 0, 1, x'');
                 INSERT INTO video_hardlink_info_v4 VALUES (3, 'bbb222', 3, 'clip.mp4', 12, 1762847360, 9, 0, 2, x'');",
            )
            .unwrap();
        }

        let fid = AttachmentId {
            v: 1,
            chat: "wxid_a".into(),
            local_id: 10,
            create_time: 1762847358,
            kind: AttachmentKind::File,
            db: None,
            md5: Some("aaa111".into()),
            file_name: Some("report.pdf".into()),
        };
        let frep = extract_via_hardlink(&fid, &hl_db, &root, None, Some(out_dir.clone()), false).unwrap();
        assert_eq!(frep["file_name"], "report.pdf");
        assert_eq!(frep["decoder"], "hardlink_copy");
        assert_eq!(std::fs::read(out_dir.join("report.pdf")).unwrap(), b"%PDF-1.7 test");

        let vid = AttachmentId {
            v: 1,
            chat: "wxid_a".into(),
            local_id: 11,
            create_time: 1762847360,
            kind: AttachmentKind::Video,
            db: None,
            md5: Some("bbb222".into()),
            file_name: None,
        };
        let vrep = extract_via_hardlink(&vid, &hl_db, &root, None, Some(out_dir.clone()), false).unwrap();
        assert_eq!(vrep["file_name"], "clip.mp4");
        assert_eq!(vrep["format"], "mp4");
        assert_eq!(std::fs::read(out_dir.join("clip.mp4")).unwrap(), b"\x00\x00\x00\x1cftypisom");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_payment_and_solitaire_helpers() {
        let transfer_xml = r#"<msg><appmsg><type>2000</type><title>微信转账</title><wcpayinfo><paysubtype>3</paysubtype><feedesc>￥128.50</feedesc><pay_memo>饭钱</pay_memo></wcpayinfo></appmsg></msg>"#;
        assert_eq!(
            parse_appmsg(transfer_xml).as_deref(),
            Some("[转账 ￥128.50] (已收款) 饭钱")
        );
        let rec = parse_payment_record(transfer_xml).unwrap();
        assert_eq!(rec["kind"], "transfer");
        assert_eq!(rec["amount_yuan"], 128.5);
        assert_eq!(rec["status"], "已收款");
        assert_eq!(rec["memo"], "饭钱");

        let rp_xml = r#"<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>新年快乐</sendertitle></wcpayinfo></appmsg></msg>"#;
        assert_eq!(parse_appmsg(rp_xml).as_deref(), Some("[红包] 新年快乐"));
        assert_eq!(parse_payment_record(rp_xml).unwrap()["kind"], "red_packet");

        let sol = "#接龙\n周末活动\n\n1. Alice\n2. Bob\n3、Charlie";
        assert_eq!(
            parse_solitaire_entries(sol),
            vec!["1. Alice", "2. Bob", "3、Charlie"]
        );
    }
}
