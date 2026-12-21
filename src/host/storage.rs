//! SQLite 本地存储

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Mutex};

const DATABASE_SCHEMA_VERSION: i64 = 1;

/// Clipboard records are exchanged through JSON/FFI and retained briefly in
/// the pending event queue. Keep one unusually large text selection from
/// multiplying across the database read, queue, and Dart JSON decode.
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
    conn: Mutex<Connection>,
}

impl Database {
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
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.init()?;
        Ok(db)
    }

    fn init(&self) -> anyhow::Result<()> {
        let mut connection = self.conn.lock().unwrap();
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
        let c = self.conn.lock().unwrap();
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
        Ok(c.last_insert_rowid())
    }

    pub fn get_history(&self, limit: usize) -> anyhow::Result<Vec<ClipboardRecord>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT id,content,mime_type,is_across_devices,source_device_id,
                    source_device_name,source_device_type,created_at_ms,is_favorite
             FROM clipboard_history
             WHERE length(CAST(content AS BLOB)) <= ?2
             ORDER BY created_at_ms DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(
            params![limit as i64, MAX_RECORD_CONTENT_BYTES as i64],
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

    pub fn delete_record(&self, id: i64) -> anyhow::Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM clipboard_history WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn toggle_favorite(&self, id: i64) -> anyhow::Result<bool> {
        let c = self.conn.lock().unwrap();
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
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM clipboard_history WHERE is_favorite=0", [])?)
    }

    pub fn clear_all_history(&self) -> anyhow::Result<usize> {
        Ok(self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM clipboard_history", [])?)
    }

    pub fn clean_expired(&self, ttl_sec: i64) -> anyhow::Result<usize> {
        let cutoff = chrono::Utc::now().timestamp_millis() - ttl_sec * 1000;
        Ok(self.conn.lock().unwrap().execute(
            "DELETE FROM clipboard_history WHERE created_at_ms < ?1 AND is_favorite=0",
            params![cutoff],
        )?)
    }


    pub fn set_kv(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO kv_store (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> anyhow::Result<Option<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT value FROM kv_store WHERE key=?1")?;
        match stmt.query_row(params![key], |row| row.get::<_, String>(0)) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn delete_kv(&self, key: &str) -> anyhow::Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM kv_store WHERE key=?1", params![key])?;
        Ok(())
    }
}

