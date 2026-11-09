//! SQLite 会话存储，逐条对着 `agent/conversation.py` 抄。
//!
//! 表结构、`sort_order` 顶到最大值的写法、用户首条消息当标题、时间戳格式
//! `%Y-%m-%dT%H:%M:%S`（本地时间、无时区）都是响应内容的一部分，不能"等价改写"。

use chrono::Local;
use rusqlite::{params, Connection};
use serde_json::Value;

use crate::error::ApiError;
use crate::pyjson::obj;

#[derive(Debug, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
    pub display_name: Option<String>,
    pub timestamp: String,
    pub character_id: String,
}

impl Message {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "role": self.role,
            "content": self.content,
            "display_name": self.display_name,
            "timestamp": self.timestamp,
            "character_id": self.character_id,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    path: std::path::PathBuf,
}

impl Store {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 对应 `_init_db()`：WAL + 建表 + 两条 ALTER 迁移（存在即失败，忽略）。
    pub fn open(&self) -> Result<Connection, ApiError> {
        let conn = Connection::open(&self.path)
            .map_err(|e| ApiError::internal(format!("打开 conversations.db 失败: {e}")))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;")
            .map_err(|e| ApiError::internal(e.to_string()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY, title TEXT DEFAULT '', created_at TEXT, updated_at TEXT,
                sort_order INTEGER DEFAULT 0, avatar TEXT DEFAULT '');
             CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT, conv_id TEXT, role TEXT, content TEXT,
                display_name TEXT, timestamp TEXT,
                FOREIGN KEY (conv_id) REFERENCES conversations(id) ON DELETE CASCADE);
             CREATE INDEX IF NOT EXISTS idx_messages_conv ON messages(conv_id);
             CREATE INDEX IF NOT EXISTS idx_conv_updated ON conversations(updated_at DESC);",
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
        for sql in [
            "ALTER TABLE conversations ADD COLUMN avatar TEXT DEFAULT ''",
            "ALTER TABLE messages ADD COLUMN character_id TEXT DEFAULT ''",
        ] {
            // 列已存在时报错，与 Python 的 except OperationalError: pass 一致
            let _ = conn.execute(sql, []);
        }
        Ok(conn)
    }

    fn now() -> String {
        Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
    }

    pub fn current_id(&self) -> Result<Option<String>, ApiError> {
        let conn = self.open()?;
        Ok(conn
            .query_row("SELECT value FROM settings WHERE key='current_id'", [], |r| r.get::<_, String>(0))
            .ok()
            .filter(|s| !s.is_empty()))
    }

    pub fn set_current_id(&self, conn: &Connection, id: &str) -> Result<(), ApiError> {
        conn.execute("INSERT OR REPLACE INTO settings (key, value) VALUES ('current_id', ?)", params![id])
            .map_err(|e| ApiError::internal(e.to_string()))?;
        Ok(())
    }

