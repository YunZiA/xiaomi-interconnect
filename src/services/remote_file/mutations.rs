//! 远程文件新建、删除、下载上传与写回。

use super::*;

impl RemoteFileService {
    /// 仅在已绑定的 SMB 通道确认创建成功后更新索引。
    pub fn create_directory(&self, raw_device_id: &str, remote_dir: &str) -> Result<()> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        let norm = Self::checked_remote_file_path(remote_dir)?;
        let state_opt = self
            .session
            .read()?
            .devices
            .get(device_id)
            .map(|ctx| ctx.state.clone());
        let mut created_remote = false;

        if let Some(state) = &state_opt {
            #[cfg(target_os = "windows")]
            {
                if state.samba_info.is_some() && !state.peer_ip.is_empty() {
                    self.windows_smb_backend(device_id)?.create_directory(&norm)?;
                    created_remote = true;
                } else if let Some(mount_root) = &state.local_mount_path {
                    let local_target = Self::resolve_mount_target(mount_root, &norm);
                    if std::fs::create_dir_all(&local_target).is_ok() {
                        created_remote = true;
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                if let Some(mount_root) = &state.local_mount_path {
                    let local_target = Self::resolve_mount_target(mount_root, &norm);
                    if std::fs::create_dir_all(&local_target).is_ok() {
                        created_remote = true;
                    }
                }
                if !created_remote {
                    if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                        let rel = Self::relative_to_sdcard(&norm);
                        if Self::run_smbclient_cmd(
                            &state.peer_ip,
                            samba,
                            &format!("mkdir \"{}\"", rel.replace('/', "\\")),
                        )
                        .is_ok()
                        {
                            created_remote = true;
                        }
                    }
                }
            }
        }
        if !created_remote {
            bail!("创建远程目录失败：当前仅同步了文件索引，手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        }

        let now = unix_ms_i64() / 1000;
        let name = Path::new(&norm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("新建文件夹")
            .to_string();
        let parent_path = Self::parent_remote_path(&norm);
        let _ = self.upsert_entries(
            device_id,
            [RemoteFileEntry {
                id: norm.clone(),
                name,
                path: norm,
                parent_path,
                is_dir: true,
                size: 0,
                modified_at: now,
                mime_type: "inode/directory".to_string(),
                category: RemoteFileCategory::All,
                source_engine: state_opt
                    .and_then(|s| s.active_engine)
                    .unwrap_or(RemoteFileEngineKind::MilinkDistributedRpc),
                mirror_resource_url: None,
                local_cache_path: None,
            }],
            true,
        );
        Ok(())
    }

    /// 删除操作只能通过已绑定的、具有同步结果的设备通道完成。
    pub fn delete_entry(&self, raw_device_id: &str, remote_path: &str, is_dir: bool) -> Result<()> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        let norm = Self::checked_remote_file_path(remote_path)?;
        let state_opt = self
            .session
            .read()?
            .devices
            .get(device_id)
            .map(|ctx| ctx.state.clone());
        let mut deleted = false;
        if let Some(state) = &state_opt {
            #[cfg(target_os = "windows")]
            {
                if state.samba_info.is_some() && !state.peer_ip.is_empty() {
                    let backend = self.windows_smb_backend(device_id)?;
                    backend::delete_tree(&*backend, &norm, is_dir)?;
                    deleted = true;
                } else if let Some(mount_root) = &state.local_mount_path {
                    let local_target = Self::resolve_mount_target(mount_root, &norm);
                    if is_dir {
                        std::fs::remove_dir_all(&local_target)?;
                    } else {
                        std::fs::remove_file(&local_target)?;
                    }
                    deleted = true;
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                if let Some(mount_root) = &state.local_mount_path {
                    let local_target = Self::resolve_mount_target(mount_root, &norm);
                    if is_dir {
                        std::fs::remove_dir_all(&local_target)?;
                    } else {
                        std::fs::remove_file(&local_target)?;
                    }
                    deleted = true;
                } else if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty())
                {
                    let rel = Self::relative_to_sdcard(&norm).replace('/', "\\");
                    let cmd = if is_dir {
                        format!("rmdir \"{rel}\"")
                    } else {
                        format!("del \"{rel}\"")
                    };
                    Self::run_smbclient_cmd(&state.peer_ip, samba, &cmd)?;
                    deleted = true;
                }
            }
        }
        // 未绑定 ADB 序列号，且异步 RPC 尚无结果确认；不能执行或伪造成功。
        if !deleted {
            bail!("删除远程文件失败：当前仅同步了文件索引，手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        }

        let _ = self.delete_indexed_entry_or_subtree(device_id, &norm, is_dir);
        Ok(())
    }

    /// 下载远程文件到本地目录，使用设备缓存或已绑定的网络通道。
    pub fn download_file(
        &self,
        raw_device_id: &str,
        remote_path: &str,
        local_dest_dir: &Path,
    ) -> Result<PathBuf> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        std::fs::create_dir_all(local_dest_dir)?;
        let norm = Self::checked_remote_file_path(remote_path)?;
        let file_name = Path::new(&norm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("downloaded_file");
        let dest_path = local_dest_dir.join(file_name);

        let entry_opt = self.get_indexed_entry(device_id, &norm).ok().flatten();

        // 1. 若已有本地缓存副本
        if let Some(entry) = &entry_opt {
            if let Some(cached) = &entry.local_cache_path {
                let cached_p = Path::new(cached);
                if cached_p.is_file() {
                    std::fs::copy(cached_p, &dest_path)?;
                    return Ok(dest_path);
                }
            }
        }

        // 2. 若已挂载原生 SMB 目录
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
                    let backend = self.windows_smb_backend(device_id)?;
                    backend::download_file_to_path(&*backend, &norm, &dest_path)?;
                    return Ok(dest_path);
                }
                if let Some(mount_root) = &state.local_mount_path {
                    let src = Self::resolve_mount_target(mount_root, &norm);
                    if src.is_file() && std::fs::copy(&src, &dest_path).is_ok() {
                        return Ok(dest_path);
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                if let Some(mount_root) = &state.local_mount_path {
                    let src = Self::resolve_mount_target(mount_root, &norm);
                    if src.is_file() && std::fs::copy(&src, &dest_path).is_ok() {
                        return Ok(dest_path);
                    }
                }
                // 3. 尝试 smbclient get
                if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                    let rel = Self::relative_to_sdcard(&norm).replace('/', "\\");
                    let cmd = format!("get \"{}\" \"{}\"", rel, dest_path.display());
                    if Self::run_smbclient_cmd(&state.peer_ip, samba, &cmd).is_ok()
                        && dest_path.is_file()
                    {
                        return Ok(dest_path);
                    }
                }
            }
        }

        // 4. 若带有 Mirror /api/1.0/* URL，通过 HTTP/HTTPS 流式拉取
        if let Some(entry) = &entry_opt {
            if let Some(url) = &entry.mirror_resource_url {
                if let Ok(bytes) = Self::fetch_mirror_resource_url(url) {
                    std::fs::write(&dest_path, &bytes)?;
                    return Ok(dest_path);
                }
            }
        }

        bail!("无法拉取 {norm}：当前仅同步了文件索引，手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试")
    }

    /// 只使用本次取得的挂载和 SMB 凭据。取出快照后复核归属，禁止旧任务借用新身份的连接。
    /// 已开始的系统拷贝无法撤回，索引由调用者在同一身份代次内另行提交。
    pub(crate) fn upload_file(
        &self,
        raw_device_id: &str,
        local_file: &Path,
        remote_target_dir: &str,
        current: impl Fn() -> bool,
    ) -> Result<RemoteFileEntry> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        if !local_file.is_file() {
            bail!("本地文件不存在: {}", local_file.display());
        }
        let file_name = local_file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("uploaded_file");
        let norm_dir = Self::normalize_remote_path(remote_target_dir);
        let remote_path = Self::checked_remote_file_path(&format!("{norm_dir}/{file_name}"))?;
        let size = local_file.metadata().map(|m| m.len()).unwrap_or(0);

        let state_opt = self
            .session
            .read()?
            .devices
            .get(device_id)
            .map(|ctx| ctx.state.clone());
        let mut uploaded = false;

        if let Some(state) = &state_opt {
            #[cfg(target_os = "windows")]
            {
                if state.samba_info.is_some() && !state.peer_ip.is_empty() {
                    let backend = self.windows_smb_backend(device_id)?;
                    backend::upload_file_from_path(&*backend, local_file, &remote_path, &current)?;
                    uploaded = true;
                } else if let Some(mount_root) = &state.local_mount_path {
                    let dst = Self::resolve_mount_target(mount_root, &remote_path);
                    anyhow::ensure!(current(), "上传所属身份已变化");
                    if let Some(parent) = dst.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    anyhow::ensure!(current(), "上传所属身份已变化");
                    if std::fs::copy(local_file, &dst).is_ok() {
                        uploaded = true;
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                if let Some(mount_root) = &state.local_mount_path {
                    let dst = Self::resolve_mount_target(mount_root, &remote_path);
                    anyhow::ensure!(current(), "上传所属身份已变化");
                    if let Some(parent) = dst.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    anyhow::ensure!(current(), "上传所属身份已变化");
                    if std::fs::copy(local_file, &dst).is_ok() {
                        uploaded = true;
                    }
                }
                if !uploaded {
                    if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                        let rel = Self::relative_to_sdcard(&remote_path).replace('/', "\\");
                        let cmd = format!("put \"{}\" \"{}\"", local_file.display(), rel);
                        anyhow::ensure!(current(), "上传所属身份已变化");
                        if Self::run_smbclient_cmd(&state.peer_ip, samba, &cmd).is_ok() {
                            uploaded = true;
                        }
                    }
                }
            }
        }

        if !uploaded {
            bail!("上传远程文件失败：当前仅同步了文件索引，手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        }

        Ok(RemoteFileEntry {
            id: remote_path.clone(),
            name: file_name.to_string(),
            path: remote_path,
            parent_path: norm_dir,
            is_dir: false,
            size,
            modified_at: unix_ms_i64() / 1000,
            mime_type: String::new(),
            category: RemoteFileCategory::infer_from_path_or_mime(file_name, ""),
            source_engine: RemoteFileEngineKind::MiDfsSmb,
            mirror_resource_url: None,
            local_cache_path: Some(local_file.to_string_lossy().to_string()),
        })
    }

    /// 文件已写入手机。索引刷新失败不应让客户端重复上传。
    pub(crate) fn record_uploaded_file(&self, device_id: &str, entry: RemoteFileEntry) -> String {
        let path = entry.path.clone();
        let _ = self.upsert_entries(device_id, [entry], true);
        path
    }

    /// 通过引擎三（`com.xiaomi.mirror` `/api/1.0/*` `POST`）将本地修改后的文件直接原地写回手机原路径。
    pub fn writeback_mirror_resource(&self, remote_url: &str, modified_bytes: &[u8]) -> Result<()> {
        let parsed = reqwest::Url::parse(remote_url).context("invalid mirror resource URL")?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow!("mirror resource URL missing host"))?;
        let port = parsed.port_or_known_default().unwrap_or(8080);
        let path_and_query = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let payload = build_mirror_api_v1_writeback_request(&path_and_query, host, modified_bytes);
        stream.write_all(&payload)?;
        stream.flush()?;
        Ok(())
    }
}
