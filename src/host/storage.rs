//! SQLite 本地存储

use crate::host::lock_policy::CriticalMutex;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::MutexGuard};

mod search;
pub(crate) use search::{SearchCandidates, SearchIndex, SearchProbe};

const DATABASE_SCHEMA_VERSION: i64 = 1;

/// 单条剪贴板记录内容上限（4 MiB），避免超大文本在数据库读取、待发送队列与控制面序列化间多份膨胀。
pub const MAX_RECORD_CONTENT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardRecord {
    pub id: i64,
    pub content: String,
    pub mime_type: String,
    pub is_across_devices: bool,
    pub source_device_id: Option<String>,
    pub source_device_name: Option<String>,
    pub source_device_type: Option<String>,
    pub created_at_ms: i64,
    pub is_favorite: bool,
}


pub struct Database {
    conn: CriticalMutex<Connection>,
}

impl Database {
    /// 不从中断的 SQLite 事务中恢复执行；调用者必须重新打开数据库连接。
    fn connection(&self) -> anyhow::Result<MutexGuard<'_, Connection>> {
        self.conn.lock()
    }

    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; PRAGMA cache_size=-256; PRAGMA temp_store=FILE;",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        let db = Self {
            conn: CriticalMutex::new(conn, "SQLite 数据库连接"),
        };
        db.init()?;
        Ok(db)
    }

    fn init(&self) -> anyhow::Result<()> {
        let mut connection = self.connection()?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > DATABASE_SCHEMA_VERSION {
            anyhow::bail!(
                "clipboard database schema {} is newer than supported schema {}",
                version,
                DATABASE_SCHEMA_VERSION
            );
        }

        let transaction = connection.transaction()?;
        if version < 1 {
            transaction.execute_batch(
                "CREATE TABLE IF NOT EXISTS clipboard_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                mime_type TEXT NOT NULL DEFAULT 'text/plain',
                is_across_devices INTEGER NOT NULL DEFAULT 0,
                source_device_id TEXT,
                source_device_name TEXT,
                source_device_type TEXT,
                created_at_ms INTEGER NOT NULL,
                is_favorite INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_created ON clipboard_history(created_at_ms DESC);
            CREATE TABLE IF NOT EXISTS trusted_devices (
                id TEXT PRIMARY KEY, name TEXT NOT NULL,
                device_type TEXT NOT NULL DEFAULT 'pc',
                public_key TEXT NOT NULL, ip_address TEXT,
                last_seen_ms INTEGER NOT NULL DEFAULT 0,
                is_trusted INTEGER NOT NULL DEFAULT 0,
                is_online INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS kv_store (
                key TEXT PRIMARY KEY, value TEXT NOT NULL
            );",
            )?;
        }
        // 派生索引独立标记格式版本，旧版仍能读写主表。启动只建空表，旧记录在搜索时按需补建。
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS clipboard_search_v1 (
                record_id INTEGER PRIMARY KEY REFERENCES clipboard_history(id) ON DELETE CASCADE,
                grams BLOB NOT NULL
            );",
        )?;
        transaction.pragma_update(None, "user_version", DATABASE_SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn add_record(&self, r: &ClipboardRecord) -> anyhow::Result<i64> {
        if r.content.len() > MAX_RECORD_CONTENT_BYTES {
            anyhow::bail!(
                "clipboard record exceeds the {} MiB content limit",
                MAX_RECORD_CONTENT_BYTES / (1024 * 1024)
            );
        }
        let index = SearchIndex::new(&r.content);
        let mut connection = self.connection()?;
        let c = connection.transaction()?;
        c.execute(
            "INSERT INTO clipboard_history (content,mime_type,is_across_devices,
             source_device_id,source_device_name,source_device_type,created_at_ms,is_favorite)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                r.content,
                r.mime_type,
                r.is_across_devices as i32,
                r.source_device_id,
                r.source_device_name,
                r.source_device_type,
                r.created_at_ms,
                r.is_favorite as i32
            ],
        )?;
        let id = c.last_insert_rowid();
        index.save(&c, id)?;
        c.commit()?;
        Ok(id)
    }

    pub fn get_history(&self, limit: usize) -> anyhow::Result<Vec<ClipboardRecord>> {
        self.history_page(0, limit, i64::MIN)
    }

    /// 按时间和主键稳定降序。偏移从零开始，截止时间为 Unix 毫秒，传入 i64::MIN 可禁用时间过滤。
    pub(crate) fn history_page(&self, offset: usize, limit: usize, cutoff_ms: i64) -> anyhow::Result<Vec<ClipboardRecord>> {
        self.read_history(offset, limit, cutoff_ms, true)
    }

    /// 只读用于筛选、排序的字段。正文留空，由调用方对选中的记录调用 fill_history_content。
    pub(crate) fn history_headers(&self, offset: usize, limit: usize, cutoff_ms: i64) -> anyhow::Result<Vec<ClipboardRecord>> {
        self.read_history(offset, limit, cutoff_ms, false)
    }

    fn read_history(&self, offset: usize, limit: usize, cutoff_ms: i64, include_content: bool) -> anyhow::Result<Vec<ClipboardRecord>> {
        let c = self.connection()?;
        let mut stmt = c.prepare(
            "SELECT id,CASE WHEN ?5 THEN content ELSE '' END,mime_type,is_across_devices,source_device_id,
                    source_device_name,source_device_type,created_at_ms,is_favorite
             FROM clipboard_history
             WHERE octet_length(content) <= ?2
               AND (is_favorite != 0 OR created_at_ms >= ?4)
             ORDER BY created_at_ms DESC, id DESC LIMIT ?1 OFFSET ?3",
        )?;
        let rows = stmt.query_map(
            params![limit as i64, MAX_RECORD_CONTENT_BYTES as i64, i64::try_from(offset)?, cutoff_ms, include_content],
            |row| {
                Ok(ClipboardRecord {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    mime_type: row.get(2)?,
                    is_across_devices: row.get::<_, i32>(3)? != 0,
                    source_device_id: row.get(4)?,
                    source_device_name: row.get(5)?,
                    source_device_type: row.get(6)?,
                    created_at_ms: row.get(7)?,
                    is_favorite: row.get::<_, i32>(8)? != 0,
                })
            },
        )?;
        let records: Result<Vec<_>, _> = rows.collect();
        Ok(records?)
    }

    /// 以主键补齐选中页，避免并发插入导致正文与来源错配。记录被删除时交由订阅者重读。
    pub(crate) fn fill_history_content(&self, records: &mut [ClipboardRecord]) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let c = self.connection()?;
        let mut stmt = c.prepare_cached(
            "SELECT ids.key, h.id, h.content FROM json_each(?1) AS ids
             CROSS JOIN clipboard_history AS h ON h.id = ids.value
             WHERE octet_length(h.content) <= ?2"
        )?;
        let ids = records.iter().map(|record| record.id).collect::<Vec<_>>();
        let mut rows = stmt.query(params![serde_json::to_string(&ids)?, MAX_RECORD_CONTENT_BYTES as i64])?;
        let mut filled = 0;
        while let Some(row) = rows.next()? {
            let record = &mut records[usize::try_from(row.get::<_, i64>(0)?)?];
            anyhow::ensure!(row.get::<_, i64>(1)? == record.id, "剪贴板历史已变化");
            record.content = row.get(2)?;
            filled += 1;
        }
        anyhow::ensure!(filled == records.len(), "剪贴板历史已变化");
        Ok(())
    }

    pub fn delete_record(&self, id: i64) -> anyhow::Result<()> {
        self.connection()?
            .execute("DELETE FROM clipboard_history WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn toggle_favorite(&self, id: i64) -> anyhow::Result<bool> {
        let c = self.connection()?;
        c.execute(
            "UPDATE clipboard_history SET is_favorite = 1 - is_favorite WHERE id=?1",
            params![id],
        )?;
        let fav: i32 = c.query_row(
            "SELECT is_favorite FROM clipboard_history WHERE id=?1",
            params![id],
            |r| r.get(0),
        )?;
        Ok(fav != 0)
    }

    pub fn clear_history(&self) -> anyhow::Result<usize> {
        Ok(self
            .connection()?
            .execute("DELETE FROM clipboard_history WHERE is_favorite=0", [])?)
    }

    pub fn clear_all_history(&self) -> anyhow::Result<usize> {
        Ok(self
            .connection()?
            .execute("DELETE FROM clipboard_history", [])?)
    }

    pub fn clean_expired(&self, ttl_sec: i64) -> anyhow::Result<usize> {
        let cutoff = chrono::Utc::now().timestamp_millis() - ttl_sec * 1000;
        Ok(self.connection()?.execute(
            "DELETE FROM clipboard_history WHERE created_at_ms < ?1 AND is_favorite=0",
            params![cutoff],
        )?)
    }


    pub fn set_kv(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.connection()?.execute(
            "INSERT INTO kv_store (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> anyhow::Result<Option<String>> {
        let c = self.connection()?;
        let mut stmt = c.prepare("SELECT value FROM kv_store WHERE key=?1")?;
        match stmt.query_row(params![key], |row| row.get::<_, String>(0)) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn delete_kv(&self, key: &str) -> anyhow::Result<()> {
        self.connection()?
            .execute("DELETE FROM kv_store WHERE key=?1", params![key])?;
        Ok(())
    }

    /// 主动释放 SQLite 连接持有的非必要页缓存内存；锁不可用或释放失败时静默跳过。
    pub fn shrink_memory(&self) {
        if let Ok(conn) = self.connection() {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }
}

#[cfg(test)]
mod poison_tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn pages_keep_favorites_and_order_equal_timestamps_by_id() {
        let db = Database {
            conn: CriticalMutex::new(Connection::open_in_memory().unwrap(), "SQLite 数据库连接"),
        };
        db.init().unwrap();
        for (created_at_ms, is_favorite) in [(10, false), (11, true), (20, false), (20, false)] {
            db.add_record(&ClipboardRecord {
                id: 0, content: "fixture".into(), mime_type: "text/plain".into(),
                is_across_devices: false, source_device_id: None, source_device_name: None,
                source_device_type: None, created_at_ms, is_favorite,
            }).unwrap();
        }
        let ids = |offset| db.history_page(offset, 2, 20).unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(0), [4, 3]);
        assert_eq!(ids(2), [2]);
        let mut headers = db.history_headers(1, 2, 20).unwrap();
        assert!(headers.iter().all(|record| record.content.is_empty()));
        assert_eq!(headers.iter().map(|r| r.id).collect::<Vec<_>>(), [3, 2]);
        db.fill_history_content(&mut headers).unwrap();
        assert!(headers.iter().all(|record| record.content == "fixture"));
        assert_eq!(db.get_history(4).unwrap().len(), 4);
    }

    #[test]
    fn poisoned_database_connection_rejects_read_and_write() {
        let db = Database {
            conn: CriticalMutex::new(Connection::open_in_memory().unwrap(), "SQLite 数据库连接"),
        };
        db.init().unwrap();
        db.set_kv("fixture-key", "old").unwrap();
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut conn = db.connection().unwrap();
            let transaction = conn.transaction().unwrap();
            transaction.execute("UPDATE kv_store SET value='partial'", []).unwrap();
            panic!("模拟持久事务中断");
        })).is_err());
        assert!(db.get_kv("fixture-key").is_err());
        assert!(db.set_kv("fixture-key", "new").is_err());
        assert!(db.conn.is_poisoned());
    }

    #[test]
    fn shrink_memory_preserves_persisted_records_and_kv() {
        let dir = std::env::temp_dir().join(format!("storage-shrink-{}", uuid::Uuid::new_v4()));
        let db = Database::open(&dir.join("clipboard.db")).unwrap();
        db.set_kv("k1", "v1").unwrap();
        db.add_record(&ClipboardRecord {
            id: 0,
            content: "shrink fixture".into(),
            mime_type: "text/plain".into(),
            is_across_devices: false,
            source_device_id: None,
            source_device_name: None,
            source_device_type: None,
            created_at_ms: 100,
            is_favorite: false,
        })
        .unwrap();
        db.shrink_memory();
        assert_eq!(db.get_kv("k1").unwrap().as_deref(), Some("v1"));
        assert_eq!(db.get_history(10).unwrap().len(), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
}

