//! SMB/GVFS/UNC 挂载与目录查询后端。

use super::*;

impl RemoteFileService {
    /// 触发系统原生 SMB 挂载并在系统文件管理器中打开手机存储。
    pub fn mount_and_open_in_system_file_manager(&self, raw_device_id: &str) -> Result<String> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        let state = self
            .devices
            .read()
            .unwrap()
            .get(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("未找到设备 {device_id}"))?;
        let verified_mount =
            if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                Self::try_mount_smb_native(&state.peer_ip, samba).ok()
            } else {
                None
            };
        let mount_target = if let Some(path) = &verified_mount {
            path.clone()
        } else if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
            samba.smb_url(&state.peer_ip)
        } else {
            bail!("当前仅同步了文件索引，手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        };
        {
            let mut guard = self.devices.write().unwrap();
            if let Some(s) = guard.get_mut(device_id) {
                if s.peer_ip == state.peer_ip && s.samba_info == state.samba_info {
                    s.local_mount_path = verified_mount;
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("xdg-open")
                .arg(&mount_target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        #[cfg(target_os = "windows")]
        {
            let _ = Command::new("explorer.exe")
                .arg(&mount_target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        Ok(mount_target)
    }

    pub(super) fn try_mount_smb_native(
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
    ) -> Result<String> {
        #[cfg(target_os = "linux")]
        {
            let smb_url = samba.smb_url(peer_ip);
            let mut child = Command::new("gio")
                .args(["mount", &smb_url])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                // gio mount 依次读取 Domain(默认回车) + Password
                let _ = writeln!(stdin, "\n{}", samba.password);
            }
            let _ = child.wait();
            if let Ok(uid_out) = Command::new("id").arg("-u").output() {
                let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
                let gvfs_root = PathBuf::from(format!("/run/user/{uid}/gvfs"));
                if let Ok(read_dir) = std::fs::read_dir(&gvfs_root) {
                    for entry in read_dir.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if Self::matches_gvfs_smb_mount(&name, peer_ip, samba) {
                            return Ok(entry.path().to_string_lossy().to_string());
                        }
                    }
                }
            }
            bail!("GVFS mount path not found yet")
        }
        #[cfg(target_os = "windows")]
        {
            if samba.effective_port() != 445 {
                bail!("Windows 原生 SMB 挂载无法指定非默认端口");
            }
            let share = samba.effective_share_name();
            let unc = format!("\\\\{}\\{}", peer_ip, share);
            let status = Command::new("net")
                .args([
                    "use",
                    &unc,
                    &samba.password,
                    &format!("/user:{}", samba.user_name),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if status.success() {
                return Ok(unc);
            }
            bail!("net use failed")
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (peer_ip, samba);
            bail!("unsupported OS")
        }
    }

    /// GVFS 中可能同时存在多个 NAS/手机共享，必须匹配完整挂载身份。
    pub(super) fn matches_gvfs_smb_mount(
        name: &str,
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
    ) -> bool {
        let Some(fields) = name.strip_prefix("smb-share:") else {
            return false;
        };
        let fields: BTreeMap<_, _> = fields
            .split(',')
            .filter_map(|s| s.split_once('='))
            .collect();
        fields.get("server") == Some(&peer_ip)
            && fields.get("share") == Some(&samba.effective_share_name())
            && fields.get("user") == Some(&samba.user_name.as_str())
            && fields
                .get("port")
                .map_or(Some(445), |s| s.parse::<u16>().ok())
                == Some(samba.effective_port())
    }

    pub(super) fn resolve_mount_target(mount_root: &str, normalized_remote_path: &str) -> PathBuf {
        let rel = Self::relative_to_sdcard(normalized_remote_path);
        if rel.is_empty() {
            PathBuf::from(mount_root)
        } else {
            PathBuf::from(mount_root).join(rel)
        }
    }

    pub(super) fn relative_to_sdcard(normalized_remote_path: &str) -> &str {
        normalized_remote_path
            .strip_prefix("/sdcard/")
            .or_else(|| normalized_remote_path.strip_prefix("/sdcard"))
            .unwrap_or(normalized_remote_path)
            .trim_start_matches('/')
    }

    pub(super) fn list_via_local_mount(
        mount_root: &str,
        norm_dir: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let target = Self::resolve_mount_target(mount_root, norm_dir);
        let rd = std::fs::read_dir(&target)?;
        let mut out = Vec::new();
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let meta = item.metadata().ok();
            let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_at = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let path = format!("{norm_dir}/{name}");
            out.push(RemoteFileEntry {
                id: path.clone(),
                name: name.clone(),
                path,
                parent_path: norm_dir.to_string(),
                is_dir,
                size,
                modified_at,
                mime_type: if is_dir {
                    "inode/directory".to_string()
                } else {
                    String::new()
                },
                category: if is_dir {
                    RemoteFileCategory::All
                } else {
                    RemoteFileCategory::infer_from_path_or_mime(&name, "")
                },
                source_engine: RemoteFileEngineKind::MiDfsSmb,
                mirror_resource_url: None,
                local_cache_path: Some(item.path().to_string_lossy().to_string()),
            });
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    pub(super) fn run_smbclient_cmd(
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
        cmd: &str,
    ) -> Result<String> {
        let share = format!("//{}/{}", peer_ip, samba.effective_share_name());
        let auth = format!("{}%{}", samba.user_name, samba.password);
        let out = Command::new("smbclient")
            .args([
                &share,
                "-p",
                &samba.effective_port().to_string(),
                "-U",
                &auth,
                "-c",
                cmd,
            ])
            .output()?;
        if !out.status.success() {
            bail!(
                "smbclient failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    pub(super) fn list_via_smbclient(
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
        norm_dir: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let rel = Self::relative_to_sdcard(norm_dir).replace('/', "\\");
        let cmd = if rel.is_empty() {
            "ls".to_string()
        } else {
            format!("cd \"{rel}\"; ls")
        };
        let stdout = Self::run_smbclient_cmd(peer_ip, samba, &cmd)?;
        let mut out = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with(". ")
                || trimmed.starts_with("..")
                || trimmed.ends_with("blocks available")
            {
                continue;
            }
            // smbclient ls 行格式: `<filename>   <D|A|H|S|N>   <size>  <date>`
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 7 {
                continue;
            }
            let attr = parts[parts.len() - 6];
            let size: u64 = parts[parts.len() - 5].parse().unwrap_or(0);
            let name_parts = &parts[..parts.len() - 6];
            let name = name_parts.join(" ");
            if name == "." || name == ".." || name.is_empty() {
                continue;
            }
            let is_dir = attr.contains('D');
            let path = format!("{norm_dir}/{name}");
            out.push(RemoteFileEntry {
                id: path.clone(),
                name: name.clone(),
                path,
                parent_path: norm_dir.to_string(),
                is_dir,
                size,
                modified_at: 0,
                mime_type: if is_dir {
                    "inode/directory".to_string()
                } else {
                    String::new()
                },
                category: if is_dir {
                    RemoteFileCategory::All
                } else {
                    RemoteFileCategory::infer_from_path_or_mime(&name, "")
                },
                source_engine: RemoteFileEngineKind::MiDfsSmb,
                mirror_resource_url: None,
                local_cache_path: None,
            });
        }
        Ok(out)
    }
}
