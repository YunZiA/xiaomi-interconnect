//! Dokan 文件打开、随机读写、刷新、长度调整与 Win32 错误码映射回调。

use std::io;
use std::sync::Arc;

use crate::services::remote_file::backend::{
    dokan_path_to_remote, RemoteFsFile, RemoteFsOpenOptions,
};

use super::super::handles::{HandleId, RemoteHandleKind};
use super::DokanContext;

/// NT `ZwCreateFile` 创建语义常量。
pub const FILE_SUPERSEDE: u32 = 0;
pub const FILE_CREATE: u32 = 2;
pub const FILE_OPEN_IF: u32 = 3;
pub const FILE_OVERWRITE: u32 = 4;
pub const FILE_OVERWRITE_IF: u32 = 5;

/// `create_or_open_file` 成功打开或新建后的句柄结果。
pub struct OpenedHandle {
    pub handle: HandleId,
    pub is_dir: bool,
    pub existed_before_open: bool,
}

/// 统一执行属性探测并打开或新建远端文件/目录句柄：
/// 非修改型打开优先复用目录枚举属性缓存以省去 `stat`，写/建/截断类操作同步失效对应路径缓存。
pub fn create_or_open_file(
    context: &Arc<DokanContext>,
    path: &str,
    options: RemoteFsOpenOptions,
    directory_request: bool,
    non_directory_request: bool,
    create_disposition: u32,
) -> io::Result<OpenedHandle> {
    let remote_path = dokan_path_to_remote(path)?;
    let read_only_open = !options.write
        && !options.create
        && !options.create_new
        && !options.truncate
        && !options.delete_on_close
        && create_disposition != FILE_CREATE;
    let (meta_result, from_cache) = if read_only_open {
        if let Some(cached) = context.attr_cache.get(&remote_path) {
            (Ok(cached), true)
        } else {
            (context.backend.stat(&remote_path), false)
        }
    } else {
        (context.backend.stat(&remote_path), false)
    };
    match meta_result {
        Ok(meta) => {
            if directory_request && !meta.is_dir {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "目标路径不是目录",
                ));
            }
            if non_directory_request && meta.is_dir {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "目标路径是目录",
                ));
            }
            if create_disposition == FILE_CREATE {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "目标已存在",
                ));
            }
            if meta.is_dir {
                if matches!(
                    create_disposition,
                    FILE_SUPERSEDE | FILE_OVERWRITE | FILE_OVERWRITE_IF
                ) {
                    return Err(io::Error::new(
                        io::ErrorKind::IsADirectory,
                        "不能按覆盖模式打开目录",
                    ));
                }
                let handle = context.handles.insert(
                    remote_path,
                    RemoteHandleKind::Directory,
                    context.generation,
                    None,
                )?;
                if options.delete_on_close {
                    let _ = context.handles.set_delete_pending(handle, true);
                }
                return Ok(OpenedHandle {
                    handle,
                    is_dir: true,
                    existed_before_open: true,
                });
            }
            let file_open_options = RemoteFsOpenOptions {
                create: options.create && options.truncate,
                create_new: false,
                ..options
            };
            let file = match context.backend.open(&remote_path, file_open_options) {
                Ok(file) => file,
                Err(error) => {
                    if from_cache {
                        context.attr_cache.invalidate_path(&remote_path);
                    }
                    return Err(error);
                }
            };
            if options.truncate {
                context.attr_cache.invalidate_path(&remote_path);
            }
            let handle = context.handles.insert(
                remote_path,
                RemoteHandleKind::File,
                context.generation,
                Some(file),
            )?;
            if options.delete_on_close {
                let _ = context.handles.set_delete_pending(handle, true);
            }
            Ok(OpenedHandle {
                handle,
                is_dir: false,
                existed_before_open: true,
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && options.create => {
            if directory_request {
                context.backend.create_directory(&remote_path)?;
                context.attr_cache.invalidate_path(&remote_path);
                let handle = context.handles.insert(
                    remote_path,
                    RemoteHandleKind::Directory,
                    context.generation,
                    None,
                )?;
                if options.delete_on_close {
                    let _ = context.handles.set_delete_pending(handle, true);
                }
                return Ok(OpenedHandle {
                    handle,
                    is_dir: true,
                    existed_before_open: false,
                });
            }
            let file = context.backend.open(&remote_path, options)?;
            context.attr_cache.invalidate_path(&remote_path);
            let handle = context.handles.insert(
                remote_path,
                RemoteHandleKind::File,
                context.generation,
                Some(file),
            )?;
            if options.delete_on_close {
                let _ = context.handles.set_delete_pending(handle, true);
            }
            Ok(OpenedHandle {
                handle,
                is_dir: false,
                existed_before_open: false,
            })
        }
        Err(error) => Err(error),
    }
}

