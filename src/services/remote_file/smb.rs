//! SMB/GVFS/UNC 挂载与目录查询后端。

use super::*;

impl RemoteFileService {
    /// 脱敏替换挂载错误与日志中的 SMB 密码，避免凭据泄露。
    pub(super) fn redact_mount_secret(text: &str, secret: &str) -> String {
        if secret.is_empty() {
            text.to_string()
        } else {
            text.replace(secret, "***")
        }
    }

    #[cfg(target_os = "linux")]
    fn gvfs_root_dir() -> Option<PathBuf> {
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(runtime_dir).join("gvfs"));
        }
        let uid_out = Command::new("id").arg("-u").output().ok()?;
        let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
        if uid.is_empty() {
            None
        } else {
            Some(PathBuf::from(format!("/run/user/{uid}/gvfs")))
        }
    }

    #[cfg(target_os = "linux")]
    fn find_gvfs_smb_mount(
        gvfs_root: &Path,
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
    ) -> Option<PathBuf> {
        let read_dir = std::fs::read_dir(gvfs_root).ok()?;
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if Self::matches_gvfs_smb_mount(&name, peer_ip, samba) {
                return Some(entry.path());
            }
        }
        None
    }

    /// 触发系统原生 SMB 挂载并在系统文件管理器中打开手机存储。
    pub fn mount_and_open_in_system_file_manager(&self, raw_device_id: &str) -> Result<String> {
        let dev_id_owned = canonical_peer_key(raw_device_id);
        let device_id = dev_id_owned.as_str();
        let state = self
            .session
            .read()?
            .devices
            .get(device_id)
            .map(|ctx| ctx.state.clone())
            .ok_or_else(|| anyhow!("未找到设备 {device_id}"))?;
        if state.peer_ip.is_empty() {
            bail!("当前未建立与手机的局域网连接，无法挂载手机存储");
        }
        let Some(samba) = &state.samba_info else {
            if let Some(last_err) = state.last_error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                bail!("{last_err}");
            }
            bail!("当前仅同步了文件索引，手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        };

        let mount_target = match Self::try_mount_smb_native(&state.peer_ip, samba) {
            Ok(path) => path,
            Err(err) => {
                let safe_err = Self::redact_mount_secret(&err.to_string(), &samba.password);
                warn!(%device_id, error = %safe_err, "系统原生 SMB 挂载失败");
                let mut session = self.session.write()?;
                if let Some(ctx) = session.devices.get_mut(device_id) {
                    if ctx.state.peer_ip == state.peer_ip && ctx.state.samba_info.as_ref() == Some(samba) {
                        ctx.state.local_mount_path = None;
                        ctx.state.last_error = Some(safe_err.clone());
                        ctx.state.updated_at_ms = unix_ms_i64();
                    }
                }
                bail!("{safe_err}");
            }
        };

        {
            let mut session = self.session.write()?;
            if let Some(ctx) = session.devices.get_mut(device_id) {
                if ctx.state.peer_ip == state.peer_ip && ctx.state.samba_info.as_ref() == Some(samba) {
                    ctx.state.local_mount_path = Some(mount_target.clone());
                    ctx.state.last_error = None;
                    ctx.state.updated_at_ms = unix_ms_i64();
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
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("open")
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
            let gvfs_root = Self::gvfs_root_dir();
            if let Some(root) = &gvfs_root {
                if let Some(existing) = Self::find_gvfs_smb_mount(root, peer_ip, samba) {
                    if std::fs::read_dir(&existing).is_ok() {
                        return Ok(existing.to_string_lossy().to_string());
                    }
                    // 陈旧或断链 GVFS 挂载点先卸载再重新挂载。
                    let _ = Command::new("gio")
                        .args(["mount", "-u", &smb_url])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }

            let mut child = match Command::new("gio")
                .args(["mount", &smb_url])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(child) => child,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    bail!("系统未安装 gio / GVFS SMB 组件，无法执行 SMB 挂载");
                }
                Err(err) => return Err(err.into()),
            };

            if let Some(mut stdin) = child.stdin.take() {
                // gio mount 依次读取 Domain(默认回车) + Password，随后关闭 stdin 避免阻塞等待后续提示。
                let _ = writeln!(stdin, "\n{}", samba.password);
            }
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();
            let stdout_reader = std::thread::spawn(move || -> String {
                let mut buf = String::new();
                if let Some(mut out) = stdout_pipe {
                    let _ = out.read_to_string(&mut buf);
                }
                buf
            });
            let stderr_reader = std::thread::spawn(move || -> String {
                let mut buf = String::new();
                if let Some(mut err) = stderr_pipe {
                    let _ = err.read_to_string(&mut buf);
                }
                buf
            });

            let deadline = Instant::now() + Duration::from_secs(12);
            let status = loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    bail!("挂载超时：连接手机 SMB 服务无响应");
                }
                std::thread::sleep(Duration::from_millis(50));
            };

            let _stdout_text = stdout_reader.join().unwrap_or_default();
            let raw_stderr = stderr_reader.join().unwrap_or_default();
            let stderr_clean = Self::redact_mount_secret(raw_stderr.trim(), &samba.password);
            let already_mounted = stderr_clean.contains("已挂载")
                || stderr_clean.to_ascii_lowercase().contains("already mounted");

            if !status.success() && !already_mounted {
                let detail = if stderr_clean.is_empty() {
                    format!("gio mount 失败 (退出码: {:?})", status.code())
                } else {
                    stderr_clean
                };
                bail!("SMB 挂载失败：{detail}");
            }

            if let Some(root) = &gvfs_root {
                for _ in 0..20 {
                    if let Some(path) = Self::find_gvfs_smb_mount(root, peer_ip, samba) {
                        if std::fs::read_dir(&path).is_ok() {
                            return Ok(path.to_string_lossy().to_string());
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if !stderr_clean.is_empty() {
                bail!("SMB 挂载未就绪（未在 GVFS 中发现可读目录）：{stderr_clean}");
            }
            bail!("SMB 挂载未就绪：未在 GVFS 中找到手机共享目录（请确认系统已安装 gvfs-smb）")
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
        #[cfg(target_os = "macos")]
        {
            Self::try_mount_smb_macos(peer_ip, samba)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = (peer_ip, samba);
            bail!("unsupported OS")
        }
    }

    /// 构造供 macOS NetFS 使用的不含凭据的 `smb://peer_ip[:port]/share` URL。
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn macos_smb_mount_url(peer_ip: &str, samba: &RemoteSambaUserInfo) -> String {
        let host = peer_ip.trim();
        let formatted_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let port = samba.effective_port();
        let share = samba
            .effective_share_name()
            .split('/')
            .filter(|seg| !seg.is_empty())
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let share = if share.is_empty() {
            "sdcard".to_string()
        } else {
            share
        };
        if port == 445 {
            format!("smb://{formatted_host}/{share}")
        } else {
            format!("smb://{formatted_host}:{port}/{share}")
        }
    }

    /// 为指定设备/端口/共享生成用户缓存目录下的独立挂载点路径。
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn macos_smb_mount_root(
        cache_base: &Path,
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
    ) -> PathBuf {
        let sanitize = |raw: &str| -> String {
            raw.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        };
        let host = sanitize(peer_ip.trim());
        let share = sanitize(samba.effective_share_name());
        let port = samba.effective_port();
        cache_base.join(format!("{host}_{port}_{share}"))
    }

    #[cfg(target_os = "macos")]
    fn macos_smb_cache_base() -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|home| home.join("Library/Caches/XiaomiInterconnect/smb_mounts"))
            .unwrap_or_else(|| PathBuf::from("/tmp/XiaomiInterconnect/smb_mounts"))
    }

    /// 判断 `mount_point` 是否已处于独立文件系统挂载状态（与父目录所在设备号 `st_dev` 不同）。
    #[cfg(target_os = "macos")]
    fn macos_is_mounted(mount_point: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;

        let Some(parent) = mount_point.parent() else {
            return false;
        };
        let (Ok(mount_meta), Ok(parent_meta)) =
            (std::fs::metadata(mount_point), std::fs::metadata(parent))
        else {
            return false;
        };
        mount_meta.dev() != parent_meta.dev()
    }

    #[cfg(target_os = "macos")]
    fn try_mount_smb_macos(peer_ip: &str, samba: &RemoteSambaUserInfo) -> Result<String> {
        use core_foundation::array::CFArray;
        use core_foundation::base::{CFType, TCFType};
        use core_foundation::boolean::CFBoolean;
        use core_foundation::dictionary::CFMutableDictionary;
        use core_foundation::string::CFString;
        use core_foundation::url::CFURL;
        use core_foundation_sys::array::CFArrayRef;
        use core_foundation_sys::dictionary::CFMutableDictionaryRef;
        use core_foundation_sys::string::CFStringRef;
        use core_foundation_sys::url::{CFURLCreateWithString, CFURLRef};
        use std::ptr;

        #[link(name = "NetFS", kind = "framework")]
        extern "C" {
            fn NetFSMountURLSync(
                url: CFURLRef,
                mountpath: CFURLRef,
                user: CFStringRef,
                passwd: CFStringRef,
                open_options: CFMutableDictionaryRef,
                mount_options: CFMutableDictionaryRef,
                mountpoints: *mut CFArrayRef,
            ) -> i32;
        }

        let cache_base = Self::macos_smb_cache_base();
        std::fs::create_dir_all(&cache_base)?;
        let mount_point = Self::macos_smb_mount_root(&cache_base, peer_ip, samba);

        // 优先复用健康的已有挂载；若为失效陈旧挂载则先强制卸载再重建。
        if mount_point.exists() && Self::macos_is_mounted(&mount_point) {
            if std::fs::read_dir(&mount_point).is_ok() {
                return Ok(mount_point.to_string_lossy().to_string());
            }
            let _ = Command::new("diskutil")
                .args(["unmount", "force"])
                .arg(&mount_point)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        std::fs::create_dir_all(&mount_point)?;

        let url_str = Self::macos_smb_mount_url(peer_ip, samba);
        let cf_url_str = CFString::new(&url_str);
        // SAFETY: `CFURLCreateWithString` 遵循 Create Rule，返回非空后由 `CFURL` 托管释放。
        let raw_url = unsafe {
            CFURLCreateWithString(
                ptr::null(),
                cf_url_str.as_concrete_TypeRef(),
                ptr::null(),
            )
        };
        if raw_url.is_null() {
            bail!("无法构造有效的 macOS SMB 挂载地址");
        }
        // SAFETY: 已确认 `raw_url` 非空且由 `CFURLCreateWithString` 按 Create Rule 分配，所有权安全转移给 `CFURL`。
        let cf_url = unsafe { CFURL::wrap_under_create_rule(raw_url) };
        let cf_mount_url = CFURL::from_path(&mount_point, true)
            .ok_or_else(|| anyhow!("无法构造 macOS SMB 本地挂载点 URL"))?;

        // 凭据通过 CFStringRef 传入 NetFS，绝不经由命令行参数暴露。
        let cf_user = CFString::new(&samba.user_name);
        let cf_passwd = CFString::new(&samba.password);

        // `kNAUIOptionKey = "UIOption"` -> `kNAUIOptionNoUI = "NoUI"`：禁止后台挂载弹出认证对话框。
        let mut open_options: CFMutableDictionary<CFString, CFType> = CFMutableDictionary::new();
        open_options.set(
            CFString::from_static_string("UIOption"),
            CFString::from_static_string("NoUI").as_CFType(),
        );
        // `kNetFSMountAtMountDirKey = "MountAtMountDir"` -> true：直接挂载到指定目录而非其子目录。
        let mut mount_options: CFMutableDictionary<CFString, CFType> = CFMutableDictionary::new();
        mount_options.set(
            CFString::from_static_string("MountAtMountDir"),
            CFBoolean::true_value().as_CFType(),
        );

        let mut mountpoints_raw: CFArrayRef = ptr::null();
        // SAFETY: 所有 CF 对象在调用期间保持有效，`mountpoints_raw` 为输出指针。
        let status = unsafe {
            NetFSMountURLSync(
                cf_url.as_concrete_TypeRef(),
                cf_mount_url.as_concrete_TypeRef(),
                cf_user.as_concrete_TypeRef(),
                cf_passwd.as_concrete_TypeRef(),
                open_options.as_concrete_TypeRef(),
                mount_options.as_concrete_TypeRef(),
                &mut mountpoints_raw,
            )
        };

        let resolved_mount = if !mountpoints_raw.is_null() {
            // SAFETY: `NetFSMountURLSync` 成功时按 Create Rule 返回挂载路径数组。
            let arr: CFArray<CFString> = unsafe { CFArray::wrap_under_create_rule(mountpoints_raw) };
            arr.get(0)
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| mount_point.to_string_lossy().to_string())
        } else {
            mount_point.to_string_lossy().to_string()
        };

        if status != 0 {
            let safe_msg = Self::redact_mount_secret(
                &format!("macOS SMB 挂载失败 (NetFS status={status})"),
                &samba.password,
            );
            bail!("{safe_msg}");
        }

        if std::fs::read_dir(&resolved_mount).is_err() {
            bail!("macOS SMB 挂载已返回成功，但挂载目录暂不可读");
        }
        Ok(resolved_mount)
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
        let expected_share = samba.effective_share_name().trim_matches('/');
        fields
            .get("server")
            .is_some_and(|s| s.eq_ignore_ascii_case(peer_ip.trim()))
            && fields
                .get("share")
                .is_some_and(|s| s.trim_matches('/').eq_ignore_ascii_case(expected_share))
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

    #[cfg(not(windows))]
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

    #[cfg(not(windows))]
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

#[cfg(test)]
mod macos_smb_tests {
    use super::*;

    #[test]
    fn macos_smb_mount_url_supports_custom_ports_and_never_embeds_credentials() {
        let mut samba = RemoteSambaUserInfo {
            user_name: "demo_user".into(),
            password: "super_secret_password".into(),
            port: 4445,
            samba_root: Some("/sdcard/".into()),
            ..Default::default()
        };
        let url = RemoteFileService::macos_smb_mount_url("192.0.2.10", &samba);
        assert_eq!(url, "smb://192.0.2.10:4445/sdcard");
        assert!(!url.contains("demo_user"));
        assert!(!url.contains("super_secret_password"));

        samba.port = 445;
        assert_eq!(
            RemoteFileService::macos_smb_mount_url("192.0.2.10", &samba),
            "smb://192.0.2.10/sdcard"
        );

        samba.port = 1445;
        assert_eq!(
            RemoteFileService::macos_smb_mount_url("2001:db8::1", &samba),
            "smb://[2001:db8::1]:1445/sdcard"
        );
    }

    #[test]
    fn macos_smb_mount_root_builds_isolated_sanitized_directory() {
        let samba = RemoteSambaUserInfo {
            port: 4445,
            samba_root: Some("/sdcard/sub share".into()),
            ..Default::default()
        };
        let root = RemoteFileService::macos_smb_mount_root(
            Path::new("/example/caches/smb_mounts"),
            "192.0.2.10",
            &samba,
        );
        assert_eq!(
            root,
            PathBuf::from("/example/caches/smb_mounts/192.0.2.10_4445_sdcard_sub_share")
        );
    }
}
