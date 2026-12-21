//! 目录浏览、分类查询与搜索。

use super::*;

impl RemoteFileService {
    /// 列出指定设备、指定远端路径下的文件与子目录（多引擎互补 + 级联兜底）：
    /// 1. **优先引擎一B (`MiDfsSmb`)**：若已挂载到本地 GVFS/UNC 路径或已有 `SambaUserInfo`，直接实时读取手机目录；
    /// 2. **次选引擎二 (`MirrorContentResolver`)**：若探测到开启了 `65538` 通道，查询远程 `ExternalStorageProvider`；
    /// 3. **次选引擎一A (`MilinkDistributedRpc`)**：从已同步的 MediaStore SQLite / `queryTypeDb` 索引树中即时合成目录项（零等待），并补齐标准 Android 常用根目录（`DCIM`, `Download`, `Pictures`, `Movies`, `Music`, `Documents`, `MIUI`）；
    pub fn list_directory(
        &self,
        raw_device_id: &str,
        remote_dir: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        self.ensure_disk_index_loaded(device_id);
        let norm_dir = Self::normalize_remote_path(remote_dir);
        if norm_dir != "/sdcard" {
            Self::checked_remote_file_path(&norm_dir)?;
        }
        let state_opt = self.devices.read().unwrap().get(device_id).cloned();

        // 1. 尝试通过已挂载的系统原生 SMB 目录读取
        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                if let Ok(entries) = Self::list_via_local_mount(mount_root, &norm_dir) {
                    if !entries.is_empty() {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
            }
            // 尝试通过 smbclient 直接列出
            if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                if let Ok(entries) = Self::list_via_smbclient(&state.peer_ip, samba, &norm_dir) {
                    if !entries.is_empty() {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
            }
            let _ = state;
        }
        // 2. 从引擎一A (MediaStore SQLite / queryTypeDb) 内存索引树合成
        let mut map = BTreeMap::<String, RemoteFileEntry>::new();
        if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
            for entry in tree.values() {
                if entry.parent_path == norm_dir {
                    map.insert(entry.path.clone(), entry.clone());
                }
            }
        }
        if !map.is_empty() {
            if norm_dir == "/sdcard" {
                for std_folder in [
                    "DCIM",
                    "Pictures",
                    "Download",
                    "Documents",
                    "Movies",
                    "Music",
                    "MIUI",
                ] {
                    let p = format!("/sdcard/{std_folder}");
                    map.entry(p.clone()).or_insert_with(|| RemoteFileEntry {
                        id: p.clone(),
                        name: std_folder.to_string(),
                        path: p,
                        parent_path: "/sdcard".to_string(),
                        is_dir: true,
                        size: 0,
                        modified_at: 0,
                        mime_type: "inode/directory".to_string(),
                        category: RemoteFileCategory::All,
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    });
                }
            }
            let mut out: Vec<RemoteFileEntry> = map.into_values().collect();
            out.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| b.modified_at.cmp(&a.modified_at))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            return Ok(out);
        }

        // 3. 根目录默认常用文件夹兜底

