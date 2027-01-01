use anyhow::Result;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::cache::DbCache;
use super::query::Names;
use crate::ipc::{Request, Response};

/// 启动 IPC server（Unix socket / Windows named pipe）
pub async fn serve(db: Arc<DbCache>, names: Arc<tokio::sync::RwLock<Arc<Names>>>) -> Result<()> {
    #[cfg(unix)]
    serve_unix(db, names).await?;
    #[cfg(windows)]
    serve_windows(db, names).await?;
    Ok(())
}

#[cfg(unix)]
async fn serve_unix(db: Arc<DbCache>, names: Arc<tokio::sync::RwLock<Arc<Names>>>) -> Result<()> {
    use tokio::net::UnixListener;
    let sock_path = crate::config::sock_path();

    // 删除旧 socket 文件
    if sock_path.exists() {
        let _ = tokio::fs::remove_file(&sock_path).await;
    }

    let listener = UnixListener::bind(&sock_path)?;
    // 设置权限 0600
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
    }

    eprintln!("[server] 监听 {}", sock_path.display());

    loop {
        let (stream, _) = listener.accept().await?;
        let db2 = Arc::clone(&db);
        let names2 = Arc::clone(&names);

        tokio::spawn(async move {
            if let Err(e) = handle_connection_unix(stream, db2, names2).await {
                eprintln!("[server] 连接处理错误: {}", e);
            }
        });
    }
}

#[cfg(unix)]
async fn handle_connection_unix(
    stream: tokio::net::UnixStream,
    db: Arc<DbCache>,
    names: Arc<tokio::sync::RwLock<Arc<Names>>>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    let line = match lines.next_line().await? {
        Some(l) => l,
        None => return Ok(()),
    };

    // 解析请求
    let req: Request = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            let resp = Response::err(format!("JSON 解析错误: {}", e));
            writer.write_all(resp.to_json_line()?.as_bytes()).await?;
            return Ok(());
        }
    };

    let resp = dispatch(req, &db, &names).await;
    writer.write_all(resp.to_json_line()?.as_bytes()).await?;
    Ok(())
}

#[cfg(windows)]
async fn serve_windows(
    db: Arc<DbCache>,
    names: Arc<tokio::sync::RwLock<Arc<Names>>>,
) -> Result<()> {
    use interprocess::local_socket::{tokio::prelude::*, GenericNamespaced, ListenerOptions};

    // interprocess 的 GenericNamespaced 在 Windows 上会自动拼接 `\\.\pipe\` 前缀，
    // 这里必须传相对名；client 端用 `\\.\pipe\wx-cli-daemon` 直接打开可以对上
    let name = "wx-cli-daemon".to_ns_name::<GenericNamespaced>()?;
    let opts = ListenerOptions::new().name(name);
    let listener = opts.create_tokio()?;

    eprintln!("[server] 监听 \\\\.\\pipe\\wx-cli-daemon");

    loop {
        let conn = listener.accept().await?;
        let db2 = Arc::clone(&db);
        let names2 = Arc::clone(&names);

        tokio::spawn(async move {
            if let Err(e) = handle_connection_windows(conn, db2, names2).await {
                eprintln!("[server] 连接处理错误: {}", e);
            }
        });
    }
}

#[cfg(windows)]
async fn handle_connection_windows(
    conn: interprocess::local_socket::tokio::Stream,
    db: Arc<DbCache>,
    names: Arc<tokio::sync::RwLock<Arc<Names>>>,
) -> Result<()> {
    let (reader, mut writer) = tokio::io::split(conn);
    let mut lines = BufReader::new(reader).lines();

    let line = match lines.next_line().await? {
        Some(l) => l,
        None => return Ok(()),
    };

    let req: Request = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            let resp = Response::err(format!("JSON 解析错误: {}", e));
            writer.write_all(resp.to_json_line()?.as_bytes()).await?;
            return Ok(());
        }
    };

    let resp = dispatch(req, &db, &names).await;
    writer.write_all(resp.to_json_line()?.as_bytes()).await?;
    Ok(())
}

