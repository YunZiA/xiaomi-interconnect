//! Dokan 2 适配层的上下文、挂载生命周期与 C ABI 回调分发。

use std::ffi::c_void;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::services::remote_file::backend::{RemoteFsBackend, RemoteFsOpenOptions};

use self::ffi::{
    ByHandleFileInformation, DokanFileInfo, DokanOperations, DokanOptions, DokanStatus,
    FillFindDataFn, Win32FileTime, Win32FindData, DOKAN_OPTIONS_VERSION,
};
use super::handles::HandleTable;

pub mod callbacks_directory;
pub mod callbacks_io;
pub mod callbacks_lifecycle;
pub mod callbacks_metadata;
pub mod ffi;

static DOKAN_INIT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 单个 Dokan 挂载实例共享的数据面后端、句柄表、短时属性缓存与挂载代次。
pub struct DokanContext {
    pub backend: Arc<dyn RemoteFsBackend>,
    pub handles: HandleTable,
    pub attr_cache: callbacks_metadata::MetadataCache,
    pub generation: u64,
}

impl DokanContext {
    pub fn new(backend: Arc<dyn RemoteFsBackend>, generation: u64) -> Arc<Self> {
        Arc::new(Self {
            backend,
            handles: HandleTable::new(),
            attr_cache: callbacks_metadata::MetadataCache::new(),
            generation,
        })
    }

    #[cfg(test)]
    fn with_attr_cache_ttl(
        backend: Arc<dyn RemoteFsBackend>,
        generation: u64,
        ttl: std::time::Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            handles: HandleTable::new(),
            attr_cache: callbacks_metadata::MetadataCache::with_ttl(ttl),
            generation,
        })
    }
}

/// Dokan 2 文件系统生命周期句柄；持有全部 C 回调所需堆对象，卸载时先关闭原生句柄再清理远程句柄。
pub struct DokanMount {
    pub mount_point: String,
    pub context: Arc<DokanContext>,
    library: Option<ffi::DokanLibrary>,
    native_handle: Option<ffi::DokanHandle>,
    _options: Option<Box<DokanOptions>>,
    _operations: Option<Box<DokanOperations>>,
    _mount_point_wide: Vec<u16>,
    context_raw: Option<*const DokanContext>,
    initialized: bool,
}

// SAFETY: `DokanMount` 仅在 `VirtualDriveManager` 互斥锁保护下移动和释放；
// 传给 Dokan C ABI 的堆对象与宽字符串地址在移动后保持固定，Dokan API 允许跨线程关闭挂载句柄。
unsafe impl Send for DokanMount {}

impl DokanMount {
    /// 创建 Dokan 2 文件系统并注册回调；未安装驱动时返回 `io::ErrorKind::Unsupported`。
    pub fn start(
        mount_point: impl Into<String>,
        backend: Arc<dyn RemoteFsBackend>,
        generation: u64,
    ) -> io::Result<Self> {
        let mount_point = mount_point.into();
        let library = ffi::DokanLibrary::load()
            .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error.to_string()))?;
        let context = DokanContext::new(backend, generation);
        let context_raw = Arc::into_raw(Arc::clone(&context));
        let mount_point_wide = to_wide_null(&mount_point);
        let mut options = Box::new(DokanOptions {
            version: DOKAN_OPTIONS_VERSION,
            single_thread: 0,
            // 启用 Mount Manager，使盘符在当前用户会话中按标准 Dokan 规则注册。
            options: 1 << 6,
            global_context: context_raw as u64,
            mount_point: mount_point_wide.as_ptr(),
            unc_name: ptr::null(),
            timeout: 30_000,
            allocation_unit_size: 4096,
            sector_size: 512,
            volume_security_descriptor_length: 0,
            volume_security_descriptor: [0; ffi::DOKAN_VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE],
        });
        let mut operations = Box::new(dokan_operations());
        if DOKAN_INIT_COUNT.fetch_add(1, Ordering::AcqRel) == 0 {
            // SAFETY: `DokanInit` 必须先于 `DokanCreateFileSystem` 调用，引用计数保证进程内配对初始化。
            unsafe {
                (library.init)();
            }
        }
        let mut native_handle = ptr::null_mut();
        // SAFETY: `options`、`operations`、宽字符串及 `context_raw` 均由返回的 `DokanMount` 持有至句柄关闭后。
        let create_status = unsafe {
            (library.create_file_system)(options.as_mut(), operations.as_mut(), &mut native_handle)
        };
        if create_status != 0 || native_handle.is_null() {
            // SAFETY: 创建失败时 Dokan 未接管 `context_raw`，立即归还 `Arc::into_raw` 引用并回退初始化计数。
            unsafe {
                drop(Arc::from_raw(context_raw));
                if DOKAN_INIT_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
                    (library.shutdown)();
                }
            }
            return Err(io::Error::other(format!(
                "DokanCreateFileSystem 创建虚拟盘失败 (status={create_status})"
            )));
        }
        Ok(Self {
            mount_point,
            context,
            library: Some(library),
            native_handle: Some(native_handle),
            _options: Some(options),
            _operations: Some(operations),
            _mount_point_wide: mount_point_wide,
            context_raw: Some(context_raw),
            initialized: true,
        })
    }

    pub fn is_running(&self) -> bool {
        self.native_handle.is_some()
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if let (Some(library), Some(handle)) = (&self.library, self.native_handle.take()) {
            // SAFETY: `handle` 由 `DokanCreateFileSystem` 返回且经 `take()` 保证只关闭一次。
            unsafe {
                (library.close_handle)(handle);
            }
        }
        let was_initialized = self.initialized;
        self.initialized = false;
        if was_initialized {
            if let Some(library) = &self.library {
                if DOKAN_INIT_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
                    // SAFETY: 所有挂载句柄已关闭，归零时配对调用 `DokanShutdown` 释放全局资源。
                    unsafe {
                        (library.shutdown)();
                    }
                }
            }
        }
        self.context.attr_cache.clear();
        let result = self.context.handles.clear().map(|_| ());
        if let Some(context_raw) = self.context_raw.take() {
            // SAFETY: 释放 `start` 中通过 `Arc::into_raw` 为 Dokan options 保留的额外强引用。
            unsafe {
                drop(Arc::from_raw(context_raw));
            }
        }
        result
    }
}

impl Drop for DokanMount {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

const STATUS_SUCCESS: DokanStatus = 0;
const STATUS_INVALID_PARAMETER: DokanStatus = -1_073_741_811; // 0xC000000D
const STATUS_ACCESS_DENIED: DokanStatus = -1_073_741_790; // 0xC0000022
const STATUS_OBJECT_NAME_NOT_FOUND: DokanStatus = -1_073_741_772; // 0xC0000034
const STATUS_OBJECT_NAME_COLLISION: DokanStatus = -1_073_741_771; // 0xC0000035
const STATUS_FILE_IS_A_DIRECTORY: DokanStatus = -1_073_741_638; // 0xC00000BA
const STATUS_NOT_SUPPORTED: DokanStatus = -1_073_741_637; // 0xC00000BB
const STATUS_DIRECTORY_NOT_EMPTY: DokanStatus = -1_073_741_567; // 0xC0000101
const STATUS_NOT_A_DIRECTORY: DokanStatus = -1_073_741_565; // 0xC0000103

fn dokan_operations() -> DokanOperations {
    DokanOperations {
        zw_create_file: Some(callback_create_file),
        cleanup: Some(callback_cleanup),
        close_file: Some(callback_close_file),
        read_file: Some(callback_read_file),
        write_file: Some(callback_write_file),
        flush_file_buffers: Some(callback_flush_file),
        get_file_information: Some(callback_get_file_information),
        find_files: Some(callback_find_files),
        find_files_with_pattern: Some(callback_find_files_with_pattern),
        delete_file: Some(callback_delete_file),
        delete_directory: Some(callback_delete_directory),
        move_file: Some(callback_move_file),
        set_end_of_file: Some(callback_set_end_of_file),
        set_allocation_size: Some(callback_set_allocation_size),
        get_disk_free_space: Some(callback_get_disk_free_space),
        get_volume_information: Some(callback_get_volume_information),
        mounted: Some(callback_mounted),
        unmounted: Some(callback_unmounted),
        ..DokanOperations::default()
    }
}

unsafe fn context_from_info(file_info: *mut DokanFileInfo) -> Option<Arc<DokanContext>> {
    if file_info.is_null() {
        return None;
    }
    // SAFETY: Dokan 在回调期间保证 `file_info` 有效且指向本次 I/O 对应的 `DokanFileInfo`。
    let options = unsafe { (*file_info).dokan_options };
    if options.is_null() {
        return None;
    }
    // SAFETY: `dokan_options` 在 `DokanMount::stop` 关闭句柄前由 `DokanMount` 保持存活。
    let global_context = unsafe { (*options).global_context };
    if global_context == 0 {
        return None;
    }
    let context = global_context as *const DokanContext;
    // SAFETY: `global_context` 由 `DokanMount::start` 通过 `Arc::into_raw` 创建，先递增计数再构造 `Arc` 不会提前释放。
    unsafe {
        Arc::increment_strong_count(context);
        Some(Arc::from_raw(context))
    }
}

unsafe fn wide_string(pointer: *const u16) -> io::Result<String> {
    if pointer.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Dokan 文件名为空",
        ));
    }
    let mut length = 0usize;
    // SAFETY: Dokan 传入以 NUL 结尾的 UTF-16 路径指针，上限 32_768 字符防止越界扫描。
    while length < 32_768 && unsafe { *pointer.add(length) } != 0 {
        length += 1;
    }
    if length == 32_768 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Dokan 文件名过长",
        ));
    }
    // SAFETY: 前 `length` 个 UTF-16 单元已在上方扫描确认位于有效内存范围内。
    let slice = unsafe { std::slice::from_raw_parts(pointer, length) };
    Ok(String::from_utf16_lossy(slice))
}