        // 4. 根目录默认常用文件夹兜底
        if norm_dir == "/sdcard" {
            for std_folder in [
                "DCIM",
                "Pictures",
                "Download",
                "Documents",
                "Movies",
                "Music",
                "MIUI",
            ] {
                let p = format!("/sdcard/{std_folder}");
                map.insert(
                    p.clone(),
                    RemoteFileEntry {
                        id: p.clone(),
                        name: std_folder.to_string(),
                        path: p,
                        parent_path: "/sdcard".to_string(),
                        is_dir: true,
                        size: 0,
                        modified_at: 0,
                        mime_type: "inode/directory".to_string(),
                        category: RemoteFileCategory::All,
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
            }
        }
        let mut out: Vec<RemoteFileEntry> = map.into_values().collect();
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| b.modified_at.cmp(&a.modified_at))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    /// 按分类（图片/视频/文档/音频/压缩包）列出文件。
    pub(super) fn index_discovered_entries(&self, device_id: &str, entries: &[RemoteFileEntry]) {
        if entries.is_empty() {
            return;
        }
        {
            let mut guard = self.indexed_files.write().unwrap();
            let tree = guard.entry(device_id.to_string()).or_default();
            for e in entries {
                tree.insert(e.path.clone(), e.clone());
            }
        }
        self.persist_index_snapshot(device_id);
    }

    /// 按分类（图片/视频/文档/音频/压缩包）列出文件。
    pub fn list_by_category(
        &self,
        raw_device_id: &str,
        category: RemoteFileCategory,
    ) -> Vec<RemoteFileEntry> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        self.ensure_disk_index_loaded(device_id);

        let mut out = Vec::new();
        let mut has_any_indexed = false;
        if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
            has_any_indexed = !tree.is_empty();
            for entry in tree.values() {
                if !entry.is_dir
                    && (category == RemoteFileCategory::All || entry.category == category)
                {
                    out.push(entry.clone());
                }
            }
        }
        if out.is_empty() && !has_any_indexed {
            // 若当前设备尚未同步过任何索引，尝试从本地挂载目录、SMB 或无线 DistributedFile 同步
            if let Some(state) = self.devices.read().unwrap().get(device_id).cloned() {
                if let Some(mount_root) = &state.local_mount_path {
                    for folder in [
                        "/sdcard/DCIM/Camera",
                        "/sdcard/Pictures",
                        "/sdcard/Pictures/Screenshots",
                        "/sdcard/Download",
                        "/sdcard/Documents",
                        "/sdcard/Movies",
                        "/sdcard/Music",
                    ] {
                        if let Ok(entries) = Self::list_via_local_mount(mount_root, folder) {
                            self.index_discovered_entries(device_id, &entries);
                        }
                    }
                } else if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                    for folder in [
                        "/sdcard/DCIM/Camera",
                        "/sdcard/Pictures",
                        "/sdcard/Download",
                        "/sdcard/Documents",
                        "/sdcard/Movies",
                        "/sdcard/Music",
                    ] {
                        if let Ok(entries) = Self::list_via_smbclient(&state.peer_ip, samba, folder)
                        {
                            self.index_discovered_entries(device_id, &entries);
                        }
                    }
                } else if !state.peer_ip.is_empty() {
                    let rid = format!("type_{}_{}", category.type_code(), unix_ms_i64());
                    let pkt = build_rpc_query_type_db(
                        self.next_request_id(),
                        &self.local_device_id(),
                        category.type_code(),
                        &rid,
                    );
                    self.enqueue_rpc(device_id, pkt);
                }
            }
            if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
                for entry in tree.values() {
                    if !entry.is_dir
                        && (category == RemoteFileCategory::All || entry.category == category)
                    {
                        out.push(entry.clone());
                    }
                }
            }
        }
        out.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));
        out.truncate(500);
        out
    }

    /// 跨引擎全文/文件名搜索（同时检索本地索引树 + 发送 `distributedfile.search` RPC）。
    pub fn search_files(&self, raw_device_id: &str, query: &str) -> Vec<RemoteFileEntry> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        self.ensure_disk_index_loaded(device_id);
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        // 触发远端 RPC 搜索
        let rid = format!("search_{}", unix_ms_i64());
        let pkt = build_rpc_search(
            self.next_request_id(),
            &self.local_device_id(),
            query.trim(),
            &rid,
            0,
            5000,
        );
        self.enqueue_rpc(device_id, pkt);

        let mut merged = BTreeMap::<String, RemoteFileEntry>::new();
        if let Some(remote_hits) = self.search_results.read().unwrap().get(device_id) {
            for item in remote_hits {
                if item.name.to_lowercase().contains(&q) || item.path.to_lowercase().contains(&q) {
                    merged.insert(item.path.clone(), item.clone());
                }
            }
        }
        if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
            for item in tree.values() {
                if item.name.to_lowercase().contains(&q) || item.path.to_lowercase().contains(&q) {
                    merged.insert(item.path.clone(), item.clone());
                }
            }
        }
        let mut out: Vec<RemoteFileEntry> = merged.into_values().collect();
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| b.modified_at.cmp(&a.modified_at))
        });
        out.truncate(500);
        out
    }
}