/// 获取最新 `Names`：若 `contact/contact.db`（或其 WAL）的 mtime 发生变化则自动刷新，
/// 并保留 `msg_db_keys` / `biz_msg_db_keys`。未变更时只做两次 stat + O(1) `Arc::clone`。
async fn current_names(
    db: &DbCache,
    names: &tokio::sync::RwLock<Arc<Names>>,
) -> Arc<Names> {
    const CONTACT_REL: &str = "contact/contact.db";
    let current = {
        let guard = names.read().await;
        Arc::clone(&*guard)
    };
    if db.key_hex(CONTACT_REL).is_none() {
        return current;
    }
    let live_sig = db.source_mtime_sig(CONTACT_REL);
    if live_sig == (0, 0) || live_sig == current.contact_mtime_sig {
        return current;
    }

    // 写锁内双检，避免并发请求重复重载 contact.db
    let mut guard = names.write().await;
    let live_sig = db.source_mtime_sig(CONTACT_REL);
    if live_sig == (0, 0) || live_sig == guard.contact_mtime_sig {
        return Arc::clone(&*guard);
    }
    match super::query::load_names(db).await {
        Ok(mut refreshed) => {
            refreshed.msg_db_keys = guard.msg_db_keys.clone();
            refreshed.biz_msg_db_keys = guard.biz_msg_db_keys.clone();
            let count = refreshed.map.len();
            let arc = Arc::new(refreshed);
            *guard = Arc::clone(&arc);
            eprintln!("[server] contact.db 已变更，自动刷新联系人缓存: {} 个", count);
            arc
        }
        Err(e) => {
            eprintln!("[server] 自动刷新联系人缓存失败（沿用旧缓存）: {:#}", e);
            Arc::clone(&*guard)
        }
    }
}

