//! 远程文件索引的按需 SQLite 持久化与查询存储。
//!
//! 每个对端设备独占 `<cache_dir>/index_<canonical_id>.db`，空载时不常驻连接也不把全量目录树
//! 载入内存；所有目录浏览、分类过滤、搜索及增删改查均直接按需打开并立即释放连接。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, Transaction, params};

use super::{
    RemoteFileCategory, RemoteFileEngineKind, RemoteFileEntry, RemoteFileService,
    RemoteStoragePathInfo, canonical_peer_key, unix_ms_i64, windows_filetime_to_unix_secs,
};

const SELECT_ENTRY_COLUMNS: &str = "path, id, name, parent_path, is_dir, size, modified_at, mime_type, category, source_engine, mirror_resource_url, local_cache_path";
const UPSERT_ENTRY_SQL: &str = "INSERT OR REPLACE INTO entries \
    (path, id, name, parent_path, is_dir, size, modified_at, mime_type, category, source_engine, mirror_resource_url, local_cache_path) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)";
const INSERT_ANCESTOR_SQL: &str = "INSERT OR IGNORE INTO entries \
    (path, id, name, parent_path, is_dir, size, modified_at, mime_type, category, source_engine, mirror_resource_url, local_cache_path) \
    VALUES (?1, ?1, ?2, ?3, 1, 0, ?4, 'inode/directory', 0, 'milink_distributed_rpc', NULL, NULL)";

fn encode_engine(engine: RemoteFileEngineKind) -> &'static str {
    match engine {
        RemoteFileEngineKind::MiDfsSmb => "mi_dfs_smb",
        RemoteFileEngineKind::MilinkDistributedRpc => "milink_distributed_rpc",
        RemoteFileEngineKind::MirrorContentResolver => "mirror_content_resolver",
        RemoteFileEngineKind::MirrorResourceApi => "mirror_resource_api",
        RemoteFileEngineKind::AdbFallback => "adb_fallback",
    }
}

fn decode_engine(raw: &str) -> RemoteFileEngineKind {
    match raw {
        "mi_dfs_smb" => RemoteFileEngineKind::MiDfsSmb,
        "mirror_content_resolver" => RemoteFileEngineKind::MirrorContentResolver,
        "mirror_resource_api" => RemoteFileEngineKind::MirrorResourceApi,
        "adb_fallback" => RemoteFileEngineKind::AdbFallback,
        _ => RemoteFileEngineKind::MilinkDistributedRpc,
    }
}

fn protect_private_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entries (
            path TEXT PRIMARY KEY NOT NULL,
            id TEXT NOT NULL,
            name TEXT NOT NULL,
            parent_path TEXT NOT NULL,
            is_dir INTEGER NOT NULL,
            size INTEGER NOT NULL,
            modified_at INTEGER NOT NULL,
            mime_type TEXT NOT NULL,
            category INTEGER NOT NULL,
            source_engine TEXT NOT NULL,
            mirror_resource_url TEXT,
            local_cache_path TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_entries_parent
            ON entries(parent_path, is_dir DESC, modified_at DESC);
        CREATE INDEX IF NOT EXISTS idx_entries_category
            ON entries(category, is_dir, modified_at DESC);",
    )?;
    Ok(())
}

fn open_rw_at(path: &Path, use_wal: bool) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    protect_private_file(path);
    let journal = if use_wal { "WAL" } else { "DELETE" };
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = {journal};
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -256;"
    ))?;
    init_schema(&conn)?;
    Ok(conn)
}

fn open_ro_at(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA cache_size = -256;")?;
    Ok(conn)
}

fn remove_sqlite_files(base: &Path) {
    let _ = std::fs::remove_file(base);
    if let Some(name) = base.file_name().and_then(|s| s.to_str()) {
        let _ = std::fs::remove_file(base.with_file_name(format!("{name}-wal")));
        let _ = std::fs::remove_file(base.with_file_name(format!("{name}-shm")));
    }
}

/// 生成严格匹配 `dir/` 前缀的字典序开区间 `(start, end)`，避免 `LIKE` 通配符误匹配。
fn subtree_bounds(dir_path: &str) -> (String, String) {
    // ASCII `'/'` 为 0x2F，`'0'` 为 0x30；开区间仅覆盖 `dir_path/` 下的后代路径。
    (format!("{dir_path}/"), format!("{dir_path}0"))
}

fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteFileEntry> {
    let size: i64 = row.get(5)?;
    let category_code: i32 = row.get(8)?;
    let source_engine: String = row.get(9)?;
    Ok(RemoteFileEntry {
        path: row.get(0)?,
        id: row.get(1)?,
        name: row.get(2)?,
        parent_path: row.get(3)?,
        is_dir: row.get::<_, i64>(4)? != 0,
        size: size.max(0) as u64,
        modified_at: row.get(6)?,
        mime_type: row.get(7)?,
        category: RemoteFileCategory::from_type_code(category_code),
        source_engine: decode_engine(&source_engine),
        mirror_resource_url: row.get(10)?,
        local_cache_path: row.get(11)?,
    })
}

fn count_entries_in_conn(conn: &Connection) -> Result<usize> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))?;
    Ok(count.max(0) as usize)
}

fn ensure_ancestor_dirs_in_tx(
    tx: &Transaction<'_>,
    ensured_cache: &mut HashSet<String>,
    dir_path: &str,
    modified_at: i64,
) -> Result<()> {
    let mut cur = RemoteFileService::normalize_remote_path(dir_path);
    while cur.starts_with("/sdcard") && cur != "/sdcard" {
        if !ensured_cache.insert(cur.clone()) {
            break;
        }
        let parent = RemoteFileService::parent_remote_path(&cur);
        let name = Path::new(&cur)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("folder");
        tx.execute(INSERT_ANCESTOR_SQL, params![cur, name, parent, modified_at])?;
        cur = parent;
    }
    Ok(())
}

fn upsert_entries_in_conn(
    conn: &mut Connection,
    entries: impl IntoIterator<Item = RemoteFileEntry>,
    ensure_ancestors: bool,
) -> Result<usize> {
    let tx = conn.transaction()?;
    let mut ensured_cache = HashSet::new();
    {
        let mut stmt = tx.prepare_cached(UPSERT_ENTRY_SQL)?;
        for entry in entries {
            if ensure_ancestors {
                ensure_ancestor_dirs_in_tx(
                    &tx,
                    &mut ensured_cache,
                    &entry.parent_path,
                    entry.modified_at,
                )?;
            }
            stmt.execute(params![
                entry.path,
                entry.id,
                entry.name,
                entry.parent_path,
                i64::from(entry.is_dir),
                entry.size as i64,
                entry.modified_at,
                entry.mime_type,
                entry.category.type_code(),
                encode_engine(entry.source_engine),
                entry.mirror_resource_url,
                entry.local_cache_path,
            ])?;
        }
    }
    tx.commit()?;
    count_entries_in_conn(conn)
}