/// 对会修改远端文件元数据的句柄操作做统一缓存失效包装：
/// 操作前后均读取句柄路径并失效缓存，确保并发关闭、并发重命名或写中途失败时不会残留脏属性。
fn with_mutating_file<T>(
    context: &Arc<DokanContext>,
    handle: HandleId,
    operation: impl FnOnce(&mut dyn RemoteFsFile) -> io::Result<T>,
) -> io::Result<T> {
    let path_before = context.handles.path_of(handle);
    let result = context.handles.with_file(handle, operation);
    let path_after = context.handles.path_of(handle);
    if let Some(path) = path_before.as_deref() {
        context.attr_cache.invalidate_path(path);
    }
    if let Some(path) = path_after.as_deref() {
        if path_before.as_deref() != Some(path) {
            context.attr_cache.invalidate_path(path);
        }
    }
    result
}

pub fn read_file(
    context: &Arc<DokanContext>,
    handle: HandleId,
    offset: u64,
    buffer: &mut [u8],
) -> io::Result<usize> {
    context
        .handles
        .with_file(handle, |file| file.read_at(offset, buffer))
}

pub fn write_file(
    context: &Arc<DokanContext>,
    handle: HandleId,
    offset: u64,
    write_to_end_of_file: bool,
    buffer: &[u8],
) -> io::Result<usize> {
    with_mutating_file(context, handle, |file| {
        let target_offset = if write_to_end_of_file {
            file.len()?
        } else {
            offset
        };
        file.write_at(target_offset, buffer)
    })
}

pub fn flush_file(context: &Arc<DokanContext>, handle: HandleId) -> io::Result<()> {
    with_mutating_file(context, handle, |file| file.flush())
}

pub fn set_end_of_file(
    context: &Arc<DokanContext>,
    handle: HandleId,
    length: u64,
) -> io::Result<()> {
    with_mutating_file(context, handle, |file| file.set_len(length))
}

/// 遵循 Windows NT `FileAllocationInformation` 语义：
/// 仅在分配长度小于当前逻辑 EOF 时截断文件；大于等于当前 EOF 时无害返回且不拉大逻辑长度。
pub fn set_allocation_size(
    context: &Arc<DokanContext>,
    handle: HandleId,
    alloc_size: u64,
) -> io::Result<()> {
    with_mutating_file(context, handle, |file| {
        if alloc_size < file.len()? {
            file.set_len(alloc_size)?;
        }
        Ok(())
    })
}

/// 将 Rust `io::ErrorKind` 映射到 Dokan 回调约定的 Win32 错误码。
pub fn win32_error_code(error: &io::Error) -> u32 {
    match error.kind() {
        io::ErrorKind::NotFound => 2,          // ERROR_FILE_NOT_FOUND
        io::ErrorKind::PermissionDenied => 5,  // ERROR_ACCESS_DENIED
        io::ErrorKind::DirectoryNotEmpty => 145, // ERROR_DIR_NOT_EMPTY
        io::ErrorKind::AlreadyExists => 183,   // ERROR_ALREADY_EXISTS
        io::ErrorKind::InvalidInput => 87,     // ERROR_INVALID_PARAMETER
        io::ErrorKind::IsADirectory => 267,    // ERROR_DIRECTORY
        io::ErrorKind::NotADirectory => 267,
        io::ErrorKind::Unsupported => 50,      // ERROR_NOT_SUPPORTED
        io::ErrorKind::TimedOut => 1460,       // ERROR_TIMEOUT
        io::ErrorKind::WouldBlock => 997,      // ERROR_IO_PENDING
        io::ErrorKind::WriteZero => 112,       // ERROR_DISK_FULL
        _ => 1,                                // ERROR_INVALID_FUNCTION
    }
}