async fn dispatch(req: Request, db: &DbCache, names: &tokio::sync::RwLock<Arc<Names>>) -> Response {
    use super::query;
    use crate::ipc::Request::*;

    if matches!(req, Ping) {
        return Response::ok(serde_json::json!({ "pong": true }));
    }
    if matches!(req, ReloadConfig) {
        return match reload_config(db, names).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        };
    }

    let names_arc = current_names(db, names).await;

    match req {
        Ping | ReloadConfig => unreachable!(),
        Sessions {
            limit,
            drafts_only,
            with_meta,
            debug_source,
        } => match query::q_sessions(db, &names_arc, limit, drafts_only, with_meta, debug_source).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        History {
            chat,
            limit,
            offset,
            since,
            until,
            after_ts,
            before_ts,
            msg_type,
            with_meta,
            debug_source,
        } => {
            match query::q_history(
                db,
                &names_arc,
                &chat,
                limit,
                offset,
                since,
                until,
                after_ts,
                before_ts,
                msg_type,
                with_meta,
                debug_source,
            )
            .await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Search {
            keyword,
            chats,
            limit,
            since,
            until,
            msg_type,
            with_meta,
            debug_source,
        } => {
            match query::q_search(
                db,
                &names_arc,
                &keyword,
                chats,
                limit,
                since,
                until,
                msg_type,
                with_meta,
                debug_source,
            )
            .await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Contacts { query, limit, all } => {
            match query::q_contacts(&names_arc, query.as_deref(), limit, all).await {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Unread {
            limit,
            filter,
            with_meta,
            debug_source,
        } => match query::q_unread(db, &names_arc, limit, filter, with_meta, debug_source).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        Members { chat } => match query::q_members(db, &names_arc, &chat).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        NewMessages {
            state,
            limit,
            with_meta,
            debug_source,
        } => {
            match query::q_new_messages(db, &names_arc, state, limit, with_meta, debug_source).await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Favorites {
            limit,
            fav_type,
            query,
        } => match query::q_favorites(db, limit, fav_type, query).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        Stats {
            chat,
            since,
            until,
            with_meta,
            debug_source,
        } => {
            match query::q_stats(db, &names_arc, &chat, since, until, with_meta, debug_source).await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        SnsNotifications {
            limit,
            since,
            until,
            include_read,
        } => {
            match query::q_sns_notifications(db, &names_arc, limit, since, until, include_read)
                .await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        SnsFeed {
            limit,
            since,
            until,
            user,
        } => match query::q_sns_feed(db, &names_arc, limit, since, until, user.as_deref()).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        SnsSearch {
            keyword,
            limit,
            since,
            until,
            user,
        } => {
            match query::q_sns_search(
                db,
                &names_arc,
                &keyword,
                limit,
                since,
                until,
                user.as_deref(),
            )
            .await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Timeline {
            limit,
            offset,
            since,
            until,
            after_ts,
            msg_type,
            with_meta,
            debug_source,
        } => {
            match query::q_timeline(
                db,
                &names_arc,
                limit,
                offset,
                since,
                until,
                after_ts,
                msg_type,
                with_meta,
                debug_source,
            )
            .await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        BizArticles {
            limit,
            account,
            since,
            until,
            unread,
        } => {
            match query::q_biz_articles(db, &names_arc, limit, account, since, until, unread).await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Attachments {
            chat,
            kinds,
            limit,
            offset,
            since,
            until,
            with_meta,
            debug_source,
        } => {
            match query::q_attachments(
                db,
                &names_arc,
                &chat,
                kinds,
                limit,
                offset,
                since,
                until,
                with_meta,
                debug_source,
            )
            .await
            {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Extract {
            attachment_id,
            output,
            output_dir,
            overwrite,
            raw,
        } => match query::q_extract(
            db,
            &names_arc,
            &attachment_id,
            output.as_deref(),
            output_dir.as_deref(),
            overwrite,
            raw,
        )
        .await
        {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        Avatars {
            users,
            output_dir,
            limit,
        } => match query::q_avatars(db, &names_arc, users, output_dir.as_deref(), limit).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        Emoticons { query, limit } => {
            match query::q_emoticons(db, query.as_deref(), limit).await {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Groups {
            query,
            with_announcement,
            limit,
        } => match query::q_groups(db, &names_arc, query.as_deref(), with_announcement, limit).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
        BizAccounts { query, limit } => {
            match query::q_biz_accounts(db, &names_arc, query.as_deref(), limit).await {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Solitaires { chat, query, limit } => {
            match query::q_solitaires(db, &names_arc, chat.as_deref(), query.as_deref(), limit).await {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(e.to_string()),
            }
        }
        Payments {
            chat,
            since,
            until,
            limit,
        } => match query::q_payments(db, &names_arc, chat.as_deref(), since, until, limit).await {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.to_string()),
        },
    }
}

/// 重新加载 all_keys.json，并刷新 Names（msg_db_keys / contact 显示名）。
async fn reload_config(
    db: &DbCache,
    names: &tokio::sync::RwLock<Arc<Names>>,
) -> Result<serde_json::Value> {
    use super::{collect_db_keys, extract_keys, is_biz_msg_db_key, is_msg_db_key};
    use crate::config;

    let cfg = config::load_config()?;
    let keys_content = tokio::fs::read_to_string(&cfg.keys_file)
        .await
        .map_err(|e| anyhow::anyhow!("读取密钥文件 {:?} 失败: {}", cfg.keys_file, e))?;
    let keys_raw: serde_json::Value = serde_json::from_str(&keys_content)?;
    let all_keys = extract_keys(&keys_raw);
    let key_count = all_keys.len();
    db.replace_keys(all_keys.clone()).await;

    let msg_db_keys = collect_db_keys(&all_keys, is_msg_db_key);
    let biz_msg_db_keys = collect_db_keys(&all_keys, is_biz_msg_db_key);

    let names_raw = super::query::load_names(db).await.unwrap_or_else(|e| {
        eprintln!("[server] reload: 加载联系人失败: {}", e);
        Names::default()
    });
    let mut new_names = names_raw;
    new_names.msg_db_keys = msg_db_keys.clone();
    new_names.biz_msg_db_keys = biz_msg_db_keys;
    let contact_count = new_names.map.len();
    {
        let mut guard = names.write().await;
        *guard = Arc::new(new_names);
    }

    eprintln!(
        "[server] ReloadConfig: keys={} msg_shards={} contacts={}",
        key_count,
        msg_db_keys.len(),
        contact_count
    );

    Ok(serde_json::json!({
        "reloaded": true,
        "keys": key_count,
        "msg_shards": msg_db_keys.len(),
        "contacts": contact_count,
    }))
}

#[cfg(test)]
mod contacts_tests {
    use super::super::query::{self, Names};
    use std::collections::HashSet;

    fn fixture_names() -> Names {
        let entries = [
            ("wxid_alice", "Alice"),
            ("wxid_bob", "Bob"),
            ("wxid_cara", "Cara"),
            ("filehelper", "File Helper"),
            ("wxid_room@chatroom", "Room"),
        ];
        let mut names = Names::default();
        names.map = entries
            .iter()
            .map(|(username, display)| (username.to_string(), display.to_string()))
            .collect();
        names.friend_usernames = ["wxid_alice", "wxid_bob", "filehelper", "wxid_room@chatroom"]
            .into_iter()
            .map(str::to_string)
            .collect::<HashSet<_>>();
        names
    }

    fn usernames(value: &serde_json::Value) -> Vec<&str> {
        value["contacts"]
            .as_array()
            .expect("contacts array")
            .iter()
            .map(|contact| contact["username"].as_str().expect("username"))
            .collect()
    }

    #[tokio::test]
    async fn contacts_default_to_friends_and_all_includes_other_private_contacts() {
        let names = fixture_names();

        let friends = query::q_contacts(&names, None, usize::MAX, false)
            .await
            .unwrap();
        assert_eq!(usernames(&friends).len(), 2);
        assert!(usernames(&friends).contains(&"wxid_alice"));
        assert!(usernames(&friends).contains(&"wxid_bob"));
        assert!(!usernames(&friends).contains(&"filehelper"));
        assert!(!usernames(&friends).contains(&"wxid_room@chatroom"));

        let all = query::q_contacts(&names, None, usize::MAX, true)
            .await
            .unwrap();
        assert_eq!(all["total"], 4);
        assert!(usernames(&all).contains(&"wxid_cara"));
        assert!(usernames(&all).contains(&"filehelper"));
        assert!(!usernames(&all).contains(&"wxid_room@chatroom"));
    }

    #[tokio::test]
    async fn contacts_query_and_limit_apply_to_the_selected_set() {
        let names = fixture_names();

        let friends = query::q_contacts(&names, Some("a"), usize::MAX, false)
            .await
            .unwrap();
        assert_eq!(usernames(&friends), vec!["wxid_alice"]);

        let all = query::q_contacts(&names, Some("a"), 1, true).await.unwrap();
        assert_eq!(all["total"], 2);
        assert_eq!(usernames(&all).len(), 1);
        assert!(usernames(&all)[0] == "wxid_alice");
    }

    #[tokio::test]
    async fn current_names_auto_refreshes_when_contact_db_changes_and_preserves_shards() {
        use super::super::cache::{mtime_nanos, DbCache};
        use rusqlite::Connection;
        use std::collections::HashMap;
        use std::sync::Arc;

        let root = std::env::temp_dir().join(format!(
            "wx_names_refresh_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let db_dir = root.join("db_storage");
        let cache_dir = root.join("cache");
        let contact_src = db_dir.join("contact").join("contact.db");
        std::fs::create_dir_all(contact_src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(&contact_src, b"fake encrypted contact db").unwrap();

        let rel_key = "contact/contact.db";
        let cached_hash = format!("{:x}", md5::compute(rel_key.as_bytes()));
        let decrypted_path = cache_dir.join(format!("{}.db", cached_hash));
        {
            let conn = Connection::open(&decrypted_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE contact (
                    username TEXT, nick_name TEXT, remark TEXT, verify_flag INTEGER,
                    flag INTEGER, delete_flag INTEGER, alias TEXT,
                    quan_pin TEXT, remark_quan_pin TEXT,
                    pin_yin_initial TEXT, remark_pin_yin_initial TEXT,
                    encrypt_username TEXT, description TEXT
                );
                INSERT INTO contact VALUES (
                    'wxid_new', '小新', '新备注', 0, 1, 0, 'new_alias',
                    'XIAOXIN', 'XINBEIZHU', 'XX', 'XBZ',
                    'v3_enc_sample@stranger', '测试描述'
                );",
            )
            .unwrap();
        }

        let db_mt = mtime_nanos(&contact_src);
        let mtime_file = cache_dir.join("_mtimes.json");
        std::fs::write(
            &mtime_file,
            serde_json::to_string(&serde_json::json!({
                rel_key: {
                    "db_mt": db_mt,
                    "wal_mt": 0u64,
                    "path": decrypted_path.display().to_string(),
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut all_keys = HashMap::new();
        all_keys.insert(rel_key.to_string(), "11".repeat(32));
        let db = DbCache::with_dirs(db_dir, cache_dir, mtime_file, all_keys)
            .await
            .unwrap();

        // 初始 Names 的 mtime 签名为 (0, 0)，模拟 contact.db 在运行期发生了更新
        let mut stale = Names::default();
        stale.msg_db_keys = vec!["message/message_0.db".into()];
        stale.biz_msg_db_keys = vec!["message/biz_message_0.db".into()];
        let names_lock = tokio::sync::RwLock::new(Arc::new(stale));

        let refreshed = super::current_names(&db, &names_lock).await;
        assert_eq!(refreshed.display("wxid_new"), "新备注");
        assert_eq!(refreshed.display("v3_enc_sample@stranger"), "新备注");
        assert!(refreshed.friend_usernames.contains("wxid_new"));
        assert_eq!(refreshed.contact_mtime_sig, (db_mt, 0));
        assert_eq!(refreshed.msg_db_keys, vec!["message/message_0.db"]);
        assert_eq!(refreshed.biz_msg_db_keys, vec!["message/biz_message_0.db"]);

        // 再次调用走快路径，复用同一个 Arc
        let second = super::current_names(&db, &names_lock).await;
        assert!(Arc::ptr_eq(&refreshed, &second));

        let _ = std::fs::remove_dir_all(&root);
    }
}