fn stream_mediastore_into_conn(media_db_path: &Path, target: &mut Connection) -> Result<(usize, usize)> {
    let src = open_ro_at(media_db_path)?;
    let mut src_stmt = src
        .prepare(
            "SELECT _id, _data, _display_name, _size, mime_type, date_modified, media_type, format \
             FROM files WHERE _data IS NOT NULL LIMIT 50000",
        )
        .or_else(|_| {
            src.prepare(
                "SELECT _id, _data, _display_name, _size, mime_type, date_modified, 0, 0 \
                 FROM files WHERE _data IS NOT NULL LIMIT 50000",
            )
        })?;

    let mut rows = src_stmt.query([])?;
    let tx = target.transaction()?;
    let mut ensured_cache = HashSet::new();
    let mut ingested = 0usize;
    {
        let mut upsert_stmt = tx.prepare_cached(UPSERT_ENTRY_SQL)?;
        while let Some(row) = rows.next()? {
            let id_num: i64 = row.get(0).unwrap_or(0);
            let raw_path: String = row.get(1).unwrap_or_default();
            if raw_path.is_empty() {
                continue;
            }
            let norm_path = RemoteFileService::normalize_remote_path(&raw_path);
            if !norm_path.starts_with("/sdcard/") {
                continue;
            }
            let display_name: Option<String> = row.get(2).ok();
            let name = display_name
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if name.is_empty() || name.starts_with(".trashed") || name.starts_with(".pending") {
                continue;
            }
            let size: i64 = row.get(3).unwrap_or(0);
            let mime_type: String = row
                .get::<_, Option<String>>(4)
                .ok()
                .flatten()
                .unwrap_or_default();
            let date_modified: i64 = row.get(5).unwrap_or(0);
            let media_type: i32 = row.get(6).unwrap_or(0);
            let format_code: i32 = row.get(7).unwrap_or(0);
            // MTP format 0x3001 (12289) 表示目录。
            let is_dir =
                format_code == 12289 || (size == 0 && mime_type.is_empty() && !name.contains('.'));
            let category = match media_type {
                1 => RemoteFileCategory::Image,
                2 => RemoteFileCategory::Audio,
                3 => RemoteFileCategory::Video,
                6 => RemoteFileCategory::Document,
                _ => RemoteFileCategory::infer_from_path_or_mime(&norm_path, &mime_type),
            };
            let parent_path = RemoteFileService::parent_remote_path(&norm_path);
            let modified_at = windows_filetime_to_unix_secs(date_modified);

            ensure_ancestor_dirs_in_tx(&tx, &mut ensured_cache, &parent_path, modified_at)?;
            upsert_stmt.execute(params![
                norm_path,
                id_num.to_string(),
                name,
                parent_path,
                i64::from(is_dir),
                size.max(0),
                modified_at,
                mime_type,
                category.type_code(),
                encode_engine(RemoteFileEngineKind::MilinkDistributedRpc),
                Option::<&str>::None,
                Option::<&str>::None,
            ])?;
            ingested += 1;
        }
    }
    tx.commit()?;
    let total = count_entries_in_conn(target)?;
    Ok((ingested, total))
}

impl RemoteFileService {
    pub(super) fn index_db_path(&self, norm_id: &str) -> PathBuf {
        self.cache_dir.join(format!("index_{norm_id}.db"))
    }

    pub(super) fn legacy_index_json_path(&self, norm_id: &str) -> PathBuf {
        self.cache_dir.join(format!("index_{norm_id}.json"))
    }

    pub(super) fn mediastore_db_path(&self, norm_id: &str) -> PathBuf {
        self.cache_dir.join(format!("mediastore_{norm_id}.db"))
    }

    fn update_indexed_file_count(&self, norm_id: &str, total: usize) {
        let Ok(mut session) = self.session.write() else {
            return;
        };
        if let Some(ctx) = session.devices.get_mut(norm_id) {
            ctx.state.indexed_file_count = total;
            ctx.state.updated_at_ms = unix_ms_i64();
        }
    }

    fn load_storage_info_if_empty(&self, norm_id: &str) {
        let storage_path = self.cache_dir.join(format!("storage_{norm_id}.json"));
        let Ok(bytes) = std::fs::read(&storage_path) else {
            return;
        };
        let Ok(paths) = serde_json::from_slice::<Vec<RemoteStoragePathInfo>>(&bytes) else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        if let Ok(mut session) = self.session.write() {
            if let Some(ctx) = session.devices.get_mut(norm_id) {
                if ctx.state.storage_info.is_empty() {
                    ctx.state.storage_info = paths;
                }
            }
        }
    }

    /// 仅加载轻量存储卷信息和磁盘索引存在性/条数，不在 `register_peer` 时解析全量索引。
    pub(super) fn load_disk_metadata_only(&self, raw_device_id: &str) {
        let Ok(_cache) = self.cache_lock.lock() else {
            return;
        };
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return;
        }
        self.load_storage_info_if_empty(&norm_id);

        let db_path = self.index_db_path(&norm_id);
        if db_path.is_file() {
            if let Ok(conn) = open_ro_at(&db_path) {
                if let Ok(count) = count_entries_in_conn(&conn) {
                    if let Ok(mut session) = self.session.write() {
                        if let Some(ctx) = session.devices.get_mut(&norm_id) {
                            ctx.state.indexed_file_count = count;
                        }
                    }
                    return;
                }
            }
        }