fn status_from_error(error: &io::Error) -> DokanStatus {
    match error.kind() {
        io::ErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        io::ErrorKind::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
        io::ErrorKind::PermissionDenied => STATUS_ACCESS_DENIED,
        io::ErrorKind::DirectoryNotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        io::ErrorKind::IsADirectory => STATUS_FILE_IS_A_DIRECTORY,
        io::ErrorKind::NotADirectory => STATUS_NOT_A_DIRECTORY,
        io::ErrorKind::Unsupported => STATUS_NOT_SUPPORTED,
        io::ErrorKind::InvalidInput => STATUS_INVALID_PARAMETER,
        _ => match callbacks_io::win32_error_code(error) {
            2 => STATUS_OBJECT_NAME_NOT_FOUND,
            5 => STATUS_ACCESS_DENIED,
            50 => STATUS_NOT_SUPPORTED,
            145 => STATUS_DIRECTORY_NOT_EMPTY,
            183 => STATUS_OBJECT_NAME_COLLISION,
            _ => STATUS_INVALID_PARAMETER,
        },
    }
}

fn filetime_to_win32(filetime_100ns: i64) -> Win32FileTime {
    Win32FileTime {
        low_date_time: filetime_100ns as u32,
        high_date_time: (filetime_100ns as u64 >> 32) as u32,
    }
}

