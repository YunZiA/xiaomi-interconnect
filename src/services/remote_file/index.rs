//! 文件索引、MediaStore 数据导入与缓存持久化。

use super::*;

impl RemoteFileService {
    /// 解析 `MediaTools.cursor2Json` 推送的 JSON 数组并写入按需 SQLite 索引。
    pub fn ingest_type_db_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let device_id = canonical_peer_key(device_id);
        let arr: Vec<Value> = serde_json::from_str(json_text.trim())?;
        let mut entries = Vec::with_capacity(arr.len());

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

            entries.push(RemoteFileEntry {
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
            });
        }
        let count = entries.len();
        self.upsert_entries(&device_id, entries, true)?;
        Ok(count)
    }

    /// 原子保存 `generateDb` 推送的 Android MediaStore SQLite 数据库并流式导入按需索引。
    pub fn ingest_sqlite_media_db(&self, device_id: &str, sqlite_bytes: &[u8]) -> Result<usize> {
        let _cache = self.cache_lock.lock().unwrap();
        let norm_id = canonical_peer_key(device_id);
        std::fs::create_dir_all(&self.cache_dir)?;
        let db_path = self.mediastore_db_path(&norm_id);
        crate::host::atomic_file::write(&db_path, sqlite_bytes)?;
        let (ingested, _) = self.ingest_sqlite_media_db_from_path_locked(&norm_id, &db_path)?;
        Ok(ingested)
    }

    pub fn ingest_search_result_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let device_id = canonical_peer_key(device_id);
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
            .insert(device_id, results);
        Ok(count)
    }

    pub fn ingest_media_change_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let device_id = canonical_peer_key(device_id);
        let arr: Vec<Value> = serde_json::from_str(json_text.trim())?;
        let mut removals = Vec::new();
        let mut additions = Vec::new();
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
                removals.push(norm_path);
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
                additions.push(RemoteFileEntry {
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
                });
            }
        }
        self.apply_media_changes(&device_id, &removals, additions)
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
        let device_id = canonical_peer_key(device_id);
        let virtual_path = format!("/sdcard/MirrorShared/{name}");
        let now = unix_ms_i64() / 1000;
        let _ = self.upsert_entries(
            &device_id,
            [RemoteFileEntry {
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
            }],
            true,
        );
    }
}