    /// 对应 `create()`：`conv_{毫秒时间戳}_{6 位十六进制}`。
    pub fn create(&self) -> Result<String, ApiError> {
        let conn = self.open()?;
        let id = format!("conv_{}_{:06x}", epoch_ms()?, rand_hex3());
        let now = Self::now();
        let max: i64 = conn
            .query_row("SELECT COALESCE(MAX(sort_order), 0) FROM conversations", [], |r| r.get(0))
            .unwrap_or(0);
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at, sort_order) VALUES (?, '', ?, ?, ?)",
            params![id, now, now, max + 1],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
        self.set_current_id(&conn, &id)?;
        // rusqlite 的 Connection 默认就是 autocommit，不需要 Python 那句 conn.commit()
        Ok(id)
    }

    /// `POST /api/conversations` 的响应体：现役是 `create()` 返回的 dict 里取四个字段
    /// 再加 `message_count: len(messages)`，而新建的会话必然没有消息 → 恒为 0。
    pub fn create_json(&self) -> Result<Value, ApiError> {
        let id = self.create()?;
        let conn = self.open()?;
        let (created_at, updated_at, title): (String, String, String) = conn
            .query_row(
                "SELECT created_at, updated_at, title FROM conversations WHERE id=?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| ApiError::internal(e.to_string()))?;
        Ok(obj([
            ("id", Value::String(id)),
            ("title", Value::String(title)),
            ("created_at", Value::String(created_at)),
            ("updated_at", Value::String(updated_at)),
            ("message_count", Value::from(0)),
        ]))
    }

    /// 对应 `get_messages()`，含 `character_id or ''` 的兜底。
    pub fn get_messages(&self, conv_id: &str) -> Result<Vec<Message>, ApiError> {
        let conn = self.open()?;
        let stmt = conn.prepare(
            "SELECT role, content, display_name, timestamp, character_id FROM messages WHERE conv_id=? ORDER BY id",
        );
        match stmt {
            Ok(mut stmt) => {
                let rows = stmt
                    .query_map(params![conv_id], |r| {
                        Ok(Message {
                            role: r.get(0)?,
                            content: r.get(1)?,
                            display_name: r.get(2)?,
                            timestamp: r.get(3)?,
                            character_id: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        })
                    })
                    .map_err(|e| ApiError::internal(e.to_string()))?
                    .filter_map(|x| x.ok())
                    .collect();
                Ok(rows)
            }
            Err(e) => Err(ApiError::internal(e.to_string())),
        }
    }

    /// 对应 `add_message()`。注意 `title` 用的是 Python 的字符切片 `[:50]`，不是字节。
    pub fn add_message(
        &self,
        conv_id: &str,
        role: &str,
        content: &str,
        display_name: Option<&str>,
        character_id: Option<&str>,
    ) -> Result<(), ApiError> {
        let conn = self.open()?;
        let now = Self::now();
        conn.execute(
            "INSERT INTO messages (conv_id, role, content, display_name, timestamp, character_id) VALUES (?, ?, ?, ?, ?, ?)",
            params![conv_id, role, content, display_name, now, character_id.unwrap_or("")],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let bump = |conn: &Connection, title: Option<&str>| -> Result<(), ApiError> {
            let sql = match title {
                Some(_) => "UPDATE conversations SET title=?, updated_at=?, sort_order=(SELECT COALESCE(MAX(sort_order),0)+1 FROM conversations) WHERE id=?",
                None => "UPDATE conversations SET updated_at=?, sort_order=(SELECT COALESCE(MAX(sort_order),0)+1 FROM conversations) WHERE id=?",
            };
            let res = match title {
                Some(t) => conn.execute(sql, params![t, now, conv_id]),
                None => conn.execute(sql, params![now, conv_id]),
            };
            res.map_err(|e| ApiError::internal(e.to_string()))?;
            Ok(())
        };

        if role == "user" {
            let title: Option<String> = conn
                .query_row("SELECT title FROM conversations WHERE id=?", params![conv_id], |r| r.get(0))
                .unwrap_or_default();
            match title {
                Some(t) if t.is_empty() => bump(&conn, Some(&content.chars().take(50).collect::<String>()))?,
                _ => bump(&conn, None)?,
            }
        } else {
            bump(&conn, None)?;
        }
        self.set_current_id(&conn, conv_id)?;
        Ok(())
    }

    // ----------------------------------------------------------------------------------
    // 下面是阶段 3 的读路径与改路径，逐条对着 `agent/conversation.py` 抄。
    // 返回 `Value` 而不是结构体是刻意的：现役 manager 就是返回 dict，
    // 而 `GET /api/conversations/{id}` 里的 messages **只有四个键**（没有 character_id），
    // 与 `get_messages()` 的五键形状不同——用结构体反而会把这两处糊到一起。
    // ----------------------------------------------------------------------------------

    /// 对应 `get()`：会话对象 + 该会话的消息（role/content/display_name/timestamp）。
    pub fn get_conv(&self, conv_id: &str) -> Result<Option<Value>, ApiError> {
        let conn = self.open()?;
        Self::conv_of(&conn, conv_id)
    }

    fn conv_of(conn: &Connection, conv_id: &str) -> Result<Option<Value>, ApiError> {
        let row = conn
            .query_row(
                "SELECT id, title, created_at, updated_at, avatar FROM conversations WHERE id=?",
                params![conv_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .ok();
        let Some((id, title, created_at, updated_at, avatar)) = row else { return Ok(None) };
        let mut stmt = conn
            .prepare("SELECT role, content, display_name, timestamp FROM messages WHERE conv_id=? ORDER BY id")
            .map_err(|e| ApiError::internal(e))?;
        let messages: Vec<Value> = stmt
            .query_map(params![conv_id], |r| {
                Ok(serde_json::json!({
                    "role": r.get::<_, Option<String>>(0)?,
                    "content": r.get::<_, Option<String>>(1)?,
                    "display_name": r.get::<_, Option<String>>(2)?,
                    "timestamp": r.get::<_, Option<String>>(3)?,
                }))
            })
            .map_err(|e| ApiError::internal(e))?
            .filter_map(|x| x.ok())
            .collect();
        Ok(Some(obj([
            ("id", value(id)),
            ("title", value(title)),
            ("created_at", value(created_at)),
            ("updated_at", value(updated_at)),
            ("avatar", value(avatar)),
            ("messages", Value::Array(messages)),
        ])))
    }

    /// 对应 `list_all()`：`ORDER BY sort_order DESC` + `COUNT(m.id)`。
    pub fn list_all(&self) -> Result<Vec<Value>, ApiError> {
        let conn = self.open()?;
        Self::list_with(&conn, None)
    }

    /// `ids` 为 Some 时是 `search()` 那条带 `WHERE c.id IN (...)` 的查询。
    fn list_with(conn: &Connection, ids: Option<&[String]>) -> Result<Vec<Value>, ApiError> {
        let sql = match ids {
            Some(v) => {
                let placeholders = v.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                format!(
                    "SELECT c.id, c.title, c.created_at, c.updated_at, c.avatar, COUNT(m.id)
                     FROM conversations c
                     LEFT JOIN messages m ON c.id = m.conv_id
                     WHERE c.id IN ({placeholders})
                     GROUP BY c.id
                     ORDER BY c.sort_order DESC"
                )
            }
            None => "SELECT c.id, c.title, c.created_at, c.updated_at, c.avatar, COUNT(m.id)
                     FROM conversations c
                     LEFT JOIN messages m ON c.id = m.conv_id
                     GROUP BY c.id
                     ORDER BY c.sort_order DESC"
                .to_string(),
        };
        let mut stmt = conn.prepare(&sql).map_err(|e| ApiError::internal(e))?;
        let map_row = |r: &rusqlite::Row| -> rusqlite::Result<Value> {
            Ok(obj([
                ("id", r.get::<_, Option<String>>(0)?.into()),
                ("title", r.get::<_, Option<String>>(1)?.into()),
                ("created_at", r.get::<_, Option<String>>(2)?.into()),
                ("updated_at", r.get::<_, Option<String>>(3)?.into()),
                ("avatar", r.get::<_, Option<String>>(4)?.into()),
                ("message_count", Value::from(r.get::<_, i64>(5)?)),
            ]))
        };
        let rows = match ids {
            Some(v) => stmt
                .query_map(rusqlite::params_from_iter(v.iter()), map_row)
                .map_err(|e| ApiError::internal(e))?
                .filter_map(|x| x.ok())
                .collect(),
            None => stmt
                .query_map([], map_row)
                .map_err(|e| ApiError::internal(e))?
                .filter_map(|x| x.ok())
                .collect(),
        };
        Ok(rows)
    }

    /// 对应 `switch_to()`：写 settings 再回整份会话。
    pub fn switch_to(&self, conv_id: &str) -> Result<Option<Value>, ApiError> {
        let conn = self.open()?;
        let exists: Option<String> = conn
            .query_row("SELECT id FROM conversations WHERE id=?", params![conv_id], |r| r.get(0))
            .ok();
        let Some(id) = exists else { return Ok(None) };
        self.set_current_id(&conn, &id)?;
        Self::conv_of(&conn, &id)
    }

    /// 对应 `delete()`。**Python 那边恒返回 True**（路由里的 `if ...` 分支不会走 404），
    /// 删不存在的 id 也回 `{"status":"deleted"}`，这是客户端可见的行为，照抄。
    pub fn delete_conv(&self, conv_id: &str) -> Result<(), ApiError> {
        let conn = self.open()?;
        conn.execute("DELETE FROM messages WHERE conv_id=?", params![conv_id])
            .map_err(|e| ApiError::internal(e))?;
        conn.execute("DELETE FROM conversations WHERE id=?", params![conv_id])
            .map_err(|e| ApiError::internal(e))?;
        if Self::current_id_of(&conn)?.as_deref() == Some(conv_id) {
            let next: Option<String> = conn
                .query_row("SELECT id FROM conversations ORDER BY sort_order DESC LIMIT 1", [], |r| r.get(0))
                .ok();
            let keep = next.unwrap_or_default();
            conn.execute("INSERT OR REPLACE INTO settings (key, value) VALUES ('current_id', ?)", params![keep])
                .map_err(|e| ApiError::internal(e))?;
        }
        Ok(())
    }

    /// 对应 `clear_messages()`。注意 `updated_at` 会动，但 `sort_order` 不动。
    pub fn clear_messages(&self, conv_id: &str) -> Result<(), ApiError> {
        let conn = self.open()?;
        conn.execute("DELETE FROM messages WHERE conv_id=?", params![conv_id])
            .map_err(|e| ApiError::internal(e))?;
        conn.execute("UPDATE conversations SET updated_at=? WHERE id=?", params![Self::now(), conv_id])
            .map_err(|e| ApiError::internal(e))?;
        Ok(())
    }

    /// 对应 `rename()`：只动 title，不动 updated_at / sort_order。
    pub fn rename(&self, conv_id: &str, title: &str) -> Result<(), ApiError> {
        let conn = self.open()?;
        conn.execute("UPDATE conversations SET title=? WHERE id=?", params![title, conv_id])
            .map_err(|e| ApiError::internal(e))?;
        Ok(())
    }

    /// 给已有连接读 `settings.current_id`（空串按 None 处理，与 `current_id()` 同规则）。
    fn current_id_of(conn: &Connection) -> Result<Option<String>, ApiError> {
        Ok(conn
            .query_row("SELECT value FROM settings WHERE key='current_id'", [], |r| r.get::<_, String>(0))
            .ok()
            .filter(|s| !s.is_empty()))
    }

    /// 对应 `search()`。空关键词直接退化成 `list_all()`——**返回的条目没有
    /// `match_type`/`snippets`/`snippet_indices` 这三个键**，这是键集合的差异，不是值差异。
    pub fn search(&self, keyword: &str) -> Result<Vec<Value>, ApiError> {
        if keyword.trim().is_empty() {
            return self.list_all();
        }
        let kw = keyword.trim();
        let conn = self.open()?;
        // 标题命中：LIKE 的大小写不敏感只对 ASCII 生效（SQLite 默认行为），两侧同一个引擎，照抄
        let title_hits: Vec<String>;
        {
            let mut stmt = conn
                .prepare("SELECT id FROM conversations WHERE title LIKE ?")
                .map_err(|e| ApiError::internal(e))?;
            let rows = stmt
                .query_map(params![format!("%{kw}%")], |r| r.get::<_, String>(0))
                .map_err(|e| ApiError::internal(e))?;
            title_hits = rows.filter_map(|x| x.ok()).collect();
        }
        let msg_rows: Vec<(String, String, i64)>;
        {
            let mut stmt = conn
                .prepare("SELECT m.conv_id, m.content, m.id FROM messages m WHERE m.content LIKE ? ORDER BY m.conv_id, m.id")
                .map_err(|e| ApiError::internal(e))?;
            let rows = stmt
                .query_map(params![format!("%{kw}%")], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| ApiError::internal(e))?;
            msg_rows = rows.filter_map(|x| x.ok()).collect();
        }

        let mut snippets: Vec<(String, Vec<String>, Vec<i64>)> = Vec::new();
        let kwc: Vec<char> = kw.to_lowercase().chars().collect();
        for (conv_id, content, msg_id) in &msg_rows {
            if !snippets.iter().any(|(c, _, _)| c == conv_id) {
                snippets.push((conv_id.clone(), Vec::new(), Vec::new()));
            }
            let entry = snippets.iter_mut().find(|(c, _, _)| c == conv_id).expect("刚插过");
            let contentc: Vec<char> = content.chars().collect();
            let contentl: Vec<char> = content.to_lowercase().chars().collect();
            let content_len = contentc.len();
            let mut idx = find_sub(&contentl, &kwc, 0);
            while idx != usize::MAX {
                let start = idx.saturating_sub(30);
                let end = (idx + kwc.len() + 30).min(content_len);
                let mut snippet: String = contentc[start..end].iter().collect();
                if start > 0 {
                    snippet = format!("...{snippet}");
                }
                if end < content_len {
                    snippet.push_str("...");
                }
                // 消息序号：前端用它定位到第几条（Python 用一次 COUNT 查询算，这里照做）
                let msg_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM messages WHERE conv_id=? AND id<=?",
                        params![conv_id, msg_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if !entry.1.contains(&snippet) {
                    entry.1.push(snippet);
                    entry.2.push(msg_count - 1);
                }
                if entry.1.len() >= 3 {
                    break;
                }
                let next = find_sub(&contentl, &kwc, idx + 1);
                if next == usize::MAX {
                    break;
                }
                idx = next;
            }
        }

        let mut all_ids: Vec<String> = title_hits.clone();
        for (c, _, _) in &snippets {
            if !all_ids.iter().any(|x| x == c) {
                all_ids.push(c.clone());
            }
        }
        if all_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut base = Self::list_with(&conn, Some(&all_ids))?;
        for item in &mut base {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let match_type = if title_hits.iter().any(|t| t == &id) { "title" } else { "content" };
            let (_, snips, indices) = snippets.iter().find(|(c, _, _)| *c == id).map_or_else(
                || (String::new(), Vec::new(), Vec::new()),
                |x| (x.0.clone(), x.1.clone(), x.2.clone()),
            );
            as_object_mut(item).insert("match_type".into(), Value::String(match_type.to_string()));
            as_object_mut(item).insert("snippets".into(), Value::Array(snips.into_iter().map(Value::String).collect()));
            as_object_mut(item).insert(
                "snippet_indices".into(),
                Value::Array(indices.into_iter().map(Value::from).collect()),
            );
        }
        Ok(base)
    }
}

/// `str.find` 的字符版：找不到返回 usize::MAX（Python 是 −1）。
fn find_sub(hay: &[char], needle: &[char], from: usize) -> usize {
    if needle.is_empty() {
        return if from <= hay.len() { from } else { usize::MAX };
    }
    if hay.len() < from + needle.len() {
        return usize::MAX;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map_or(usize::MAX, |p| p + from)
}

fn value(o: Option<String>) -> Value {
    match o {
        Some(s) => Value::String(s),
        None => Value::Null,
    }
}

fn as_object_mut(v: &mut Value) -> &mut serde_json::Map<String, Value> {
    v.as_object_mut().expect("list_with 造出来的就是对象")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// 期望值全部取自参考实现：`twa-contract-private/scripts/conversation_groundtruth.py`
    /// → `contract/conversation_groundtruth.json`。这里断言的都是当时踩过/容易猜错的几处：
    /// 空关键词退化成的列表**少三个键**、标题命中优先于内容命中、片段的 `...` 只在被截断时加、
    /// `delete` 恒成功、`rename` 不动 `updated_at`。
    fn seeded_store() -> Store {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("twa-store-test-{}-{n}.db", std::process::id()));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let store = Store::new(&path);
        let conn = store.open().expect("建库");
        for (id, title, created, updated, order) in [
            ("conv_a", "今晚的风有点凉", "2026-01-01T10:00:00", "2026-01-01T10:05:00", 10),
            ("conv_b", "另一段对话", "2026-01-02T10:00:00", "2026-01-02T10:05:00", 20),
            ("conv_c", "", "2026-01-03T10:00:00", "2026-01-03T10:05:00", 30),
        ] {
            conn.execute(
                "INSERT INTO conversations (id, title, created_at, updated_at, sort_order, avatar) VALUES (?,?,?,?,?,?)",
                params![id, title, created, updated, order, ""],
            )
            .unwrap();
        }
        for (conv_id, role, content, name, ts) in [
            ("conv_a", "user", "今晚的风有点凉，我想出去走走", "你", "2026-01-01T10:00:00"),
            (
                "conv_a",
                "assistant",
                "好呀。今晚的风确实有点凉，穿外套吧。今晚的风有点凉这句重复了三次：今晚的风有点凉",
                "AI",
                "2026-01-01T10:00:10",
            ),
            ("conv_b", "user", "Mixed CASE Weather Is Here", "你", "2026-01-02T10:00:00"),
            ("conv_b", "assistant", "第一段没有关键词", "AI", "2026-01-02T10:00:10"),
            ("conv_c", "user", "完全无关的内容", "你", "2026-01-03T10:00:00"),
        ] {
            conn.execute(
                "INSERT INTO messages (conv_id, role, content, display_name, timestamp, character_id) VALUES (?,?,?,?,?,?)",
                params![conv_id, role, content, name, ts, "default"],
            )
            .unwrap();
        }
        conn.execute("INSERT OR REPLACE INTO settings (key, value) VALUES ('current_id', 'conv_a')", [])
            .unwrap();
        drop(conn);
        store
    }

    fn s(v: &Value, key: &str) -> String {
        v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
    }

    #[test]
    fn list_all_is_sorted_by_sort_order_desc_with_exact_keys() {
        let list = seeded_store().list_all().unwrap();
        let ids: Vec<String> = list.iter().map(|c| s(c, "id")).collect();
        assert_eq!(ids, vec!["conv_c", "conv_b", "conv_a"], "ORDER BY sort_order DESC");
        let keys: Vec<String> = list[0].as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            vec!["id", "title", "created_at", "updated_at", "avatar", "message_count"],
            "键顺序是响应体的一部分"
        );
        assert_eq!(list[2]["message_count"], Value::from(2));
        assert_eq!(list[0]["message_count"], Value::from(1));
    }

    #[test]
    fn conversation_get_returns_four_key_messages() {
        let conv = seeded_store().get_conv("conv_a").unwrap().unwrap();
        assert_eq!(s(&conv, "title"), "今晚的风有点凉");
        let msgs = conv["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let keys: Vec<String> = msgs[0].as_object().unwrap().keys().cloned().collect();
        // 注意：这里没有 character_id——它是 get_messages() 的第五个键，两个形状不能糊在一起
        assert_eq!(keys, vec!["role", "content", "display_name", "timestamp"]);
        assert_eq!(s(&msgs[0], "role"), "user");
        assert!(seeded_store().get_conv("nope").unwrap().is_none());
    }

    #[test]
    fn empty_keyword_degrades_to_list_without_the_three_extra_keys() {
        let store = seeded_store();
        for kw in ["", "   "] {
            let got = store.search(kw).unwrap();
            assert_eq!(got.len(), 3, "{kw:?} 应退化成 list_all");
            let keys: Vec<String> = got[0].as_object().unwrap().keys().cloned().collect();
            assert!(!keys.contains(&"match_type".to_string()), "{kw:?} 不该带搜索才有的键");
            assert!(!keys.contains(&"snippets".to_string()));
            assert!(!keys.contains(&"snippet_indices".to_string()));
        }
    }

    #[test]
    fn title_hit_wins_and_snippets_take_the_measured_windows() {
        let store = seeded_store();
        let got = store.search("今晚").unwrap();
        assert_eq!(got.len(), 1);
        let hit = &got[0];
        assert_eq!(s(hit, "id"), "conv_a");
        assert_eq!(s(hit, "match_type"), "title", "标题命中优先于内容命中");
        assert_eq!(
            hit["snippets"],
            serde_json::json!([
                "今晚的风有点凉，我想出去走走",
                "好呀。今晚的风确实有点凉，穿外套吧。今晚的风有点凉这句重复了三次：今晚...",
                "好呀。今晚的风确实有点凉，穿外套吧。今晚的风有点凉这句重复了三次：今晚的风有点凉"
            ]),
            "片段窗口与 ... 的位置必须与参考实现逐字一致"
        );
        assert_eq!(hit["snippet_indices"], serde_json::json!([0, 1, 1]), "0 基消息序号来自 COUNT(*)");
    }

    #[test]
    fn content_only_hit_and_three_snippet_cap() {
        let store = seeded_store();
        let got = store.search("有点凉").unwrap();
        assert_eq!(
            got[0]["snippets"],
            serde_json::json!([
                "今晚的风有点凉，我想出去走走",
                "好呀。今晚的风确实有点凉，穿外套吧。今晚的风有点凉这句重复了三次：今晚的风有点凉",
                "...确实有点凉，穿外套吧。今晚的风有点凉这句重复了三次：今晚的风有点凉"
            ]),
            "第三条的开头有 ...（起始位置不在 0）"
        );
        // 上限 3 条：同一条消息里第三次之后的命中不再收集
        let more = store.search("今晚的风").unwrap();
        assert!(more[0]["snippets"].as_array().unwrap().len() <= 3, "最多三条");
    }

    #[test]
    fn like_is_case_insensitive_for_ascii_only() {
        let store = seeded_store();
        let got = store.search("weather").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(s(&got[0], "id"), "conv_b");
        assert_eq!(s(&got[0], "match_type"), "content");
        assert_eq!(got[0]["snippets"], serde_json::json!(["Mixed CASE Weather Is Here"]), "整条都在窗口内，不加 ...");
        // 中文没有大小写可言，找不到的就是空
        assert!(store.search("无关的内容XYZ").unwrap().is_empty());
        assert!(store.search("不存在的词").unwrap().is_empty());
    }

    #[test]
    fn rename_moves_only_title() {
        let store = seeded_store();
        store.rename("conv_b", "改过的标题").unwrap();
        let conv = store.get_conv("conv_b").unwrap().unwrap();
        assert_eq!(s(&conv, "title"), "改过的标题");
        assert_eq!(s(&conv, "updated_at"), "2026-01-02T10:05:00", "rename 不动 updated_at");
        assert_eq!(conv["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn clear_empties_messages_and_bumps_updated_at_only() {
        let store = seeded_store();
        let before = s(&store.get_conv("conv_a").unwrap().unwrap(), "updated_at");
        store.clear_messages("conv_a").unwrap();
        let after = store.get_conv("conv_a").unwrap().unwrap();
        assert_eq!(after["messages"], serde_json::json!([]));
        assert_eq!(s(&after, "title"), "今晚的风有点凉", "clear 不动 title");
        assert_ne!(s(&after, "updated_at"), before);
        // sort_order 没被顶上去：conv_c(30) 仍排在最前
        assert_eq!(s(&store.list_all().unwrap()[0], "id"), "conv_c");
    }

    #[test]
    fn delete_always_succeeds_and_repoints_current_id() {
        let store = seeded_store();
        store.delete_conv("conv_a").unwrap(); // 它正是 current_id
        assert_eq!(store.current_id().unwrap().as_deref(), Some("conv_c"), "顶到 sort_order 最大的那条");
        assert_eq!(store.list_all().unwrap().len(), 2);
        // 删不存在的会话也**不报错**（参考实现的 delete() 恒返回 True，路由里的 404 是死代码）
        store.delete_conv("nope").unwrap();
        assert_eq!(store.current_id().unwrap().as_deref(), Some("conv_c"));

        store.delete_conv("conv_c").unwrap();
        store.delete_conv("conv_b").unwrap();
        assert_eq!(store.current_id().unwrap(), None, "最后一条当前会话被删 → settings 写空串 → null");
    }

    #[test]
    fn switch_returns_the_whole_conversation_or_none() {
        let store = seeded_store();
        let conv = store.switch_to("conv_b").unwrap().unwrap();
        assert_eq!(s(&conv, "id"), "conv_b");
        assert_eq!(conv["messages"].as_array().unwrap().len(), 2);
        assert_eq!(store.current_id().unwrap().as_deref(), Some("conv_b"));
        assert!(store.switch_to("nope").unwrap().is_none());
        assert_eq!(store.current_id().unwrap().as_deref(), Some("conv_b"), "switch 失败不改 current_id");
    }

    #[test]
    fn create_shape_matches_route_expectation() {
        let store = seeded_store();
        let conv = store.create_json().unwrap();
        let keys: Vec<String> = conv.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, vec!["id", "title", "created_at", "updated_at", "message_count"]);
        assert_eq!(conv["message_count"], Value::from(0));
        assert_eq!(s(&conv, "title"), "");
        // conv_{13 位毫秒}_{6 位小写十六进制}——两个固件与前端都不解析它，但它是响应体的一部分
        let id = s(&conv, "id");
        let rest = id.strip_prefix("conv_").expect(&format!("id 前缀不对: {id}"));
        let (ms, hex) = rest.split_once('_').expect(&format!("id 分隔不对: {id}"));
        assert_eq!(ms.len(), 13, "毫秒时间戳");
        assert_eq!(hex.len(), 6, "secrets.token_hex(3) 是 6 位");
        assert!(hex.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)), "小写十六进制: {hex}");
        assert_eq!(store.current_id().unwrap().as_deref(), Some(id.as_str()));
    }
}

fn epoch_ms() -> Result<i64, ApiError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .map_err(|e| ApiError::internal(e.to_string()))
}

/// 对应 `secrets.token_hex(3)`：6 位小写十六进制。
fn rand_hex3() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    (nanos ^ (std::process::id() << 16)) % 0x100_0000
}