        let legacy_json = self.legacy_index_json_path(&norm_id);
        let has_legacy_json = std::fs::metadata(&legacy_json)
            .is_ok_and(|meta| meta.is_file() && meta.len() > 2);
        let media_db = self.mediastore_db_path(&norm_id);
        let has_media_db =
            std::fs::metadata(&media_db).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
        if has_legacy_json || has_media_db {
            if let Ok(mut session) = self.session.write() {
                if let Some(ctx) = session.devices.get_mut(&norm_id) {
                    ctx.state.indexed_file_count = ctx.state.indexed_file_count.max(1);
                }
            }
        }
    }

    /// 调用方须持有 `self.cache_lock`。返回当前设备是否拥有可用的 SQLite 索引文件；
    /// 没有任何磁盘缓存时不会创建空数据库。
    fn ensure_index_ready_locked(&self, norm_id: &str) -> bool {
        self.load_storage_info_if_empty(norm_id);
        let db_path = self.index_db_path(norm_id);
        if db_path.is_file() {
            return true;
        }

        let legacy_json = self.legacy_index_json_path(norm_id);
        if let Ok(bytes) = std::fs::read(&legacy_json) {
            if let Ok(entries) = serde_json::from_slice::<Vec<RemoteFileEntry>>(&bytes) {
                let tmp_path = self
                    .cache_dir
                    .join(format!("index_{norm_id}.{}.tmp.db", uuid::Uuid::new_v4()));
                let migrated = (|| -> Result<usize> {
                    let mut conn = open_rw_at(&tmp_path, false)?;
                    let total = upsert_entries_in_conn(&mut conn, entries, false)?;
                    drop(conn);
                    protect_private_file(&tmp_path);
                    std::fs::rename(&tmp_path, &db_path)?;
                    Ok(total)
                })();
                match migrated {
                    Ok(total) => {
                        let _ = std::fs::remove_file(&legacy_json);
                        self.update_indexed_file_count(norm_id, total);
                        return true;
                    }
                    Err(err) => {
                        remove_sqlite_files(&tmp_path);
                        tracing::warn!(%norm_id, %err, "迁移旧版远程文件 JSON 索引到 SQLite 失败");
                    }
                }
            }
        }

        let media_db = self.mediastore_db_path(norm_id);
        if std::fs::metadata(&media_db).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            if let Ok((_, total)) = self.ingest_sqlite_media_db_from_path_locked(norm_id, &media_db)
            {
                let _ = total;
                return true;
            }
        }
        false
    }

    pub(super) fn ensure_index_ready(&self, raw_device_id: &str) -> bool {
        let Ok(_cache) = self.cache_lock.lock() else {
            return false;
        };
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return false;
        }
        self.ensure_index_ready_locked(&norm_id)
    }

    /// 调用方须持有 `self.cache_lock`。流式把 MediaStore SQLite 导入 `index_<norm_id>.db` 并删除遗留 JSON 快照。
    pub(super) fn ingest_sqlite_media_db_from_path_locked(
        &self,
        norm_id: &str,
        media_db_path: &Path,
    ) -> Result<(usize, usize)> {
        let db_path = self.index_db_path(norm_id);
        let (ingested, total) = if db_path.is_file() {
            let mut conn = open_rw_at(&db_path, true)?;
            stream_mediastore_into_conn(media_db_path, &mut conn)?
        } else {
            let tmp_path = self
                .cache_dir
                .join(format!("index_{norm_id}.{}.tmp.db", uuid::Uuid::new_v4()));
            let result = (|| -> Result<(usize, usize)> {
                let mut conn = open_rw_at(&tmp_path, false)?;
                let counts = stream_mediastore_into_conn(media_db_path, &mut conn)?;
                drop(conn);
                protect_private_file(&tmp_path);
                std::fs::rename(&tmp_path, &db_path)?;
                Ok(counts)
            })();
            if result.is_err() {
                remove_sqlite_files(&tmp_path);
            }
            result?
        };
        let _ = std::fs::remove_file(self.legacy_index_json_path(norm_id));
        self.update_indexed_file_count(norm_id, total);
        Ok((ingested, total))
    }

    pub(super) fn upsert_entries(
        &self,
        raw_device_id: &str,
        entries: impl IntoIterator<Item = RemoteFileEntry>,
        ensure_ancestors: bool,
    ) -> Result<usize> {
        let _cache = self.cache_lock.lock()?;
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return Ok(0);
        }
        let _ = self.ensure_index_ready_locked(&norm_id);
        let mut conn = open_rw_at(&self.index_db_path(&norm_id), true)?;
        let total = upsert_entries_in_conn(&mut conn, entries, ensure_ancestors)?;
        drop(conn);
        self.update_indexed_file_count(&norm_id, total);
        Ok(total)
    }

    pub(super) fn apply_media_changes(
        &self,
        raw_device_id: &str,
        removals: &[String],
        additions: Vec<RemoteFileEntry>,
    ) -> Result<usize> {
        let _cache = self.cache_lock.lock()?;
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || (removals.is_empty() && additions.is_empty()) {
            return Ok(0);
        }
        let has_ready = self.ensure_index_ready_locked(&norm_id);
        if !has_ready && additions.is_empty() {
            return Ok(0);
        }
        let mut conn = open_rw_at(&self.index_db_path(&norm_id), true)?;
        let mut changed = 0usize;
        let total = {
            let tx = conn.transaction()?;
            for path in removals {
                changed += tx.execute("DELETE FROM entries WHERE path = ?1", params![path])?;
            }
            let mut ensured_cache = HashSet::new();
            {
                let mut stmt = tx.prepare_cached(UPSERT_ENTRY_SQL)?;
                for entry in additions {
                    ensure_ancestor_dirs_in_tx(
                        &tx,
                        &mut ensured_cache,
                        &entry.parent_path,
                        entry.modified_at,
                    )?;
                    stmt.execute(params![
                        entry.path,
                        entry.id,
                        entry.name,
                        entry.parent_path,
                        i64::from(entry.is_dir),
                        entry.size as i64,
                        entry.modified_at,
                        entry.mime_type,
                        entry.category.type_code(),
                        encode_engine(entry.source_engine),
                        entry.mirror_resource_url,
                        entry.local_cache_path,
                    ])?;
                    changed += 1;
                }
            }
            tx.commit()?;
            count_entries_in_conn(&conn)?
        };
        drop(conn);
        self.update_indexed_file_count(&norm_id, total);
        Ok(changed)
    }

    pub(super) fn query_directory_entries(
        &self,
        raw_device_id: &str,
        norm_dir: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || !self.ensure_index_ready(&norm_id) {
            return Ok(Vec::new());
        }
        let conn = open_ro_at(&self.index_db_path(&norm_id))?;
        let sql = format!("SELECT {SELECT_ENTRY_COLUMNS} FROM entries WHERE parent_path = ?1");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![norm_dir], row_to_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    pub(super) fn query_category_entries(
        &self,
        raw_device_id: &str,
        category: RemoteFileCategory,
        limit: usize,
    ) -> Result<(Vec<RemoteFileEntry>, bool)> {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || !self.ensure_index_ready(&norm_id) {
            return Ok((Vec::new(), false));
        }
        let conn = open_ro_at(&self.index_db_path(&norm_id))?;
        let has_any: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM entries LIMIT 1)", [], |row| {
                row.get(0)
            })
            .unwrap_or(false);
        if !has_any || limit == 0 {
            return Ok((Vec::new(), has_any));
        }
        let mut entries = Vec::new();
        if category == RemoteFileCategory::All {
            let sql = format!(
                "SELECT {SELECT_ENTRY_COLUMNS} FROM entries \
                 WHERE is_dir = 0 ORDER BY modified_at DESC LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![limit as i64], row_to_entry)?;
            for row in rows {
                entries.push(row?);
            }
        } else {
            let sql = format!(
                "SELECT {SELECT_ENTRY_COLUMNS} FROM entries \
                 WHERE is_dir = 0 AND category = ?1 ORDER BY modified_at DESC LIMIT ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows =
                stmt.query_map(params![category.type_code(), limit as i64], row_to_entry)?;
            for row in rows {
                entries.push(row?);
            }
        }
        Ok((entries, true))
    }

    pub(super) fn query_search_entries(
        &self,
        raw_device_id: &str,
        query_lower: &str,
        limit: usize,
    ) -> Result<Vec<RemoteFileEntry>> {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || query_lower.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if !self.ensure_index_ready(&norm_id) {
            return Ok(Vec::new());
        }
        let conn = open_ro_at(&self.index_db_path(&norm_id))?;
        let sql = format!(
            "SELECT {SELECT_ENTRY_COLUMNS} FROM entries ORDER BY is_dir DESC, modified_at DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let entry = row_to_entry(row)?;
            if entry.name.to_lowercase().contains(query_lower)
                || entry.path.to_lowercase().contains(query_lower)
            {
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub(super) fn get_indexed_entry(
        &self,
        raw_device_id: &str,
        norm_path: &str,
    ) -> Result<Option<RemoteFileEntry>> {
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || !self.ensure_index_ready(&norm_id) {
            return Ok(None);
        }
        let conn = open_ro_at(&self.index_db_path(&norm_id))?;
        let sql = format!("SELECT {SELECT_ENTRY_COLUMNS} FROM entries WHERE path = ?1");
        match conn.query_row(&sql, params![norm_path], row_to_entry) {
            Ok(entry) => Ok(Some(entry)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub(super) fn delete_indexed_entry_or_subtree(
        &self,
        raw_device_id: &str,
        norm_path: &str,
        is_dir: bool,
    ) -> Result<usize> {
        let _cache = self.cache_lock.lock()?;
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || !self.ensure_index_ready_locked(&norm_id) {
            return Ok(0);
        }
        let mut conn = open_rw_at(&self.index_db_path(&norm_id), true)?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM entries WHERE path = ?1", params![norm_path])?;
        if is_dir {
            let (start, end) = subtree_bounds(norm_path);
            tx.execute(
                "DELETE FROM entries WHERE path >= ?1 AND path < ?2",
                params![start, end],
            )?;
        }
        tx.commit()?;
        let total = count_entries_in_conn(&conn)?;
        drop(conn);
        self.update_indexed_file_count(&norm_id, total);
        Ok(total)
    }

    pub(super) fn rename_indexed_entry_or_subtree(
        &self,
        raw_device_id: &str,
        src: &str,
        dst: &str,
        mount: Option<&str>,
    ) -> Result<usize> {
        let _cache = self.cache_lock.lock()?;
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() || !self.ensure_index_ready_locked(&norm_id) {
            return Ok(0);
        }
        let mut conn = open_rw_at(&self.index_db_path(&norm_id), true)?;
        let (start, end) = subtree_bounds(src);
        let tx = conn.transaction()?;
        let mut entries = Vec::new();
        {
            let sql = format!(
                "SELECT {SELECT_ENTRY_COLUMNS} FROM entries \
                 WHERE path = ?1 OR (path >= ?2 AND path < ?3)"
            );
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map(params![src, start, end], row_to_entry)?;
            for row in rows {
                entries.push(row?);
            }
        }
        tx.execute(
            "DELETE FROM entries WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            params![src, start, end],
        )?;
        let mut ensured_cache = HashSet::new();
        {
            let mut stmt = tx.prepare_cached(UPSERT_ENTRY_SQL)?;
            for mut entry in entries {
                super::rename::relocate(&mut entry, src, dst, mount);
                ensure_ancestor_dirs_in_tx(
                    &tx,
                    &mut ensured_cache,
                    &entry.parent_path,
                    entry.modified_at,
                )?;
                stmt.execute(params![
                    entry.path,
                    entry.id,
                    entry.name,
                    entry.parent_path,
                    i64::from(entry.is_dir),
                    entry.size as i64,
                    entry.modified_at,
                    entry.mime_type,
                    entry.category.type_code(),
                    encode_engine(entry.source_engine),
                    entry.mirror_resource_url,
                    entry.local_cache_path,
                ])?;
            }
        }
        tx.commit()?;
        let total = count_entries_in_conn(&conn)?;
        drop(conn);
        self.update_indexed_file_count(&norm_id, total);
        Ok(total)
    }

    #[cfg(test)]
    pub(super) fn count_disk_entries(&self, raw_device_id: &str) -> usize {
        let norm_id = canonical_peer_key(raw_device_id);
        let db_path = self.index_db_path(&norm_id);
        if norm_id.is_empty() || !db_path.is_file() {
            return 0;
        }
        open_ro_at(&db_path)
            .and_then(|conn| count_entries_in_conn(&conn))
            .unwrap_or(0)
    }
}
