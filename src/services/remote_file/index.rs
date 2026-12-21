//! 文件索引、MediaStore 数据导入与缓存持久化。

use super::*;

impl RemoteFileService {
    /// 解析 `MediaTools.cursor2Json` 推送的 JSON 数组并合成目录树与文件索引。
    pub fn ingest_type_db_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let arr: Vec<Value> = serde_json::from_str(json_text.trim())?;
        let mut count = 0usize;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();

        for item in arr {
            let Some(raw_path) = item.get("_data").and_then(Value::as_str) else {
                continue;
            };
            let norm_path = Self::normalize_remote_path(raw_path);
            let name = item
                .get("_display_name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let size = item.get("_size").and_then(Value::as_u64).unwrap_or(0);
            let raw_mtime = item
                .get("date_modified")
                .or_else(|| item.get("date_added"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let modified_at = windows_filetime_to_unix_secs(raw_mtime);
            let mime_type = item
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_dir = item
                .get("is_directory")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let id = item
                .get("_id")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| norm_path.clone());
            let category = RemoteFileCategory::infer_from_path_or_mime(&norm_path, &mime_type);
            let parent_path = Self::parent_remote_path(&norm_path);

            Self::ensure_ancestor_dirs(tree, &parent_path, modified_at);
            tree.insert(
                norm_path.clone(),
                RemoteFileEntry {
                    id,
                    name,
                    path: norm_path,
                    parent_path,
                    is_dir,
                    size,
                    modified_at,
                    mime_type,
                    category,
                    source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                    mirror_resource_url: None,
                    local_cache_path: None,
                },
            );
            count += 1;
        }
        let total = tree.len();
        drop(files_guard);

        let mut dev_guard = self.devices.write().unwrap();
        if let Some(state) = dev_guard.get_mut(device_id) {
            state.indexed_file_count = total;
            state.updated_at_ms = unix_ms_i64();
        }
        drop(dev_guard);
        self.persist_index_snapshot(device_id);
        Ok(count)
    }

    /// 解析 `generateDb` 推送的 Android MediaStore SQLite 数据库快照。
    pub fn ingest_sqlite_media_db(&self, device_id: &str, sqlite_bytes: &[u8]) -> Result<usize> {
        let cache = self.cache_lock.lock().unwrap();
        let cache_dir = &self.cache_dir;
        std::fs::create_dir_all(&cache_dir)?;
        let db_path = cache_dir.join(format!("mediastore_{device_id}.db"));
        crate::host::atomic_file::write(&db_path, sqlite_bytes)?;

        let conn = Connection::open(&db_path)?;
        let mut stmt = conn.prepare(
            "SELECT _id, _data, _display_name, _size, mime_type, date_modified, media_type, format \
             FROM files WHERE _data IS NOT NULL LIMIT 50000",
        ).or_else(|_| {
            conn.prepare(
                "SELECT _id, _data, _display_name, _size, mime_type, date_modified, 0, 0 \
                 FROM files WHERE _data IS NOT NULL LIMIT 50000",
            )
        })?;

        let mut rows = stmt.query([])?;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        let mut count = 0usize;

        while let Some(row) = rows.next()? {
            let id_num: i64 = row.get(0).unwrap_or(0);
            let raw_path: String = row.get(1).unwrap_or_default();
            if raw_path.is_empty() {
                continue;
            }
            let norm_path = Self::normalize_remote_path(&raw_path);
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
            // MTP format 0x3001 (12289) 表示目录
            let is_dir =
                format_code == 12289 || (size == 0 && mime_type.is_empty() && !name.contains('.'));
            let category = match media_type {
                1 => RemoteFileCategory::Image,
                2 => RemoteFileCategory::Audio,
                3 => RemoteFileCategory::Video,
                6 => RemoteFileCategory::Document,
                _ => RemoteFileCategory::infer_from_path_or_mime(&norm_path, &mime_type),
            };
            let parent_path = Self::parent_remote_path(&norm_path);
            let modified_at = windows_filetime_to_unix_secs(date_modified);

            Self::ensure_ancestor_dirs(tree, &parent_path, modified_at);
            tree.insert(
                norm_path.clone(),
                RemoteFileEntry {
                    id: id_num.to_string(),
                    name,
                    path: norm_path,
                    parent_path,
                    is_dir,
                    size: size.max(0) as u64,
                    modified_at,
                    mime_type,
                    category,
                    source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                    mirror_resource_url: None,
                    local_cache_path: None,
                },
            );
            count += 1;
        }
        let total = tree.len();
        drop(files_guard);

        let mut dev_guard = self.devices.write().unwrap();
        if let Some(state) = dev_guard.get_mut(device_id) {
            state.indexed_file_count = total;
            state.updated_at_ms = unix_ms_i64();
        }
        drop(dev_guard);
        drop(rows);
        drop(stmt);
        drop(conn);
        drop(cache);
        self.persist_index_snapshot(device_id);
        Ok(count)
    }

    pub(super) fn ensure_ancestor_dirs(
        tree: &mut BTreeMap<String, RemoteFileEntry>,
        dir_path: &str,
        modified_at: i64,
    ) {
        let mut cur = Self::normalize_remote_path(dir_path);
        while cur.starts_with("/sdcard") && cur != "/sdcard" {
            let parent = Self::parent_remote_path(&cur);
            if !tree.contains_key(&cur) {
                let name = Path::new(&cur)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("folder")
                    .to_string();
                tree.insert(
                    cur.clone(),
                    RemoteFileEntry {
                        id: cur.clone(),
                        name,
                        path: cur.clone(),
                        parent_path: parent.clone(),
                        is_dir: true,
                        size: 0,
                        modified_at,
                        mime_type: "inode/directory".to_string(),
                        category: RemoteFileCategory::All,
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
            }
            cur = parent;
        }
    }
    pub(super) fn persist_index_snapshot(&self, device_id: &str) {
        let _cache = self.cache_lock.lock().unwrap();
        let norm_id = canonical_peer_key(device_id);
        if norm_id.is_empty() {
            return;
        }
        let Some(entries): Option<Vec<RemoteFileEntry>> = self
            .indexed_files
            .read()
            .unwrap()
            .get(&norm_id)
            .map(|t| t.values().cloned().collect())
        else {
            return;
        };
        let cache_dir = &self.cache_dir;
        if std::fs::create_dir_all(&cache_dir).is_ok() {
            let path = cache_dir.join(format!("index_{norm_id}.json"));
            if let Ok(bytes) = serde_json::to_vec(&entries) {
                let _ = crate::host::atomic_file::write(&path, &bytes);
            }
        }
    }

    pub(super) fn ensure_disk_index_loaded(&self, raw_device_id: &str) {
        let _cache = self.cache_lock.lock().unwrap();
        let norm_id = canonical_peer_key(raw_device_id);
        if norm_id.is_empty() {
            return;
        }
        let cache_dir = &self.cache_dir;
        let storage_path = cache_dir.join(format!("storage_{norm_id}.json"));
        if let Ok(bytes) = std::fs::read(&storage_path) {
            if let Ok(paths) = serde_json::from_slice::<Vec<RemoteStoragePathInfo>>(&bytes) {
                if !paths.is_empty() {
                    if let Some(state) = self.devices.write().unwrap().get_mut(&norm_id) {
                        if state.storage_info.is_empty() {
                            state.storage_info = paths;
                        }
                    }
                }
            }
        }
        let already_loaded = self
            .indexed_files
            .read()
            .unwrap()
            .get(&norm_id)
            .is_some_and(|t| !t.is_empty());
        if already_loaded {
            return;
        }
        let json_path = cache_dir.join(format!("index_{norm_id}.json"));
        if let Ok(bytes) = std::fs::read(&json_path) {
            if let Ok(entries) = serde_json::from_slice::<Vec<RemoteFileEntry>>(&bytes) {
                if !entries.is_empty() {
                    let mut guard = self.indexed_files.write().unwrap();
                    let tree = guard.entry(norm_id.clone()).or_default();
                    for e in entries {
                        tree.insert(e.path.clone(), e);
                    }
                    let total = tree.len();
                    drop(guard);
                    if let Some(state) = self.devices.write().unwrap().get_mut(&norm_id) {
                        state.indexed_file_count = total;
                    }
                    return;
                }
            }
        }
        let db_path = cache_dir.join(format!("mediastore_{norm_id}.db"));
        if let Ok(sqlite_bytes) = std::fs::read(&db_path) {
            if !sqlite_bytes.is_empty() {
                let _ = self.ingest_sqlite_media_db(&norm_id, &sqlite_bytes);
            }
        }
    }

    pub fn ingest_search_result_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let val: Value = serde_json::from_str(json_text.trim())?;
        let list = val
            .get("data")
            .or_else(|| val.get("fileList"))
            .or_else(|| val.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| val.as_array().cloned())
            .unwrap_or_default();
        let mut results = Vec::new();
        for item in list {
            let Some(raw_path) = item
                .get("path")
                .or_else(|| item.get("_data"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let norm_path = Self::normalize_remote_path(raw_path);
            let name = item
                .get("name")
                .or_else(|| item.get("_display_name"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let size = item
                .get("size")
                .or_else(|| item.get("_size"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let is_dir = item.get("isDir").and_then(Value::as_bool).unwrap_or(false);
            let modified_at = windows_filetime_to_unix_secs(
                item.get("modifyTime")
                    .or_else(|| item.get("date_modified"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            let category = RemoteFileCategory::infer_from_path_or_mime(&norm_path, "");
            results.push(RemoteFileEntry {
                id: norm_path.clone(),
                name,
                parent_path: Self::parent_remote_path(&norm_path),
                path: norm_path,
                is_dir,
                size,
                modified_at,
                mime_type: String::new(),
                category,
                source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                mirror_resource_url: None,
                local_cache_path: None,
            });
        }
        let count = results.len();
        self.search_results
            .write()
            .unwrap()
            .insert(device_id.to_string(), results);
        Ok(count)
    }

    pub fn ingest_media_change_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let arr: Vec<Value> = serde_json::from_str(json_text.trim())?;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        let mut changed = 0usize;
        for item in arr {
            let action = item.get("action").and_then(Value::as_i64).unwrap_or(-1);
            let Some(raw_path) = item
                .get("path")
                .or_else(|| item.get("_data"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let norm_path = Self::normalize_remote_path(raw_path);
            if action == 1 {
                if tree.remove(&norm_path).is_some() {
                    changed += 1;
                }
            } else if action == 0 {
                let name = Path::new(&norm_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string();
                let is_dir = item.get("isDir").and_then(Value::as_bool).unwrap_or(false);
                let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                let parent_path = Self::parent_remote_path(&norm_path);
                let now = unix_ms_i64() / 1000;
                Self::ensure_ancestor_dirs(tree, &parent_path, now);
                tree.insert(
                    norm_path.clone(),
                    RemoteFileEntry {
                        id: norm_path.clone(),
                        name,
                        path: norm_path.clone(),
                        parent_path,
                        is_dir,
                        size,
                        modified_at: now,
                        mime_type: String::new(),
                        category: RemoteFileCategory::infer_from_path_or_mime(&norm_path, ""),
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// 注册来自 `com.xiaomi.mirror` `/api/1.0/*` 剪贴板或拖拽的跨屏文件条目（支持原地写回）。
    pub fn register_mirror_api_v1_entry(
        &self,
        device_id: &str,
        name: &str,
        size: u64,
        mime_type: &str,
        remote_url: &str,
        local_cache_path: Option<&str>,
    ) {
        let virtual_path = format!("/sdcard/MirrorShared/{name}");
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        let now = unix_ms_i64() / 1000;
        Self::ensure_ancestor_dirs(tree, "/sdcard/MirrorShared", now);
        tree.insert(
            virtual_path.clone(),
            RemoteFileEntry {
                id: remote_url.to_string(),
                name: name.to_string(),
                path: virtual_path,
                parent_path: "/sdcard/MirrorShared".to_string(),
                is_dir: false,
                size,
                modified_at: now,
                mime_type: mime_type.to_string(),
                category: RemoteFileCategory::infer_from_path_or_mime(name, mime_type),
                source_engine: RemoteFileEngineKind::MirrorResourceApi,
                mirror_resource_url: Some(remote_url.to_string()),
                local_cache_path: local_cache_path.map(str::to_string),
            },
        );
    }
}
