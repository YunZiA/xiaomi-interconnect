//! 重命名必须由挂载目录或 SMB 确认。目录改名后同时迁移子树和最近的远程搜索结果。

use super::*;

impl RemoteFileService {
    /// 仅在同一设备内移动，不允许覆盖目标或把目录移入自身。
    pub fn rename_or_move_entry(
        &self,
        raw_device_id: &str,
        src_path: &str,
        dst_path: &str,
    ) -> Result<()> {
        let device = canonical_peer_key(raw_device_id);
        let src = Self::checked_remote_file_path(src_path)?;
        let dst = Self::checked_remote_file_path(dst_path)?;
        if dst == src || dst.starts_with(&format!("{src}/")) {
            bail!("目标路径不能是原路径或其子目录");
        }
        let state = self
            .session
            .read()?
            .devices
            .get(&device)
            .map(|ctx| ctx.state.clone())
            .context("手机文件服务尚未连接")?;
        let mount = state.local_mount_path.as_deref();
        #[cfg(target_os = "windows")]
        if state.samba_info.is_some() && !state.peer_ip.is_empty() {
            // Windows 端直走统一原生 SMB2 数据面，避免经由 Dokan 虚拟盘回环并保留 AlreadyExists 映射。
            self.windows_smb_backend(&device)?.rename(&src, &dst, false)?;
        } else if let Some(root) = mount {
            rename_exclusive(
                &Self::resolve_mount_target(root, &src),
                &Self::resolve_mount_target(root, &dst),
            )?;
        } else {
            bail!("手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        }
        #[cfg(not(target_os = "windows"))]
        if let Some(root) = mount {
            rename_exclusive(
                &Self::resolve_mount_target(root, &src),
                &Self::resolve_mount_target(root, &dst),
            )?;
        } else if let Some(samba) = state.samba_info.filter(|_| !state.peer_ip.is_empty()) {
            let from = Self::relative_to_sdcard(&src).replace('/', "\\");
            let to = Self::relative_to_sdcard(&dst).replace('/', "\\");
            let output = Self::run_smbclient_cmd(
                &state.peer_ip, &samba, &format!("rename \"{from}\" \"{to}\""),
            )?;
            if output.contains("NT_STATUS_OBJECT_NAME_COLLISION") {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
            }
            if output.contains("NT_STATUS_") {
                bail!("手机文件服务未确认重命名");
            }
        } else {
            bail!("手机端 SMB 文件服务尚未就绪，请点击右上角「连接」重试");
        }

        let prefix = format!("{src}/");
        let _ = self.rename_indexed_entry_or_subtree(&device, &src, &dst, mount);
        if let Some(ctx) = self.session.write()?.devices.get_mut(&device) {
            for entry in &mut ctx.search_results {
                if entry.path == src || entry.path.starts_with(&prefix) {
                    relocate(entry, &src, &dst, mount);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bind_test_mount(&self, id: &str, root: &Path) {
        let device_id = canonical_peer_key(id);
        let mut session = self.session.write().expect("fixture session lock");
        let ctx = session.device_mut(&device_id);
        ctx.state = RemoteDeviceFileState {
            device_id,
            local_mount_path: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };
    }
}

pub(super) fn relocate(entry: &mut RemoteFileEntry, src: &str, dst: &str, mount: Option<&str>) {
    let path = format!("{dst}{}", &entry.path[src.len()..]);
    if entry.id == entry.path {
        entry.id = path.clone();
    }
    if let (Some(root), Some(cache)) = (mount, &entry.local_cache_path) {
        // 上传文件也可能指向挂载点外的原件，只迁移挂载目录自身的路径。
        if Path::new(cache) == RemoteFileService::resolve_mount_target(root, &entry.path) {
            entry.local_cache_path = Some(RemoteFileService::resolve_mount_target(root, &path)
                .to_string_lossy().into_owned());
        }
    }
    entry.parent_path = RemoteFileService::parent_remote_path(&path);
    if entry.path == src {
        entry.name = path.rsplit('/').next().unwrap_or_default().to_string();
        if !entry.is_dir {
            entry.category = RemoteFileCategory::infer_from_path_or_mime(&path, &entry.mime_type);
        }
    }
    entry.path = path;
}

/// 检查存在性再调用普通 rename 会留下覆盖窗口。挂载点不支持原子拒绝覆盖时返回错误。
#[cfg(target_os = "linux")]
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    // SAFETY: `from` 与 `to` 为以 NUL 结尾的有效 C 字符串指针，在 `renameat2` 返回前保持存活，`RENAME_NOREPLACE` 原子拒绝覆盖已有目标。
    let result = unsafe {
        libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    use ::windows::{
        core::HSTRING,
        Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS},
            Storage::FileSystem::MoveFileW,
        },
    };
    let from = HSTRING::from(from.as_os_str());
    let to = HSTRING::from(to.as_os_str());
    // SAFETY: `from` 与 `to` 为有效以 NUL 结尾的 UTF-16 `HSTRING`，在 `MoveFileW` 同步返回前保持存活。
    unsafe { MoveFileW(&from, &to) }.map_err(|error| {
        if error.code() == ERROR_ALREADY_EXISTS.to_hresult()
            || error.code() == ERROR_FILE_EXISTS.to_hresult()
        {
            std::io::Error::from(std::io::ErrorKind::AlreadyExists)
        } else {
            std::io::Error::from(error)
        }
    })?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    // SAFETY: 两个以 NUL 结尾的路径在系统调用返回前均保持有效，`RENAME_EXCL` 保证原子拒绝覆盖已有目标。
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn rename_exclusive(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持无覆盖重命名",
    ))
}
