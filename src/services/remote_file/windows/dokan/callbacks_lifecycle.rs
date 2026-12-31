//! Dokan 文件句柄清理、重命名与挂载生命周期回调。

use std::io;
use std::sync::Arc;

use crate::services::remote_file::backend::dokan_path_to_remote;

use super::super::handles::{HandleId, RemoteHandleKind};
use super::DokanContext;

/// Cleanup 允许重复调用；带删除标记时先在已打开文件句柄上执行原子关闭删除，
/// 或先释放句柄再按路径删除，避免 SMB2 句柄占用引发共享冲突。
pub fn cleanup(
    context: &Arc<DokanContext>,
    handle: HandleId,
    delete_pending: bool,
    is_directory: bool,
) -> io::Result<()> {
    if !delete_pending {
        return Ok(());
    }
    let Some((path, kind, renamed, mut file_opt)) = context.handles.take_file_and_path(handle)?
    else {
        return Ok(());
    };
    if kind == RemoteHandleKind::File {
        if let Some(mut file) = file_opt.take() {
            // 未发生重命名时优先在原句柄上设置 delete-on-close；若句柄曾被 MoveFile 改名，
            // 先关闭旧句柄再按句柄表同步后的最新路径删除，避免底层路径快照滞后。
            if !renamed && file.mark_delete_on_close().is_ok() {
                // 随 drop 发送 SMB CLOSE，服务端按 disposition 原子删除。
                drop(file);
                context.attr_cache.invalidate_subtree(&path);
                return Ok(());
            }
            drop(file);
        }
    } else {
        drop(file_opt);
    }
    let result = match context
        .backend
        .delete(&path, is_directory || kind == RemoteHandleKind::Directory)
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    if result.is_ok() {
        context.attr_cache.invalidate_subtree(&path);
    }
    result
}

pub fn close_file(context: &Arc<DokanContext>, handle: HandleId) -> io::Result<()> {
    let _ = context.handles.remove(handle)?;
    Ok(())
}

/// 校验文件删除请求并按 Dokan 传入的 `delete_pending` 置位或撤销待删除状态。
pub fn check_delete_file(
    context: &Arc<DokanContext>,
    handle: HandleId,
    path: &str,
    delete_pending: bool,
) -> io::Result<()> {
    let remote_path = dokan_path_to_remote(path)?;
    if delete_pending && remote_path == "/sdcard" {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "不能删除共享根目录",
        ));
    }
    if !context.handles.set_delete_pending(handle, delete_pending)? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "远程文件句柄不存在",
        ));
    }
    Ok(())
}

/// 校验目录删除请求：置位删除前必须确认目录为空（因 `Cleanup` 无法返回错误），撤销删除时仅清除标记。
pub fn check_delete_directory(
    context: &Arc<DokanContext>,
    handle: HandleId,
    path: &str,
    delete_pending: bool,
) -> io::Result<()> {
    let remote_path = dokan_path_to_remote(path)?;
    if !delete_pending {
        if !context.handles.set_delete_pending(handle, false)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "远程目录句柄不存在",
            ));
        }
        return Ok(());
    }
    if remote_path == "/sdcard" {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "不能删除共享根目录",
        ));
    }
    if !context.backend.list_directory(&remote_path)?.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::DirectoryNotEmpty,
            "目录非空，无法删除",
        ));
    }
    if !context.handles.set_delete_pending(handle, true)? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "远程目录句柄不存在",
        ));
    }
    Ok(())
}

pub fn rename(
    context: &Arc<DokanContext>,
    handle: HandleId,
    from: &str,
    to: &str,
    replace_existing: bool,
) -> io::Result<()> {
    let from_remote = dokan_path_to_remote(from)?;
    let to_remote = dokan_path_to_remote(to)?;
    context
        .backend
        .rename(&from_remote, &to_remote, replace_existing)?;
    context
        .handles
        .update_path(handle, &from_remote, &to_remote)?;
    context.attr_cache.invalidate_subtree(&from_remote);
    context.attr_cache.invalidate_subtree(&to_remote);
    Ok(())
}

pub fn mounted(_context: &Arc<DokanContext>) -> io::Result<()> {
    Ok(())
}

pub fn unmounted(context: &Arc<DokanContext>) -> io::Result<()> {
    context.attr_cache.clear();
    let _ = context.handles.clear()?;
    Ok(())
}