unsafe extern "system" fn callback_create_file(
    file_name: *const u16,
    _security_context: *mut c_void,
    desired_access: u32,
    _file_attributes: u32,
    _share_access: u32,
    create_disposition: u32,
    create_options: u32,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_name` 为 Dokan 传入的以 NUL 结尾 UTF-16 路径。
        let path = match unsafe { wide_string(file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        let delete_on_close = create_options & 0x0000_1000 != 0;
        let directory_request = create_options & 0x0000_0001 != 0;
        let non_directory_request = create_options & 0x0000_0040 != 0;
        let read_requested =
            desired_access & (0x8000_0000 | 0x0000_0001 | 0x0000_0008 | 0x0000_0080) != 0;
        let write_requested = desired_access
            & (0x4000_0000 | 0x0000_0002 | 0x0000_0004 | 0x0000_0010 | 0x0000_0100)
            != 0;
        let options = RemoteFsOpenOptions {
            read: read_requested,
            write: write_requested,
            create: matches!(
                create_disposition,
                callbacks_io::FILE_SUPERSEDE
                    | callbacks_io::FILE_CREATE
                    | callbacks_io::FILE_OPEN_IF
                    | callbacks_io::FILE_OVERWRITE_IF
            ),
            create_new: create_disposition == callbacks_io::FILE_CREATE,
            truncate: matches!(
                create_disposition,
                callbacks_io::FILE_SUPERSEDE
                    | callbacks_io::FILE_OVERWRITE
                    | callbacks_io::FILE_OVERWRITE_IF
            ),
            delete_on_close,
        };
        match callbacks_io::create_or_open_file(
            &context,
            &path,
            options,
            directory_request,
            non_directory_request,
            create_disposition,
        ) {
            Ok(opened) => {
                if !file_info.is_null() {
                    // SAFETY: 已确认 `file_info` 非空，写回本次打开对应的句柄 ID 与目录/删除标记。
                    unsafe {
                        (*file_info).context = opened.handle;
                        (*file_info).is_directory = u8::from(opened.is_dir);
                        (*file_info).delete_pending = u8::from(delete_on_close);
                    }
                }
                // Dokan 约定对已有对象执行 FILE_SUPERSEDE / FILE_OPEN_IF / FILE_OVERWRITE_IF 时返回
                // STATUS_OBJECT_NAME_COLLISION 提示调用方目标已存在，同时保留有效句柄。
                if opened.existed_before_open
                    && matches!(
                        create_disposition,
                        callbacks_io::FILE_SUPERSEDE
                            | callbacks_io::FILE_OPEN_IF
                            | callbacks_io::FILE_OVERWRITE_IF
                    )
                {
                    STATUS_OBJECT_NAME_COLLISION
                } else {
                    STATUS_SUCCESS
                }
            }
            Err(error) => status_from_error(&error),
        }
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_cleanup(file_name: *const u16, file_info: *mut DokanFileInfo) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return;
        };
        let (handle, delete_pending, is_directory) = if file_info.is_null() {
            (0, false, false)
        } else {
            // SAFETY: 已确认 `file_info` 非空，读取句柄上下文与状态标志。
            unsafe {
                (
                    (*file_info).context,
                    (*file_info).delete_pending != 0,
                    (*file_info).is_directory != 0,
                )
            }
        };
        // SAFETY: `file_name` 为 Dokan 传入的 UTF-16 路径指针，仅作合法性校验。
        let _ = unsafe { wide_string(file_name) };
        let _ = callbacks_lifecycle::cleanup(&context, handle, delete_pending, is_directory);
    }));
}

unsafe extern "system" fn callback_close_file(
    file_name: *const u16,
    file_info: *mut DokanFileInfo,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return;
        };
        let handle = if file_info.is_null() {
            0
        } else {
            // SAFETY: 已确认 `file_info` 非空，读取待释放句柄 ID。
            unsafe { (*file_info).context }
        };
        // SAFETY: `file_name` 为 Dokan 传入的 UTF-16 路径指针，仅作合法性校验。
        let _ = unsafe { wide_string(file_name) };
        let _ = callbacks_lifecycle::close_file(&context, handle);
    }));
}

unsafe extern "system" fn callback_delete_file(
    file_name: *const u16,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且由 Dokan 回调保证在本次调用期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_name` 为 Dokan 传入的以 NUL 结尾 UTF-16 路径。
        let path = match unsafe { wide_string(file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        // SAFETY: `file_info` 非空；Dokan 2 通过 `delete_pending` 传入本次是置位(1)还是撤销(0)删除，回调只读不反向改写。
        let (handle, delete_pending) =
            unsafe { ((*file_info).context, (*file_info).delete_pending != 0) };
        callbacks_lifecycle::check_delete_file(&context, handle, &path, delete_pending)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or_else(|error| status_from_error(&error))
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_delete_directory(
    file_name: *const u16,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且由 Dokan 回调保证在本次调用期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_name` 为 Dokan 传入的以 NUL 结尾 UTF-16 路径。
        let path = match unsafe { wide_string(file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        // SAFETY: `file_info` 非空；Dokan 2 通过 `delete_pending` 传入本次是置位(1)还是撤销(0)删除，回调只读不反向改写。
        let (handle, delete_pending) =
            unsafe { ((*file_info).context, (*file_info).delete_pending != 0) };
        callbacks_lifecycle::check_delete_directory(&context, handle, &path, delete_pending)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or_else(|error| status_from_error(&error))
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_move_file(
    file_name: *const u16,
    new_file_name: *const u16,
    replace_if_existing: i32,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_name` 与 `new_file_name` 为 Dokan 传入的以 NUL 结尾 UTF-16 路径。
        let from = match unsafe { wide_string(file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        // SAFETY: 同上，`new_file_name` 为 Dokan 传入的有效 UTF-16 路径指针。
        let to = match unsafe { wide_string(new_file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        // SAFETY: 已判空，`file_info` 指向本次重命名对应的句柄上下文。
        let handle = unsafe { (*file_info).context };
        callbacks_lifecycle::rename(&context, handle, &from, &to, replace_if_existing != 0)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or_else(|error| status_from_error(&error))
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_read_file(
    _file_name: *const u16,
    buffer: *mut c_void,
    buffer_length: u32,
    read_length: *mut u32,
    offset: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if read_length.is_null()
            || file_info.is_null()
            || offset < 0
            || (buffer_length > 0 && buffer.is_null())
        {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且在本次回调期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        if buffer_length == 0 {
            // SAFETY: 已确认 `read_length` 非空，零长度读取直接返回 0 字节。
            unsafe {
                *read_length = 0;
            }
            return STATUS_SUCCESS;
        }
        // SAFETY: Dokan 保证 `buffer` 指向至少 `buffer_length` 字节的可写缓冲区，`file_info` 非空。
        let (slice, handle) = unsafe {
            (
                std::slice::from_raw_parts_mut(buffer.cast::<u8>(), buffer_length as usize),
                (*file_info).context,
            )
        };
        match callbacks_io::read_file(&context, handle, offset as u64, slice) {
            Ok(length) => {
                // SAFETY: 已确认 `read_length` 非空，写回本次实际读取字节数。
                unsafe {
                    *read_length = length as u32;
                }
                STATUS_SUCCESS
            }
            Err(error) => status_from_error(&error),
        }
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_write_file(
    _file_name: *const u16,
    buffer: *const c_void,
    number_of_bytes_to_write: u32,
    number_of_bytes_written: *mut u32,
    offset: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if number_of_bytes_written.is_null()
            || file_info.is_null()
            || (number_of_bytes_to_write > 0 && buffer.is_null())
        {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且在本次回调期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_info` 非空，读取句柄 ID 与追加写标志。
        let (handle, write_to_end) = unsafe {
            (
                (*file_info).context,
                (*file_info).write_to_end_of_file != 0,
            )
        };
        if !write_to_end && offset < 0 {
            return STATUS_INVALID_PARAMETER;
        }
        let slice = if number_of_bytes_to_write == 0 {
            &[][..]
        } else {
            // SAFETY: 已确认 `number_of_bytes_to_write > 0` 且 `buffer` 非空，Dokan 保证其指向有效可读缓冲区。
            unsafe {
                std::slice::from_raw_parts(buffer.cast::<u8>(), number_of_bytes_to_write as usize)
            }
        };
        let write_offset = if write_to_end { 0 } else { offset as u64 };
        match callbacks_io::write_file(&context, handle, write_offset, write_to_end, slice) {
            Ok(length) => {
                // SAFETY: 已确认 `number_of_bytes_written` 非空，写回本次实际写入字节数。
                unsafe {
                    *number_of_bytes_written = length as u32;
                }
                STATUS_SUCCESS
            }
            Err(error) => status_from_error(&error),
        }
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_flush_file(
    _file_name: *const u16,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且在本次回调期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_info` 非空，读取本次刷新的句柄 ID。
        let handle = unsafe { (*file_info).context };
        callbacks_io::flush_file(&context, handle)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or_else(|error| status_from_error(&error))
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_get_file_information(
    file_name: *const u16,
    information: *mut ByHandleFileInformation,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if information.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_name` 为 Dokan 传入的以 NUL 结尾 UTF-16 路径。
        let path = match unsafe { wide_string(file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        let info = match callbacks_metadata::file_information(&context, &path) {
            Ok(info) => info,
            Err(error) => return status_from_error(&error),
        };
        // SAFETY: 已确认 `information` 非空且指向 Dokan 分配的输出结构体。
        unsafe {
            (*information).file_attributes = info.attributes;
            (*information).creation_time = filetime_to_win32(info.created_time);
            (*information).last_access_time = filetime_to_win32(info.accessed_time);
            (*information).last_write_time = filetime_to_win32(info.write_time);
            (*information).file_size_high = (info.size >> 32) as u32;
            (*information).file_size_low = info.size as u32;
            (*information).number_of_links = 1;
        }
        STATUS_SUCCESS
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_find_files(
    file_name: *const u16,
    fill_find_data: FillFindDataFn,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    // SAFETY: 所有指针均由 Dokan C ABI 传入并在本次回调返回前保持有效。
    unsafe { callback_find_files_inner(file_name, ptr::null(), fill_find_data, file_info) }
}

unsafe extern "system" fn callback_find_files_with_pattern(
    path_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: FillFindDataFn,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    // SAFETY: 所有指针均由 Dokan C ABI 传入并在本次回调返回前保持有效。
    unsafe { callback_find_files_inner(path_name, search_pattern, fill_find_data, file_info) }
}

unsafe fn callback_find_files_inner(
    file_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: FillFindDataFn,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_name` 为 Dokan 传入的以 NUL 结尾 UTF-16 路径。
        let path = match unsafe { wide_string(file_name) } {
            Ok(path) => path,
            Err(error) => return status_from_error(&error),
        };
        let pattern = if search_pattern.is_null() {
            None
        } else {
            // SAFETY: 已判空，`search_pattern` 为 Dokan 传入的 UTF-16 通配符字符串。
            unsafe { wide_string(search_pattern) }.ok()
        };
        let entries = match callbacks_directory::list_directory(&context, &path, pattern.as_deref())
        {
            Ok(entries) => entries,
            Err(error) => return status_from_error(&error),
        };
        for (name, metadata) in entries {
            let info = callbacks_metadata::to_file_information(&metadata);
            // SAFETY: `Win32FindData` 为纯标量 C 布局结构体，全零初始化安全合法。
            let mut data: Win32FindData = unsafe { std::mem::zeroed() };
            data.file_attributes = info.attributes;
            data.creation_time = filetime_to_win32(info.created_time);
            data.last_access_time = filetime_to_win32(info.accessed_time);
            data.last_write_time = filetime_to_win32(info.write_time);
            data.file_size_high = (info.size >> 32) as u32;
            data.file_size_low = info.size as u32;
            let wide_name = to_wide_null(&name);
            let copy_length = wide_name
                .len()
                .saturating_sub(1)
                .min(data.file_name.len() - 1);
            data.file_name[..copy_length].copy_from_slice(&wide_name[..copy_length]);
            // SAFETY: `fill_find_data` 为 Dokan 提供的有效函数指针，`data` 与 `file_info` 在调用期间有效。
            if unsafe { fill_find_data(&mut data, file_info) } != 0 {
                break;
            }
        }
        STATUS_SUCCESS
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_set_end_of_file(
    _file_name: *const u16,
    byte_offset: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if byte_offset < 0 || file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且在本次回调期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_info` 非空，读取待调整长度的句柄 ID。
        let handle = unsafe { (*file_info).context };
        callbacks_io::set_end_of_file(&context, handle, byte_offset as u64)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or_else(|error| status_from_error(&error))
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_set_allocation_size(
    _file_name: *const u16,
    alloc_size: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if alloc_size < 0 || file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 已判空且在本次回调期间有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        // SAFETY: `file_info` 非空，读取待调整分配长度的句柄 ID。
        let handle = unsafe { (*file_info).context };
        callbacks_io::set_allocation_size(&context, handle, alloc_size as u64)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or_else(|error| status_from_error(&error))
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_get_disk_free_space(
    free_bytes_available: *mut u64,
    total_number_of_bytes: *mut u64,
    total_number_of_free_bytes: *mut u64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if free_bytes_available.is_null()
            || total_number_of_bytes.is_null()
            || total_number_of_free_bytes.is_null()
        {
            return STATUS_INVALID_PARAMETER;
        }
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        match callbacks_metadata::disk_space(&context) {
            Ok(space) => {
                // SAFETY: 三个输出指针均已判空且由 Dokan 回调保证可写。
                unsafe {
                    *free_bytes_available = space.free_bytes_available;
                    *total_number_of_bytes = space.total_number_of_bytes;
                    *total_number_of_free_bytes = space.total_number_of_free_bytes;
                }
                STATUS_SUCCESS
            }
            Err(error) => status_from_error(&error),
        }
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_get_volume_information(
    volume_name_buffer: *mut u16,
    volume_name_size: u32,
    volume_serial_number: *mut u32,
    maximum_component_length: *mut u32,
    file_system_flags: *mut u32,
    file_system_name_buffer: *mut u16,
    file_system_name_size: u32,
    _file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if volume_name_buffer.is_null() || file_system_name_buffer.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        let volume = to_wide_null("Xiaomi Remote");
        let filesystem = to_wide_null("XiaomiRemoteFS");
        // SAFETY: `volume_name_buffer` 与 `file_system_name_buffer` 已判空，写入长度严格受容量参数限制。
        unsafe {
            copy_wide(volume_name_buffer, volume_name_size, &volume);
            copy_wide(file_system_name_buffer, file_system_name_size, &filesystem);
        }
        if !volume_serial_number.is_null() {
            // SAFETY: 已确认输出指针非空。
            unsafe {
                *volume_serial_number = 1;
            }
        }
        if !maximum_component_length.is_null() {
            // SAFETY: 已确认输出指针非空。
            unsafe {
                *maximum_component_length = 255;
            }
        }
        if !file_system_flags.is_null() {
            // SAFETY: 已确认输出指针非空。
            unsafe {
                *file_system_flags = 0;
            }
        }
        STATUS_SUCCESS
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_mounted(
    _mount_point: *const u16,
    file_info: *mut DokanFileInfo,
) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        callbacks_lifecycle::mounted(&context)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or(STATUS_INVALID_PARAMETER)
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

unsafe extern "system" fn callback_unmounted(file_info: *mut DokanFileInfo) -> DokanStatus {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `file_info` 由 Dokan 回调提供，在本次调用返回前保持有效。
        let Some(context) = (unsafe { context_from_info(file_info) }) else {
            return STATUS_SUCCESS;
        };
        callbacks_lifecycle::unmounted(&context)
            .map(|_| STATUS_SUCCESS)
            .unwrap_or(STATUS_INVALID_PARAMETER)
    }))
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn copy_wide(destination: *mut u16, capacity: u32, source: &[u16]) {
    if capacity == 0 {
        return;
    }
    let count = source.len().saturating_sub(1).min(capacity as usize - 1);
    // SAFETY: `destination` 由 Dokan 保证具备 `capacity` 个 `u16` 容量，`count < capacity` 留出结尾 NUL 位置。
    unsafe {
        ptr::copy_nonoverlapping(source.as_ptr(), destination, count);
        *destination.add(count) = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    use crate::services::remote_file::backend::{
        LocalMountBackend, RemoteFsDiskSpace, RemoteFsFile, RemoteFsMetadata,
    };

    struct CountingBackend {
        inner: LocalMountBackend,
        stat_calls: AtomicUsize,
    }

    impl CountingBackend {
        fn new(root: &std::path::Path) -> Self {
            Self {
                inner: LocalMountBackend::new(root),
                stat_calls: AtomicUsize::new(0),
            }
        }

        fn reset_stat_calls(&self) {
            self.stat_calls.store(0, Ordering::SeqCst);
        }

        fn stat_calls(&self) -> usize {
            self.stat_calls.load(Ordering::SeqCst)
        }
    }

    impl RemoteFsBackend for CountingBackend {
        fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata> {
            self.stat_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.stat(path)
        }

        fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>> {
            self.inner.list_directory(path)
        }

        fn open(
            &self,
            path: &str,
            options: RemoteFsOpenOptions,
        ) -> io::Result<Box<dyn RemoteFsFile>> {
            self.inner.open(path, options)
        }

        fn create_directory(&self, path: &str) -> io::Result<()> {
            self.inner.create_directory(path)
        }

        fn delete(&self, path: &str, is_dir: bool) -> io::Result<()> {
            self.inner.delete(path, is_dir)
        }

        fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()> {
            self.inner.rename(from, to, replace_existing)
        }

        fn disk_space(&self) -> io::Result<RemoteFsDiskSpace> {
            self.inner.disk_space()
        }
    }

    struct CallbackHarness {
        _root: tempfile::TempDir,
        backend: Arc<CountingBackend>,
        context: Arc<DokanContext>,
        options: Box<DokanOptions>,
        context_raw: *const DokanContext,
    }

    impl CallbackHarness {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let backend = Arc::new(CountingBackend::new(root.path()));
            let context = DokanContext::new(backend.clone(), 1);
            let context_raw = Arc::into_raw(Arc::clone(&context));
            let options = Box::new(DokanOptions {
                version: DOKAN_OPTIONS_VERSION,
                single_thread: 0,
                options: 0,
                global_context: context_raw as u64,
                mount_point: ptr::null(),
                unc_name: ptr::null(),
                timeout: 30_000,
                allocation_unit_size: 4096,
                sector_size: 512,
                volume_security_descriptor_length: 0,
                volume_security_descriptor: [0; ffi::DOKAN_VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE],
            });
            Self {
                _root: root,
                backend,
                context,
                options,
                context_raw,
            }
        }

        fn root_path(&self) -> &std::path::Path {
            self._root.path()
        }

        fn file_info(&mut self) -> DokanFileInfo {
            DokanFileInfo {
                dokan_options: self.options.as_mut(),
                ..DokanFileInfo::default()
            }
        }
    }

    impl Drop for CallbackHarness {
        fn drop(&mut self) {
            let _ = self.context.handles.clear();
            // SAFETY: 归还 `CallbackHarness::new` 中通过 `Arc::into_raw` 持有的测试上下文强引用。
            unsafe {
                drop(Arc::from_raw(self.context_raw));
            }
        }
    }

    thread_local! {
        static FOUND_NAMES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn collect_find_data(
        find_data: *mut Win32FindData,
        file_info: *mut DokanFileInfo,
    ) -> i32 {
        assert!(!find_data.is_null());
        assert!(!file_info.is_null());
        // SAFETY: 测试回调收到由 `callback_find_files_inner` 构造的有效 `Win32FindData` 指针。
        let name = unsafe { wide_string((*find_data).file_name.as_ptr()) }.unwrap();
        FOUND_NAMES.with(|list| list.borrow_mut().push(name));
        0
    }

    #[test]
    fn find_files_and_find_files_with_pattern_match_dokan2_abi_and_wildcards() {
        let mut harness = CallbackHarness::new();
        fs::create_dir(harness.root_path().join("Download")).unwrap();
        fs::write(harness.root_path().join("README"), b"hi").unwrap();
        fs::write(harness.root_path().join("照片一.jpg"), b"img").unwrap();
        fs::write(harness.root_path().join("照片一二.jpg"), b"img2").unwrap();

        let ops = dokan_operations();
        let find_files = ops.find_files.unwrap();
        let find_with_pattern = ops.find_files_with_pattern.unwrap();
        let root_wide = to_wide_null("\\");

        FOUND_NAMES.with(|list| list.borrow_mut().clear());
        let mut info = harness.file_info();
        // SAFETY: 测试中传入有效 UTF-16 路径、回调与 `DokanFileInfo` 指针，且 `harness` 保持 `options` 存活。
        let status = unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut info) };
        assert_eq!(status, STATUS_SUCCESS);
        let all = FOUND_NAMES.with(|list| list.borrow().clone());
        assert_eq!(all.len(), 4);

        FOUND_NAMES.with(|list| list.borrow_mut().clear());
        let star_dot_star = to_wide_null("*.*");
        let mut info = harness.file_info();
        // SAFETY: 测试中传入有效 UTF-16 路径、通配符与 `DokanFileInfo` 指针。
        let status = unsafe {
            find_with_pattern(
                root_wide.as_ptr(),
                star_dot_star.as_ptr(),
                collect_find_data,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        let matched_all = FOUND_NAMES.with(|list| list.borrow().clone());
        assert!(matched_all.contains(&"Download".to_string()));
        assert!(matched_all.contains(&"README".to_string()));

        FOUND_NAMES.with(|list| list.borrow_mut().clear());
        let cn_pattern = to_wide_null("照片?.jpg");
        let mut info = harness.file_info();
        // SAFETY: 测试中传入有效 UTF-16 路径、通配符与 `DokanFileInfo` 指针。
        let status = unsafe {
            find_with_pattern(
                root_wide.as_ptr(),
                cn_pattern.as_ptr(),
                collect_find_data,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        let matched_cn = FOUND_NAMES.with(|list| list.borrow().clone());
        assert_eq!(matched_cn, vec!["照片一.jpg".to_string()]);
    }

    #[test]
    fn delete_directory_checks_empty_and_respects_set_and_cancel_disposition() {
        let mut harness = CallbackHarness::new();
        fs::create_dir(harness.root_path().join("NonEmpty")).unwrap();
        fs::write(harness.root_path().join("NonEmpty/a.txt"), b"x").unwrap();
        fs::create_dir(harness.root_path().join("EmptyDir")).unwrap();

        let ops = dokan_operations();
        let create_file = ops.zw_create_file.unwrap();
        let delete_dir = ops.delete_directory.unwrap();
        let cleanup = ops.cleanup.unwrap();
        let close_file = ops.close_file.unwrap();

        // 1. 非空目录置位删除必须返回 STATUS_DIRECTORY_NOT_EMPTY
        let non_empty_wide = to_wide_null("\\NonEmpty");
        let mut info = harness.file_info();
        // SAFETY: 测试中传入有效路径与 `DokanFileInfo` 指针。
        let status = unsafe {
            create_file(
                non_empty_wide.as_ptr(),
                ptr::null_mut(),
                0x0001_0000,
                0,
                0,
                1, // FILE_OPEN
                0x0000_0001,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        info.delete_pending = 1;
        // SAFETY: 测试中传入有效路径与已打开的 `DokanFileInfo` 指针。
        let del_status = unsafe { delete_dir(non_empty_wide.as_ptr(), &mut info) };
        assert_eq!(del_status, STATUS_DIRECTORY_NOT_EMPTY);
        // SAFETY: 测试中清理已打开目录句柄。
        unsafe { close_file(non_empty_wide.as_ptr(), &mut info) };

        // 2. 空目录先置位(1)再撤销(0)，回调不得反向写回 delete_pending=1，Cleanup 后目录仍保留
        let empty_wide = to_wide_null("\\EmptyDir");
        let mut info = harness.file_info();
        // SAFETY: 测试中打开空目录句柄。
        let status = unsafe {
            create_file(
                empty_wide.as_ptr(),
                ptr::null_mut(),
                0x0001_0000,
                0,
                0,
                1,
                0x0000_0001,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        info.delete_pending = 1;
        // SAFETY: 测试中置位空目录待删除。
        assert_eq!(unsafe { delete_dir(empty_wide.as_ptr(), &mut info) }, STATUS_SUCCESS);
        assert_eq!(
            harness.context.handles.snapshot_path_and_delete(info.context),
            Some(("/sdcard/EmptyDir".to_string(), true))
        );
        info.delete_pending = 0;
        // SAFETY: 测试中撤销空目录待删除。
        assert_eq!(unsafe { delete_dir(empty_wide.as_ptr(), &mut info) }, STATUS_SUCCESS);
        assert_eq!(info.delete_pending, 0, "撤销删除时回调不得把 delete_pending 改回 1");
        assert_eq!(
            harness.context.handles.snapshot_path_and_delete(info.context),
            Some(("/sdcard/EmptyDir".to_string(), false))
        );
        // SAFETY: 测试中执行 Cleanup 与 CloseFile。
        unsafe {
            cleanup(empty_wide.as_ptr(), &mut info);
            close_file(empty_wide.as_ptr(), &mut info);
        }
        assert!(harness.root_path().join("EmptyDir").exists());
    }

    #[test]
    fn write_file_handles_write_to_end_of_file_and_set_allocation_size_preserves_eof() {
        let mut harness = CallbackHarness::new();
        let ops = dokan_operations();
        let create_file = ops.zw_create_file.unwrap();
        let write_file = ops.write_file.unwrap();
        let set_alloc = ops.set_allocation_size.unwrap();
        let close_file = ops.close_file.unwrap();

        let file_wide = to_wide_null("\\append.txt");
        let mut info = harness.file_info();
        // SAFETY: 测试中新建可读写文件。
        let status = unsafe {
            create_file(
                file_wide.as_ptr(),
                ptr::null_mut(),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                0,
                0,
                callbacks_io::FILE_CREATE,
                0,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);

        // 普通写初始内容
        let mut written = 0u32;
        let part1 = b"hello";
        // SAFETY: 测试中向已打开句柄写入有效字节切片。
        let status = unsafe {
            write_file(
                file_wide.as_ptr(),
                part1.as_ptr().cast(),
                part1.len() as u32,
                &mut written,
                0,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(written, 5);

        // 预分配大于当前 EOF 时不得拉大逻辑 EOF
        // SAFETY: 测试中调用 SetAllocationSize 预分配 4096 字节。
        assert_eq!(unsafe { set_alloc(file_wide.as_ptr(), 4096, &mut info) }, STATUS_SUCCESS);

        // 非追加写传入负偏移必须被拒绝
        info.write_to_end_of_file = 0;
        // SAFETY: 测试中验证非追加写负偏移返回 STATUS_INVALID_PARAMETER。
        let status = unsafe {
            write_file(
                file_wide.as_ptr(),
                b"!".as_ptr().cast(),
                1,
                &mut written,
                -1,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_INVALID_PARAMETER);

        // 追加写传 offset = -1 与 offset = 0 均应追加在 "hello" 末尾
        info.write_to_end_of_file = 1;
        // SAFETY: 测试中以 offset=-1 执行追加写。
        let status = unsafe {
            write_file(
                file_wide.as_ptr(),
                b"-world".as_ptr().cast(),
                6,
                &mut written,
                -1,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(written, 6);

        // SAFETY: 测试中以 offset=0 执行追加写。
        let status = unsafe {
            write_file(
                file_wide.as_ptr(),
                b"!".as_ptr().cast(),
                1,
                &mut written,
                0,
                &mut info,
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(fs::read(harness.root_path().join("append.txt")).unwrap(), b"hello-world!");

        // SetAllocationSize 小于当前 EOF 时截断文件
        // SAFETY: 测试中截断分配长度到 5 字节。
        assert_eq!(unsafe { set_alloc(file_wide.as_ptr(), 5, &mut info) }, STATUS_SUCCESS);
        assert_eq!(fs::read(harness.root_path().join("append.txt")).unwrap(), b"hello");

        // SAFETY: 测试中关闭文件句柄。
        unsafe { close_file(file_wide.as_ptr(), &mut info) };
    }

    #[test]
    fn move_file_updates_handle_table_path_for_subsequent_cleanup_delete() {
        let mut harness = CallbackHarness::new();
        fs::write(harness.root_path().join("old.txt"), b"data").unwrap();

        let ops = dokan_operations();
        let create_file = ops.zw_create_file.unwrap();
        let move_file = ops.move_file.unwrap();
        let delete_file = ops.delete_file.unwrap();
        let cleanup = ops.cleanup.unwrap();
        let close_file = ops.close_file.unwrap();

        let old_wide = to_wide_null("\\old.txt");
        let new_wide = to_wide_null("\\new.txt");
        let mut info = harness.file_info();
        // SAFETY: 测试中打开待重命名文件。
        assert_eq!(
            unsafe {
                create_file(
                    old_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8001_0000,
                    0,
                    0,
                    1,
                    0,
                    &mut info,
                )
            },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中经 MoveFile 将已打开句柄重命名为 new.txt。
        assert_eq!(
            unsafe { move_file(old_wide.as_ptr(), new_wide.as_ptr(), 0, &mut info) },
            STATUS_SUCCESS
        );
        assert_eq!(
            harness.context.handles.snapshot_path_and_delete(info.context),
            Some(("/sdcard/new.txt".to_string(), false))
        );

        // 改名后置位 delete_pending 并在 Cleanup 删除，应删除新路径
        info.delete_pending = 1;
        // SAFETY: 测试中置位待删除并执行 Cleanup/CloseFile。
        assert_eq!(unsafe { delete_file(new_wide.as_ptr(), &mut info) }, STATUS_SUCCESS);
        // SAFETY: 测试中执行 Cleanup 与 CloseFile 删除重命名后的新路径。
        unsafe {
            cleanup(new_wide.as_ptr(), &mut info);
            close_file(new_wide.as_ptr(), &mut info);
        }
        assert!(!harness.root_path().join("old.txt").exists());
        assert!(!harness.root_path().join("new.txt").exists());
    }

    #[test]
    fn create_file_performs_at_most_one_stat_per_open_or_create() {
        let mut harness = CallbackHarness::new();
        let ops = dokan_operations();
        let create_file = ops.zw_create_file.unwrap();
        let close_file = ops.close_file.unwrap();

        // 1. 新建目录：仅 1 次 stat
        let dir_wide = to_wide_null("\\Docs");
        let mut info = harness.file_info();
        harness.backend.reset_stat_calls();
        // SAFETY: 测试中创建新目录。
        assert_eq!(
            unsafe {
                create_file(
                    dir_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8000_0000,
                    0,
                    0,
                    callbacks_io::FILE_CREATE,
                    0x0000_0001,
                    &mut info,
                )
            },
            STATUS_SUCCESS
        );
        assert_eq!(harness.backend.stat_calls(), 1);
        assert_eq!(info.is_directory, 1);
        // SAFETY: 测试中关闭目录句柄。
        unsafe { close_file(dir_wide.as_ptr(), &mut info) };

        // 2. 打开已有目录：仅 1 次 stat
        let mut info = harness.file_info();
        harness.backend.reset_stat_calls();
        // SAFETY: 测试中打开已有目录。
        assert_eq!(
            unsafe {
                create_file(
                    dir_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8000_0000,
                    0,
                    0,
                    1,
                    0x0000_0001,
                    &mut info,
                )
            },
            STATUS_SUCCESS
        );
        assert_eq!(harness.backend.stat_calls(), 1);
        // SAFETY: 测试中关闭目录句柄。
        unsafe { close_file(dir_wide.as_ptr(), &mut info) };

        // 3. 新建文件：仅 1 次 stat
        let file_wide = to_wide_null("\\Docs\\a.txt");
        let mut info = harness.file_info();
        harness.backend.reset_stat_calls();
        // SAFETY: 测试中新建文件。
        assert_eq!(
            unsafe {
                create_file(
                    file_wide.as_ptr(),
                    ptr::null_mut(),
                    0xC000_0000,
                    0,
                    0,
                    callbacks_io::FILE_CREATE,
                    0,
                    &mut info,
                )
            },
            STATUS_SUCCESS
        );
        assert_eq!(harness.backend.stat_calls(), 1);
        assert_eq!(info.is_directory, 0);
        // SAFETY: 测试中关闭文件句柄。
        unsafe { close_file(file_wide.as_ptr(), &mut info) };

        // 4. 打开已有文件：仅 1 次 stat
        let mut info = harness.file_info();
        harness.backend.reset_stat_calls();
        // SAFETY: 测试中打开已有文件。
        assert_eq!(
            unsafe {
                create_file(
                    file_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8000_0000,
                    0,
                    0,
                    1,
                    0,
                    &mut info,
                )
            },
            STATUS_SUCCESS
        );
        assert_eq!(harness.backend.stat_calls(), 1);
        // SAFETY: 测试中关闭文件句柄。
        unsafe { close_file(file_wide.as_ptr(), &mut info) };
    }

    #[test]
    fn inflight_read_allows_concurrent_rename_delete_pending_cleanup_and_unmounted() {
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;

        struct Gate {
            state: Mutex<(bool, bool)>,
            cv: Condvar,
        }

        impl Gate {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    state: Mutex::new((false, false)),
                    cv: Condvar::new(),
                })
            }

            fn enter_and_wait(&self) {
                let mut guard = self.state.lock().unwrap();
                guard.0 = true;
                self.cv.notify_all();
                while !guard.1 {
                    guard = self.cv.wait(guard).unwrap();
                }
            }

            fn wait_entered(&self) {
                let mut guard = self.state.lock().unwrap();
                let timeout = Duration::from_secs(5);
                while !guard.0 {
                    let (next, res) = self.cv.wait_timeout(guard, timeout).unwrap();
                    guard = next;
                    assert!(!res.timed_out(), "等待句柄 A 进入读回调超时");
                }
            }

            fn release(&self) {
                let mut guard = self.state.lock().unwrap();
                guard.1 = true;
                self.cv.notify_all();
            }
        }

        struct GatedFile {
            inner: Box<dyn RemoteFsFile>,
            gate: Option<Arc<Gate>>,
        }

        impl RemoteFsFile for GatedFile {
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
                if let Some(gate) = self.gate.take() {
                    gate.enter_and_wait();
                }
                self.inner.read_at(offset, buf)
            }

            fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<usize> {
                self.inner.write_at(offset, data)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.inner.flush()
            }

            fn len(&self) -> io::Result<u64> {
                self.inner.len()
            }

            fn set_len(&mut self, size: u64) -> io::Result<()> {
                self.inner.set_len(size)
            }

            fn mark_delete_on_close(&mut self) -> io::Result<()> {
                self.inner.mark_delete_on_close()
            }
        }

        struct GatedBackend {
            inner: LocalMountBackend,
            target_path: String,
            gate: Mutex<Option<Arc<Gate>>>,
        }

        impl RemoteFsBackend for GatedBackend {
            fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata> {
                self.inner.stat(path)
            }

            fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>> {
                self.inner.list_directory(path)
            }

            fn open(
                &self,
                path: &str,
                options: RemoteFsOpenOptions,
            ) -> io::Result<Box<dyn RemoteFsFile>> {
                let file = self.inner.open(path, options)?;
                let gate = if path == self.target_path {
                    self.gate.lock().unwrap().take()
                } else {
                    None
                };
                Ok(Box::new(GatedFile { inner: file, gate }))
            }

            fn create_directory(&self, path: &str) -> io::Result<()> {
                self.inner.create_directory(path)
            }

            fn delete(&self, path: &str, is_dir: bool) -> io::Result<()> {
                self.inner.delete(path, is_dir)
            }

            fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()> {
                self.inner.rename(from, to, replace_existing)
            }

            fn disk_space(&self) -> io::Result<RemoteFsDiskSpace> {
                self.inner.disk_space()
            }
        }

        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("slow.txt"), b"slow-data").unwrap();
        fs::write(root.path().join("fast.txt"), b"fast-data").unwrap();

        // 场景 A：读写期间执行 rename + delete_pending + cleanup，不阻塞独立句柄且按最新路径删除。
        let gate_a = Gate::new();
        let backend = Arc::new(GatedBackend {
            inner: LocalMountBackend::new(root.path()),
            target_path: "/sdcard/slow.txt".into(),
            gate: Mutex::new(Some(Arc::clone(&gate_a))),
        });
        let context = DokanContext::new(backend.clone(), 1);
        let open_rw = RemoteFsOpenOptions {
            read: true,
            write: true,
            create: false,
            create_new: false,
            truncate: false,
            delete_on_close: false,
        };
        let slow = callbacks_io::create_or_open_file(&context, "\\slow.txt", open_rw, false, false, 1).unwrap();
        let fast = callbacks_io::create_or_open_file(&context, "\\fast.txt", open_rw, false, false, 1).unwrap();

        let ctx_reader = Arc::clone(&context);
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 9];
            let n = callbacks_io::read_file(&ctx_reader, slow.handle, 0, &mut buf).unwrap();
            buf[..n].to_vec()
        });
        gate_a.wait_entered();

        // 慢句柄暂停期间：快句柄读写与刷新、慢句柄 rename 与 delete_pending 均立即成功。
        let mut fast_buf = [0u8; 9];
        assert_eq!(
            callbacks_io::read_file(&context, fast.handle, 0, &mut fast_buf).unwrap(),
            9
        );
        assert_eq!(&fast_buf, b"fast-data");
        callbacks_io::flush_file(&context, fast.handle).unwrap();

        callbacks_lifecycle::rename(&context, slow.handle, "\\slow.txt", "\\renamed.txt", false)
            .unwrap();
        callbacks_lifecycle::check_delete_file(&context, slow.handle, "\\renamed.txt", true)
            .unwrap();
        assert_eq!(
            context.handles.snapshot_path_and_delete(slow.handle),
            Some(("/sdcard/renamed.txt".into(), true))
        );

        let ctx_cleanup = Arc::clone(&context);
        let cleanup_thread = std::thread::spawn(move || {
            callbacks_lifecycle::cleanup(&ctx_cleanup, slow.handle, true, false).unwrap();
            callbacks_lifecycle::close_file(&ctx_cleanup, slow.handle).unwrap();
        });

        gate_a.release();
        assert_eq!(reader.join().unwrap(), b"slow-data");
        cleanup_thread.join().unwrap();
        assert!(!root.path().join("slow.txt").exists());
        assert!(!root.path().join("renamed.txt").exists());
        assert!(root.path().join("fast.txt").exists());

        // 场景 B：读写期间触发 unmounted（clear）不死锁，且后续 cleanup/close_file 幂等安全。
        fs::write(root.path().join("slow.txt"), b"unmount-1").unwrap();
        let gate_b = Gate::new();
        *backend.gate.lock().unwrap() = Some(Arc::clone(&gate_b));
        let slow2 = callbacks_io::create_or_open_file(&context, "\\slow.txt", open_rw, false, false, 1).unwrap();

        let ctx_reader2 = Arc::clone(&context);
        let reader2 = std::thread::spawn(move || {
            let mut buf = [0u8; 9];
            let n = callbacks_io::read_file(&ctx_reader2, slow2.handle, 0, &mut buf).unwrap();
            buf[..n].to_vec()
        });
        gate_b.wait_entered();

        let ctx_unmount = Arc::clone(&context);
        let unmounter = std::thread::spawn(move || {
            callbacks_lifecycle::unmounted(&ctx_unmount).unwrap();
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while context.handles.snapshot_path_and_delete(slow2.handle).is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }

        gate_b.release();
        assert_eq!(reader2.join().unwrap(), b"unmount-1");
        unmounter.join().unwrap();

        // unmounted 之后重复 cleanup / close_file 幂等安全，读写返回 NotFound。
        callbacks_lifecycle::cleanup(&context, slow2.handle, true, false).unwrap();
        callbacks_lifecycle::close_file(&context, slow2.handle).unwrap();
        callbacks_lifecycle::close_file(&context, fast.handle).unwrap();
        assert_eq!(
            callbacks_io::flush_file(&context, slow2.handle)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn directory_listing_reuses_cached_attrs_for_file_info_and_readonly_open() {
        let mut harness = CallbackHarness::new();
        fs::create_dir(harness.root_path().join("Photos")).unwrap();
        fs::write(harness.root_path().join("alpha.txt"), b"hello").unwrap();
        fs::write(harness.root_path().join("beta.bin"), b"0123456789").unwrap();

        let ops = dokan_operations();
        let find_files = ops.find_files.unwrap();
        let get_info = ops.get_file_information.unwrap();
        let create_file = ops.zw_create_file.unwrap();
        let close_file = ops.close_file.unwrap();

        // 1. 枚举根目录，填充全部直属子项的属性缓存。
        let root_wide = to_wide_null("\\");
        FOUND_NAMES.with(|list| list.borrow_mut().clear());
        let mut info = harness.file_info();
        // SAFETY: 测试中传入有效 UTF-16 路径、回调与 `DokanFileInfo` 指针。
        assert_eq!(
            unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut info) },
            STATUS_SUCCESS
        );

        // 2. 对全部子项执行 GetFileInformation 与只读 ZwCreateFile，stat 增量必须为 0。
        harness.backend.reset_stat_calls();
        for (rel_path, expected_size, is_dir) in [
            ("\\Photos", 0u64, true),
            ("\\alpha.txt", 5u64, false),
            ("\\beta.bin", 10u64, false),
        ] {
            let wide = to_wide_null(rel_path);
            let mut file_info = harness.file_info();
            // SAFETY: `ByHandleFileInformation` 为纯标量 C 布局结构体，全零初始化安全。
            let mut by_handle: ByHandleFileInformation = unsafe { std::mem::zeroed() };
            // SAFETY: 测试中传入有效 UTF-16 路径与输出结构体指针。
            assert_eq!(
                unsafe { get_info(wide.as_ptr(), &mut by_handle, &mut file_info) },
                STATUS_SUCCESS
            );
            let size = ((by_handle.file_size_high as u64) << 32) | (by_handle.file_size_low as u64);
            if !is_dir {
                assert_eq!(size, expected_size);
            }

            let mut open_info = harness.file_info();
            let create_opts = if is_dir { 0x0000_0001 } else { 0x0000_0040 };
            // SAFETY: 测试中以只读 FILE_OPEN 打开已缓存项。
            assert_eq!(
                unsafe {
                    create_file(
                        wide.as_ptr(),
                        ptr::null_mut(),
                        0x8000_0000, // GENERIC_READ
                        0,
                        0,
                        1, // FILE_OPEN
                        create_opts,
                        &mut open_info,
                    )
                },
                STATUS_SUCCESS
            );
            assert_eq!(open_info.is_directory, u8::from(is_dir));
            // SAFETY: 测试中关闭已打开句柄。
            unsafe { close_file(wide.as_ptr(), &mut open_info) };
        }
        assert_eq!(harness.backend.stat_calls(), 0);

        // 3. 若底层文件已被外部删除，按缓存打开失败时必须立即失效该路径缓存。
        fs::remove_file(harness.root_path().join("beta.bin")).unwrap();
        let beta_wide = to_wide_null("\\beta.bin");
        let mut open_info = harness.file_info();
        // SAFETY: 测试中尝试打开已被外部删除的缓存文件。
        assert_eq!(
            unsafe {
                create_file(
                    beta_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8000_0000,
                    0,
                    0,
                    1,
                    0x0000_0040,
                    &mut open_info,
                )
            },
            STATUS_OBJECT_NAME_NOT_FOUND
        );
        assert!(harness.context.attr_cache.get("/sdcard/beta.bin").is_none());
    }

    #[test]
    fn write_set_eof_and_set_allocation_invalidate_cached_file_size() {
        let mut harness = CallbackHarness::new();
        fs::write(harness.root_path().join("note.txt"), b"init").unwrap();

        let ops = dokan_operations();
        let find_files = ops.find_files.unwrap();
        let create_file = ops.zw_create_file.unwrap();
        let write_file = ops.write_file.unwrap();
        let set_eof = ops.set_end_of_file.unwrap();
        let set_alloc = ops.set_allocation_size.unwrap();
        let get_info = ops.get_file_information.unwrap();
        let close_file = ops.close_file.unwrap();

        let root_wide = to_wide_null("\\");
        let note_wide = to_wide_null("\\note.txt");

        let query_size = |harness: &mut CallbackHarness| -> u64 {
            let mut file_info = harness.file_info();
            // SAFETY: `ByHandleFileInformation` 为纯标量结构体。
            let mut by_handle: ByHandleFileInformation = unsafe { std::mem::zeroed() };
            // SAFETY: 测试中查询文件属性。
            assert_eq!(
                unsafe { get_info(note_wide.as_ptr(), &mut by_handle, &mut file_info) },
                STATUS_SUCCESS
            );
            ((by_handle.file_size_high as u64) << 32) | (by_handle.file_size_low as u64)
        };

        // 打开可写句柄
        let mut rw_info = harness.file_info();
        // SAFETY: 测试中以读写模式打开文件。
        assert_eq!(
            unsafe {
                create_file(
                    note_wide.as_ptr(),
                    ptr::null_mut(),
                    0xC000_0000,
                    0,
                    0,
                    1,
                    0,
                    &mut rw_info,
                )
            },
            STATUS_SUCCESS
        );

        // 1. 枚举填充缓存（size=4），写入后缓存失效并返回最新大小（size=11）。
        let mut enum_info = harness.file_info();
        // SAFETY: 测试中枚举目录填充属性缓存。
        assert_eq!(
            unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut enum_info) },
            STATUS_SUCCESS
        );
        let mut written = 0u32;
        let payload = b"hello-world";
        // SAFETY: 测试中写入 11 字节。
        assert_eq!(
            unsafe {
                write_file(
                    note_wide.as_ptr(),
                    payload.as_ptr().cast(),
                    payload.len() as u32,
                    &mut written,
                    0,
                    &mut rw_info,
                )
            },
            STATUS_SUCCESS
        );
        assert_eq!(query_size(&mut harness), 11);

        // 2. 重新枚举缓存（size=11），set_end_of_file 截断到 7 后缓存失效并返回 7。
        let mut enum_info = harness.file_info();
        // SAFETY: 测试中重新枚举目录填充属性缓存。
        assert_eq!(
            unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut enum_info) },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中通过 SetEndOfFile 截断到 7 字节。
        assert_eq!(unsafe { set_eof(note_wide.as_ptr(), 7, &mut rw_info) }, STATUS_SUCCESS);
        assert_eq!(query_size(&mut harness), 7);

        // 3. 重新枚举缓存（size=7），set_allocation_size 截断到 3 后缓存失效并返回 3。
        let mut enum_info = harness.file_info();
        // SAFETY: 测试中重新枚举目录填充属性缓存。
        assert_eq!(
            unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut enum_info) },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中通过 SetAllocationSize 截断到 3 字节。
        assert_eq!(unsafe { set_alloc(note_wide.as_ptr(), 3, &mut rw_info) }, STATUS_SUCCESS);
        assert_eq!(query_size(&mut harness), 3);

        // SAFETY: 测试中关闭读写句柄。
        unsafe { close_file(note_wide.as_ptr(), &mut rw_info) };
    }

    #[test]
    fn move_file_invalidates_old_new_and_descendant_cached_paths() {
        let mut harness = CallbackHarness::new();
        fs::write(harness.root_path().join("src.txt"), b"v1").unwrap();
        fs::create_dir(harness.root_path().join("FolderA")).unwrap();
        fs::write(harness.root_path().join("FolderA/child.txt"), b"child-v1").unwrap();

        let ops = dokan_operations();
        let find_files = ops.find_files.unwrap();
        let create_file = ops.zw_create_file.unwrap();
        let move_file = ops.move_file.unwrap();
        let get_info = ops.get_file_information.unwrap();
        let close_file = ops.close_file.unwrap();

        // 枚举根目录与 FolderA，填满文件、目录及子文件缓存。
        for dir in ["\\", "\\FolderA"] {
            let wide = to_wide_null(dir);
            let mut info = harness.file_info();
            // SAFETY: 测试中枚举目录填充属性缓存。
            assert_eq!(
                unsafe { find_files(wide.as_ptr(), collect_find_data, &mut info) },
                STATUS_SUCCESS
            );
        }
        assert!(harness.context.attr_cache.get("/sdcard/src.txt").is_some());
        assert!(harness.context.attr_cache.get("/sdcard/FolderA").is_some());
        assert!(harness.context.attr_cache.get("/sdcard/FolderA/child.txt").is_some());

        // 1. 单文件改名：旧路径与新路径缓存均失效。
        let src_wide = to_wide_null("\\src.txt");
        let dst_wide = to_wide_null("\\dst.txt");
        let mut info = harness.file_info();
        // SAFETY: 测试中打开待改名文件。
        assert_eq!(
            unsafe { create_file(src_wide.as_ptr(), ptr::null_mut(), 0x8001_0000, 0, 0, 1, 0, &mut info) },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中重命名文件。
        assert_eq!(
            unsafe { move_file(src_wide.as_ptr(), dst_wide.as_ptr(), 0, &mut info) },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中关闭句柄。
        unsafe { close_file(dst_wide.as_ptr(), &mut info) };

        assert!(harness.context.attr_cache.get("/sdcard/src.txt").is_none());
        assert!(harness.context.attr_cache.get("/sdcard/dst.txt").is_none());
        // SAFETY: `ByHandleFileInformation` 为纯标量结构体。
        let mut by_handle: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        let mut query_info = harness.file_info();
        // SAFETY: 测试中确认旧路径查询回源并返回 NotFound。
        assert_eq!(
            unsafe { get_info(src_wide.as_ptr(), &mut by_handle, &mut query_info) },
            STATUS_OBJECT_NAME_NOT_FOUND
        );

        // 2. 含子文件的目录改名：旧目录、新目录及后代子文件路径全部失效。
        let folder_a_wide = to_wide_null("\\FolderA");
        let folder_b_wide = to_wide_null("\\FolderB");
        let mut dir_info = harness.file_info();
        // SAFETY: 测试中打开待改名目录。
        assert_eq!(
            unsafe {
                create_file(
                    folder_a_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8001_0000,
                    0,
                    0,
                    1,
                    0x0000_0001,
                    &mut dir_info,
                )
            },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中重命名目录。
        assert_eq!(
            unsafe { move_file(folder_a_wide.as_ptr(), folder_b_wide.as_ptr(), 0, &mut dir_info) },
            STATUS_SUCCESS
        );
        // SAFETY: 测试中关闭目录句柄。
        unsafe { close_file(folder_b_wide.as_ptr(), &mut dir_info) };

        assert!(harness.context.attr_cache.get("/sdcard/FolderA").is_none());
        assert!(harness.context.attr_cache.get("/sdcard/FolderA/child.txt").is_none());
        assert!(harness.context.attr_cache.get("/sdcard/FolderB").is_none());
        let old_child_wide = to_wide_null("\\FolderA\\child.txt");
        let mut query_info = harness.file_info();
        // SAFETY: 测试中确认旧后代路径返回 NotFound。
        assert_eq!(
            unsafe { get_info(old_child_wide.as_ptr(), &mut by_handle, &mut query_info) },
            STATUS_OBJECT_NAME_NOT_FOUND
        );
    }

    #[test]
    fn delete_file_and_directory_cleanup_invalidate_attr_cache() {
        let mut harness = CallbackHarness::new();
        fs::write(harness.root_path().join("obsolete.txt"), b"bye").unwrap();
        fs::create_dir(harness.root_path().join("EmptyFolder")).unwrap();

        let ops = dokan_operations();
        let find_files = ops.find_files.unwrap();
        let create_file = ops.zw_create_file.unwrap();
        let delete_file = ops.delete_file.unwrap();
        let delete_dir = ops.delete_directory.unwrap();
        let cleanup = ops.cleanup.unwrap();
        let close_file = ops.close_file.unwrap();
        let get_info = ops.get_file_information.unwrap();

        let root_wide = to_wide_null("\\");
        let mut enum_info = harness.file_info();
        // SAFETY: 测试中枚举目录填充属性缓存。
        assert_eq!(
            unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut enum_info) },
            STATUS_SUCCESS
        );

        // 1. 删除文件后缓存失效，GetFileInformation 返回 NotFound。
        let file_wide = to_wide_null("\\obsolete.txt");
        let mut info = harness.file_info();
        // SAFETY: 测试中打开待删文件。
        assert_eq!(
            unsafe { create_file(file_wide.as_ptr(), ptr::null_mut(), 0x8001_0000, 0, 0, 1, 0, &mut info) },
            STATUS_SUCCESS
        );
        info.delete_pending = 1;
        // SAFETY: 测试中置位删除并执行 Cleanup/CloseFile。
        assert_eq!(unsafe { delete_file(file_wide.as_ptr(), &mut info) }, STATUS_SUCCESS);
        // SAFETY: 测试中执行 Cleanup 与 CloseFile。
        unsafe {
            cleanup(file_wide.as_ptr(), &mut info);
            close_file(file_wide.as_ptr(), &mut info);
        }
        // SAFETY: `ByHandleFileInformation` 为纯标量结构体。
        let mut by_handle: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        let mut query_info = harness.file_info();
        // SAFETY: 测试中查询已删除文件属性。
        assert_eq!(
            unsafe { get_info(file_wide.as_ptr(), &mut by_handle, &mut query_info) },
            STATUS_OBJECT_NAME_NOT_FOUND
        );

        // 2. 删除空目录后缓存失效，GetFileInformation 返回 NotFound。
        let dir_wide = to_wide_null("\\EmptyFolder");
        let mut dir_info = harness.file_info();
        // SAFETY: 测试中打开待删空目录。
        assert_eq!(
            unsafe {
                create_file(
                    dir_wide.as_ptr(),
                    ptr::null_mut(),
                    0x8001_0000,
                    0,
                    0,
                    1,
                    0x0000_0001,
                    &mut dir_info,
                )
            },
            STATUS_SUCCESS
        );
        dir_info.delete_pending = 1;
        // SAFETY: 测试中置位目录删除并执行 Cleanup/CloseFile。
        assert_eq!(unsafe { delete_dir(dir_wide.as_ptr(), &mut dir_info) }, STATUS_SUCCESS);
        // SAFETY: 测试中执行 Cleanup 与 CloseFile。
        unsafe {
            cleanup(dir_wide.as_ptr(), &mut dir_info);
            close_file(dir_wide.as_ptr(), &mut dir_info);
        }
        let mut query_info = harness.file_info();
        // SAFETY: 测试中查询已删除目录属性。
        assert_eq!(
            unsafe { get_info(dir_wide.as_ptr(), &mut by_handle, &mut query_info) },
            STATUS_OBJECT_NAME_NOT_FOUND
        );
    }

    #[test]
    fn unmounted_clears_attr_cache_and_ttl_expiry_falls_back_to_stat() {
        use std::time::Duration;

        // 1. unmounted 清空属性缓存，下次 GetFileInformation 回源 stat。
        let mut harness = CallbackHarness::new();
        fs::write(harness.root_path().join("doc.txt"), b"abc").unwrap();

        let ops = dokan_operations();
        let find_files = ops.find_files.unwrap();
        let get_info = ops.get_file_information.unwrap();
        let unmounted = ops.unmounted.unwrap();

        let root_wide = to_wide_null("\\");
        let doc_wide = to_wide_null("\\doc.txt");
        let mut info = harness.file_info();
        // SAFETY: 测试中枚举目录填充属性缓存。
        assert_eq!(
            unsafe { find_files(root_wide.as_ptr(), collect_find_data, &mut info) },
            STATUS_SUCCESS
        );

        harness.backend.reset_stat_calls();
        let mut query_info = harness.file_info();
        // SAFETY: `ByHandleFileInformation` 为纯标量结构体。
        let mut by_handle: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        // SAFETY: 测试中验证卸载前命中缓存（0 次 stat）。
        assert_eq!(
            unsafe { get_info(doc_wide.as_ptr(), &mut by_handle, &mut query_info) },
            STATUS_SUCCESS
        );
        assert_eq!(harness.backend.stat_calls(), 0);

        let mut unmount_info = harness.file_info();
        // SAFETY: 测试中触发 Unmounted 回调清空缓存。
        assert_eq!(unsafe { unmounted(&mut unmount_info) }, STATUS_SUCCESS);

        let mut query_info = harness.file_info();
        // SAFETY: 测试中验证卸载后回源 stat（1 次 stat）。
        assert_eq!(
            unsafe { get_info(doc_wide.as_ptr(), &mut by_handle, &mut query_info) },
            STATUS_SUCCESS
        );
        assert_eq!(harness.backend.stat_calls(), 1);

        // 2. 短 TTL 过期后自动摘除并回源 stat。
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("ttl.txt"), b"1234").unwrap();
        let backend = Arc::new(CountingBackend::new(root.path()));
        let context = DokanContext::with_attr_cache_ttl(backend.clone(), 1, Duration::from_millis(20));

        callbacks_directory::list_directory(&context, "\\", None).unwrap();
        backend.reset_stat_calls();
        assert_eq!(
            callbacks_metadata::file_information(&context, "\\ttl.txt")
                .unwrap()
                .size,
            4
        );
        assert_eq!(backend.stat_calls(), 0);

        std::thread::sleep(Duration::from_millis(35));
        fs::write(root.path().join("ttl.txt"), b"12345678").unwrap();
        assert_eq!(
            callbacks_metadata::file_information(&context, "\\ttl.txt")
                .unwrap()
                .size,
            8
        );
        assert_eq!(backend.stat_calls(), 1);
    }

    #[test]
    fn attr_cache_invalidation_handles_windows_case_variants() {
        // 在大小写敏感与不敏感文件系统上统一模拟 Windows 大小写不敏感路径访问。
        struct CaseInsensitiveBackend {
            root: std::path::PathBuf,
            inner: CountingBackend,
        }

        impl CaseInsensitiveBackend {
            fn new(root: &std::path::Path) -> Self {
                Self {
                    root: root.to_path_buf(),
                    inner: CountingBackend::new(root),
                }
            }

            fn resolve(&self, remote_path: &str) -> String {
                let Some(rel) = remote_path.strip_prefix("/sdcard") else {
                    return remote_path.to_string();
                };
                let mut current = self.root.clone();
                let mut resolved = String::from("/sdcard");
                for segment in rel.split('/').filter(|part| !part.is_empty()) {
                    let actual = if current.join(segment).exists() {
                        segment.to_string()
                    } else if let Ok(entries) = fs::read_dir(&current) {
                        entries
                            .flatten()
                            .find_map(|entry| {
                                let name = entry.file_name().to_string_lossy().into_owned();
                                name.eq_ignore_ascii_case(segment).then_some(name)
                            })
                            .unwrap_or_else(|| segment.to_string())
                    } else {
                        segment.to_string()
                    };
                    current.push(&actual);
                    resolved.push('/');
                    resolved.push_str(&actual);
                }
                resolved
            }
        }

        impl RemoteFsBackend for CaseInsensitiveBackend {
            fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata> {
                self.inner.stat(&self.resolve(path))
            }

            fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>> {
                self.inner.list_directory(&self.resolve(path))
            }

            fn open(
                &self,
                path: &str,
                options: RemoteFsOpenOptions,
            ) -> io::Result<Box<dyn RemoteFsFile>> {
                self.inner.open(&self.resolve(path), options)
            }

            fn create_directory(&self, path: &str) -> io::Result<()> {
                self.inner.create_directory(&self.resolve(path))
            }

            fn delete(&self, path: &str, is_dir: bool) -> io::Result<()> {
                self.inner.delete(&self.resolve(path), is_dir)
            }

            fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()> {
                self.inner
                    .rename(&self.resolve(from), &self.resolve(to), replace_existing)
            }

            fn disk_space(&self) -> io::Result<RemoteFsDiskSpace> {
                self.inner.disk_space()
            }
        }

        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("Photos")).unwrap();
        fs::write(root.path().join("Photos/IMG_001.JPG"), b"jpeg-v1").unwrap();

        let backend = Arc::new(CaseInsensitiveBackend::new(root.path()));
        let context = DokanContext::new(backend.clone(), 1);
        let open_rw = RemoteFsOpenOptions {
            read: true,
            write: true,
            create: false,
            create_new: false,
            truncate: false,
            delete_on_close: false,
        };

        // 1. 枚举目录填充 /sdcard/Photos/IMG_001.JPG 后，小写路径查询必须命中属性缓存。
        callbacks_directory::list_directory(&context, "\\Photos", None).unwrap();
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_001.JPG")
            .is_some());

        backend.inner.reset_stat_calls();
        let info = callbacks_metadata::file_information(&context, "\\photos\\img_001.jpg").unwrap();
        assert_eq!(info.size, 7);
        assert_eq!(backend.inner.stat_calls(), 0);

        // 2. 通过不同大小写路径写入后，原大写路径缓存必须失效。
        let opened = callbacks_io::create_or_open_file(
            &context,
            "\\photos\\img_001.jpg",
            open_rw,
            false,
            false,
            1,
        )
        .unwrap();
        callbacks_io::write_file(&context, opened.handle, 0, false, b"jpeg-v2-longer").unwrap();
        callbacks_lifecycle::close_file(&context, opened.handle).unwrap();
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_001.JPG")
            .is_none());
        assert_eq!(
            callbacks_metadata::file_information(&context, "\\Photos\\IMG_001.JPG")
                .unwrap()
                .size,
            14
        );

        // 3. 重新填充缓存后，通过不同大小写路径重命名必须失效原大写路径缓存。
        callbacks_directory::list_directory(&context, "\\Photos", None).unwrap();
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_001.JPG")
            .is_some());
        let opened = callbacks_io::create_or_open_file(
            &context,
            "\\photos\\img_001.jpg",
            open_rw,
            false,
            false,
            1,
        )
        .unwrap();
        callbacks_lifecycle::rename(
            &context,
            opened.handle,
            "\\photos\\img_001.jpg",
            "\\Photos\\IMG_002.JPG",
            false,
        )
        .unwrap();
        callbacks_lifecycle::close_file(&context, opened.handle).unwrap();
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_001.JPG")
            .is_none());
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_002.JPG")
            .is_none());

        // 4. 重新填充缓存后，通过不同大小写路径删除必须失效新文件缓存。
        callbacks_directory::list_directory(&context, "\\Photos", None).unwrap();
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_002.JPG")
            .is_some());
        let opened = callbacks_io::create_or_open_file(
            &context,
            "\\PHOTOS\\img_002.jpg",
            open_rw,
            false,
            false,
            1,
        )
        .unwrap();
        callbacks_lifecycle::check_delete_file(
            &context,
            opened.handle,
            "\\PHOTOS\\img_002.jpg",
            true,
        )
        .unwrap();
        callbacks_lifecycle::cleanup(&context, opened.handle, true, false).unwrap();
        callbacks_lifecycle::close_file(&context, opened.handle).unwrap();
        assert!(context
            .attr_cache
            .get("/sdcard/Photos/IMG_002.JPG")
            .is_none());
        assert_eq!(
            callbacks_metadata::file_information(&context, "\\Photos\\IMG_002.JPG")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn mutating_write_invalidates_attr_cache_on_error_and_concurrent_close() {
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;

        struct Gate {
            state: Mutex<(bool, bool)>,
            cv: Condvar,
        }

        impl Gate {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    state: Mutex::new((false, false)),
                    cv: Condvar::new(),
                })
            }

            fn enter_and_wait(&self) {
                let mut guard = self.state.lock().unwrap();
                guard.0 = true;
                self.cv.notify_all();
                while !guard.1 {
                    guard = self.cv.wait(guard).unwrap();
                }
            }

            fn wait_entered(&self) {
                let mut guard = self.state.lock().unwrap();
                let timeout = Duration::from_secs(5);
                while !guard.0 {
                    let (next, res) = self.cv.wait_timeout(guard, timeout).unwrap();
                    guard = next;
                    assert!(!res.timed_out(), "等待写入进入临界区超时");
                }
            }

            fn release(&self) {
                let mut guard = self.state.lock().unwrap();
                guard.1 = true;
                self.cv.notify_all();
            }
        }

        struct ControlledWriteFile {
            inner: Box<dyn RemoteFsFile>,
            fail_write: bool,
            write_gate: Option<Arc<Gate>>,
        }

        impl RemoteFsFile for ControlledWriteFile {
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
                self.inner.read_at(offset, buf)
            }

            fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<usize> {
                if let Some(gate) = self.write_gate.take() {
                    gate.enter_and_wait();
                }
                if self.fail_write {
                    return Err(io::Error::other("模拟远端写入失败"));
                }
                self.inner.write_at(offset, data)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.inner.flush()
            }

            fn len(&self) -> io::Result<u64> {
                self.inner.len()
            }

            fn set_len(&mut self, size: u64) -> io::Result<()> {
                self.inner.set_len(size)
            }

            fn mark_delete_on_close(&mut self) -> io::Result<()> {
                self.inner.mark_delete_on_close()
            }
        }

        struct ControlledWriteBackend {
            inner: LocalMountBackend,
            fail_path: String,
            gate_path: String,
            write_gate: Mutex<Option<Arc<Gate>>>,
        }

        impl RemoteFsBackend for ControlledWriteBackend {
            fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata> {
                self.inner.stat(path)
            }

            fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>> {
                self.inner.list_directory(path)
            }

            fn open(
                &self,
                path: &str,
                options: RemoteFsOpenOptions,
            ) -> io::Result<Box<dyn RemoteFsFile>> {
                let file = self.inner.open(path, options)?;
                let write_gate = if path == self.gate_path {
                    self.write_gate.lock().unwrap().take()
                } else {
                    None
                };
                Ok(Box::new(ControlledWriteFile {
                    inner: file,
                    fail_write: path == self.fail_path,
                    write_gate,
                }))
            }

            fn create_directory(&self, path: &str) -> io::Result<()> {
                self.inner.create_directory(path)
            }

            fn delete(&self, path: &str, is_dir: bool) -> io::Result<()> {
                self.inner.delete(path, is_dir)
            }

            fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()> {
                self.inner.rename(from, to, replace_existing)
            }

            fn disk_space(&self) -> io::Result<RemoteFsDiskSpace> {
                self.inner.disk_space()
            }
        }

        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("err.txt"), b"old").unwrap();
        fs::write(root.path().join("race.txt"), b"old").unwrap();

        let gate = Gate::new();
        let backend = Arc::new(ControlledWriteBackend {
            inner: LocalMountBackend::new(root.path()),
            fail_path: "/sdcard/err.txt".into(),
            gate_path: "/sdcard/race.txt".into(),
            write_gate: Mutex::new(Some(Arc::clone(&gate))),
        });
        let context = DokanContext::new(backend, 1);
        let open_rw = RemoteFsOpenOptions {
            read: true,
            write: true,
            create: false,
            create_new: false,
            truncate: false,
            delete_on_close: false,
        };

        // 1. 远端 write_at 返回错误时，仍必须失效对应路径的属性缓存。
        callbacks_directory::list_directory(&context, "\\", None).unwrap();
        assert!(context.attr_cache.get("/sdcard/err.txt").is_some());
        let err_handle =
            callbacks_io::create_or_open_file(&context, "\\err.txt", open_rw, false, false, 1)
                .unwrap();
        assert!(callbacks_io::write_file(&context, err_handle.handle, 0, false, b"new").is_err());
        assert!(context.attr_cache.get("/sdcard/err.txt").is_none());
        callbacks_lifecycle::close_file(&context, err_handle.handle).unwrap();

        // 2. write_file 执行期间并发 close_file 摘除句柄，write_file 完成后仍须失效对应路径缓存。
        callbacks_directory::list_directory(&context, "\\", None).unwrap();
        assert!(context.attr_cache.get("/sdcard/race.txt").is_some());
        let race_handle =
            callbacks_io::create_or_open_file(&context, "\\race.txt", open_rw, false, false, 1)
                .unwrap();

        let ctx_writer = Arc::clone(&context);
        let writer = std::thread::spawn(move || {
            callbacks_io::write_file(&ctx_writer, race_handle.handle, 0, false, b"updated")
        });
        gate.wait_entered();

        let ctx_closer = Arc::clone(&context);
        let closer = std::thread::spawn(move || {
            callbacks_lifecycle::close_file(&ctx_closer, race_handle.handle).unwrap();
        });

        // 等待 close_file 从句柄表摘除记录（此时 close_file 正在等待单句柄文件锁）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while context.handles.path_of(race_handle.handle).is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }

        gate.release();
        assert_eq!(writer.join().unwrap().unwrap(), 7);
        closer.join().unwrap();
        assert!(context.attr_cache.get("/sdcard/race.txt").is_none());
    }
}
