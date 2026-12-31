//! 目录浏览、分类查询与搜索。

use super::*;

impl RemoteFileService {
    /// 实时读取成功时以返回值为准，包括空目录。无法实时读取时只展示已同步的索引。
    pub fn list_directory(
        &self,
        raw_device_id: &str,
        remote_dir: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        let norm_dir = Self::normalize_remote_path(remote_dir);
        if norm_dir != "/sdcard" {
            Self::checked_remote_file_path(&norm_dir)?;
        }
        let state_opt = self
            .session
            .read()?
            .devices
            .get(device_id)
            .map(|ctx| ctx.state.clone());

        if let Some(state) = &state_opt {
            #[cfg(target_os = "windows")]
            {
                if state.samba_info.is_some() && !state.peer_ip.is_empty() {
                    // Windows 优先直连统一原生 SMB2 数据面，避免经由 Dokan 挂载盘符回环重入。
                    if let Ok(entries) = self
                        .windows_smb_backend(device_id)
                        .and_then(|backend| backend.list_directory(&norm_dir))
                    {
                        let entries: Vec<RemoteFileEntry> =
                            entries.iter().map(backend::RemoteFsMetadata::to_entry).collect();
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                } else if let Some(mount_root) = &state.local_mount_path {
                    if let Ok(entries) = Self::list_via_local_mount(mount_root, &norm_dir) {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                if let Some(mount_root) = &state.local_mount_path {
                    if let Ok(entries) = Self::list_via_local_mount(mount_root, &norm_dir) {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
                if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                    if let Ok(entries) = Self::list_via_smbclient(&state.peer_ip, samba, &norm_dir)
                    {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
            }
        }

        let mut out = self.query_directory_entries(device_id, &norm_dir)?;
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| b.modified_at.cmp(&a.modified_at))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    /// 将已通过挂载点或 SMB 读取到的目录项增量写入按需 SQLite 索引。
    pub(super) fn index_discovered_entries(&self, device_id: &str, entries: &[RemoteFileEntry]) {
        if entries.is_empty() {
            return;
        }
        let _ = self.upsert_entries(device_id, entries.iter().cloned(), false);
    }

    /// 按分类（图片/视频/文档/音频/压缩包）列出文件。
    pub fn list_by_category(
        &self,
        raw_device_id: &str,
        category: RemoteFileCategory,
    ) -> Vec<RemoteFileEntry> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();

        let (mut out, has_any_indexed) = self
            .query_category_entries(device_id, category, 500)
            .unwrap_or_default();
        if out.is_empty() && !has_any_indexed {
            // 若当前设备尚未同步过任何索引，尝试从本地挂载目录、SMB 或无线 DistributedFile 同步
            if let Some(state) = self
                .session
                .read()
                .ok()
                .and_then(|session| session.devices.get(device_id).map(|ctx| ctx.state.clone()))
            {
                #[cfg(target_os = "windows")]
                let scanned_via_smb = if state.samba_info.is_some() && !state.peer_ip.is_empty() {
                    if let Ok(backend) = self.windows_smb_backend(device_id) {
                        for folder in [
                            "/sdcard/DCIM/Camera",
                            "/sdcard/Pictures",
                            "/sdcard/Download",
                            "/sdcard/Documents",
                            "/sdcard/Movies",
                            "/sdcard/Music",
                        ] {
                            if let Ok(entries) = backend.list_directory(folder) {
                                let entries: Vec<RemoteFileEntry> = entries
                                    .iter()
                                    .map(backend::RemoteFsMetadata::to_entry)
                                    .collect();
                                self.index_discovered_entries(device_id, &entries);
                            }
                        }
                    }
                    true
                } else {
                    false
                };
                #[cfg(not(target_os = "windows"))]
                let scanned_via_smb = false;

                if scanned_via_smb {
                    // Windows 已复用单一 SMB2 会话扫描常用目录，无需再走挂载盘符或 smbclient。
                } else if let Some(mount_root) = &state.local_mount_path {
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
                } else if !cfg!(target_os = "windows")
                    && state.samba_info.is_some()
                    && !state.peer_ip.is_empty()
                {
                    #[cfg(not(target_os = "windows"))]
                    if let Some(samba) = &state.samba_info {
                        for folder in [
                            "/sdcard/DCIM/Camera",
                            "/sdcard/Pictures",
                            "/sdcard/Download",
                            "/sdcard/Documents",
                            "/sdcard/Movies",
                            "/sdcard/Music",
                        ] {
                            if let Ok(entries) =
                                Self::list_via_smbclient(&state.peer_ip, samba, folder)
                            {
                                self.index_discovered_entries(device_id, &entries);
                            }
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
            out = self
                .query_category_entries(device_id, category, 500)
                .unwrap_or_default()
                .0;
        }
        out.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));
        out.truncate(500);
        out
    }

    /// 跨引擎全文/文件名搜索（同时检索按需 SQLite 索引 + 发送 `distributedfile.search` RPC）。
    pub fn search_files(&self, raw_device_id: &str, query: &str) -> Vec<RemoteFileEntry> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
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
        if let Ok(session) = self.session.read() {
            if let Some(ctx) = session.devices.get(device_id) {
                for item in &ctx.search_results {
                    if index_store::contains_case_insensitive_lower(&item.name, &q)
                        || index_store::contains_case_insensitive_lower(&item.path, &q)
                    {
                        merged.insert(item.path.clone(), item.clone());
                    }
                }
            }
        }
        for item in self
            .query_search_entries(device_id, &q, 500)
            .unwrap_or_default()
        {
            merged.insert(item.path.clone(), item);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_only_lists_indexed_paths_and_live_empty_mount_overrides_cache() {
        let dir = tempfile::tempdir().unwrap();
        let service = RemoteFileService::new("test-local", dir.path());
        let peer = "FEED0001";
        service.record_channel_failure(
            peer,
            "文件服务未注册",
            Some(RemoteFileChannelBlock::Unregistered),
        );
        assert!(service.list_directory(peer, "/").unwrap().is_empty());
        service
            .ingest_type_db_json(
                peer,
                r#"[{"_data":"/sdcard/Samples/Images/photo.jpg"},{"_data":"/sdcard/readme.txt"}]"#,
            )
            .unwrap();
        let entries = service.list_directory(peer, "/sdcard").unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].name, "Samples");
        assert_eq!(entries[1].name, "readme.txt");

        let mount = tempfile::tempdir().unwrap();
        service.bind_test_mount(peer, mount.path());
        assert!(service.list_directory(peer, "/sdcard").unwrap().is_empty());
        std::fs::create_dir(mount.path().join("Download")).unwrap();
        let live = service.list_directory(peer, "/sdcard").unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].name, "Download");
    }

    #[test]
    fn search_files_deduplicates_by_path_and_orders_dirs_first() {
        let dir = tempfile::tempdir().unwrap();
        let service = RemoteFileService::new("fixture-local", dir.path());
        let peer = "FEED0003";

        let make = |path: &str, name: &str, is_dir: bool, modified_at: i64| RemoteFileEntry {
            id: path.to_string(),
            name: name.to_string(),
            path: path.to_string(),
            parent_path: RemoteFileService::parent_remote_path(path),
            is_dir,
            size: if is_dir { 0 } else { 512 },
            modified_at,
            mime_type: if is_dir {
                "inode/directory".into()
            } else {
                "text/plain".into()
            },
            category: RemoteFileCategory::Document,
            source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
            mirror_resource_url: None,
            local_cache_path: None,
        };

        // 本地索引包含重复路径与不同时间戳条目
        service
            .upsert_entries(
                peer,
                vec![
                    make("/sdcard/Docs/报告单_01.pdf", "报告单_01.pdf", false, 100),
                    make("/sdcard/Docs/报告单目录", "报告单目录", true, 50),
                ],
                false,
            )
            .unwrap();

        // 内存搜索缓存包含同路径条目、仅内存命中的条目与不匹配条目
        {
            let norm = canonical_peer_key(peer);
            let mut session = service.session.write().unwrap();
            let ctx = session.device_mut(&norm);
            ctx.search_results.push(make(
                "/sdcard/Docs/报告单_01.pdf",
                "报告单_01.pdf",
                false,
                100,
            ));
            ctx.search_results.push(make(
                "/sdcard/Docs/报告单_02.pdf",
                "报告单_02.pdf",
                false,
                200,
            ));
            ctx.search_results.push(make(
                "/sdcard/Docs/unrelated.txt",
                "unrelated.txt",
                false,
                999,
            ));
        }

        let results = service.search_files(peer, "报告单");
        let paths: Vec<&str> = results.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/sdcard/Docs/报告单目录",
                "/sdcard/Docs/报告单_02.pdf",
                "/sdcard/Docs/报告单_01.pdf",
            ]
        );
    }
}
