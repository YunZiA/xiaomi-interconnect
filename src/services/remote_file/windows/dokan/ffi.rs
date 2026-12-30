//! Dokan 2 ABI 的运行时动态加载。
//!
//! 不在链接阶段强依赖 `dokan2.dll`；用户未安装 Dokan 驱动时，应用仍保留文件索引与
//! 应用内原生 SMB2 能力，仅虚拟盘挂载返回 `Unsupported` 提示。

use std::ffi::c_void;
use std::path::Path;

use libloading::Library;

pub type DokanHandle = *mut c_void;

/// 设为 200 以兼容全部 Dokan 2.0.x~2.3.x 驱动（满足 `DOKAN_MINIMUM_COMPATIBLE_VERSION (200) <= Version <= DOKAN_VERSION`）。
pub const DOKAN_OPTIONS_VERSION: u16 = 200;
/// 仅加载 Dokan 2 动态库；`dokan.dll` 属于不兼容的 Dokan 1（无 `DokanCreateFileSystem` 且 ABI 不同）。
pub const DOKAN_DLL_CANDIDATES: &[&str] = &["dokan2.dll"];
pub const DOKAN_VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE: usize = 16_384;

#[repr(C)]
pub struct DokanOptions {
    pub version: u16,
    pub single_thread: u8,
    // repr(C) 自动补齐 1 字节使 options 位于偏移 4；不得手动插入填充字段，否则破坏 ABI 对齐。
    pub options: u32,
    pub global_context: u64,
    pub mount_point: *const u16,
    pub unc_name: *const u16,
    pub timeout: u32,
    pub allocation_unit_size: u32,
    pub sector_size: u32,
    pub volume_security_descriptor_length: u32,
    pub volume_security_descriptor: [u8; DOKAN_VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE],
}

#[repr(C)]
#[derive(Default)]
pub struct DokanFileInfo {
    pub context: u64,
    pub dokan_context: u64,
    pub dokan_options: *mut DokanOptions,
    pub processing_context: *mut c_void,
    pub process_id: u32,
    pub is_directory: u8,
    pub delete_pending: u8,
    pub paging_io: u8,
    pub synchronous_io: u8,
    pub nocache: u8,
    pub write_to_end_of_file: u8,
}

pub type DokanStatus = i32;
pub type DokanFileCallback =
    unsafe extern "system" fn(file_name: *const u16, file_info: *mut DokanFileInfo) -> DokanStatus;
pub type DokanCleanupCallback =
    unsafe extern "system" fn(file_name: *const u16, file_info: *mut DokanFileInfo);
pub type DokanMountedCallback = unsafe extern "system" fn(
    mount_point: *const u16,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanUnmountedCallback =
    unsafe extern "system" fn(file_info: *mut DokanFileInfo) -> DokanStatus;
pub type DokanCreateFileCallback = unsafe extern "system" fn(
    file_name: *const u16,
    security_context: *mut c_void,
    desired_access: u32,
    file_attributes: u32,
    share_access: u32,
    create_disposition: u32,
    create_options: u32,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanReadFileCallback = unsafe extern "system" fn(
    file_name: *const u16,
    buffer: *mut c_void,
    buffer_length: u32,
    read_length: *mut u32,
    offset: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanWriteFileCallback = unsafe extern "system" fn(
    file_name: *const u16,
    buffer: *const c_void,
    number_of_bytes_to_write: u32,
    number_of_bytes_written: *mut u32,
    offset: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanFlushFileCallback =
    unsafe extern "system" fn(file_name: *const u16, file_info: *mut DokanFileInfo) -> DokanStatus;
pub type DokanGetFileInformationCallback = unsafe extern "system" fn(
    file_name: *const u16,
    information: *mut ByHandleFileInformation,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanFindDataCallback = unsafe extern "system" fn(
    file_name: *const u16,
    fill_find_data: FillFindDataFn,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanFindDataWithPatternCallback = unsafe extern "system" fn(
    path_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: FillFindDataFn,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type FillFindDataFn =
    unsafe extern "system" fn(find_data: *mut Win32FindData, file_info: *mut DokanFileInfo) -> i32;
pub type DokanGetDiskSpaceCallback = unsafe extern "system" fn(
    free_bytes_available: *mut u64,
    total_number_of_bytes: *mut u64,
    total_number_of_free_bytes: *mut u64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanGetVolumeInformationCallback = unsafe extern "system" fn(
    volume_name_buffer: *mut u16,
    volume_name_size: u32,
    volume_serial_number: *mut u32,
    maximum_component_length: *mut u32,
    file_system_flags: *mut u32,
    file_system_name_buffer: *mut u16,
    file_system_name_size: u32,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanMoveFileCallback = unsafe extern "system" fn(
    file_name: *const u16,
    new_file_name: *const u16,
    replace_if_existing: i32,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;
pub type DokanSetEndOfFileCallback = unsafe extern "system" fn(
    file_name: *const u16,
    byte_offset: i64,
    file_info: *mut DokanFileInfo,
) -> DokanStatus;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Win32FileTime {
    pub low_date_time: u32,
    pub high_date_time: u32,
}

#[repr(C)]
pub struct ByHandleFileInformation {
    pub file_attributes: u32,
    pub creation_time: Win32FileTime,
    pub last_access_time: Win32FileTime,
    pub last_write_time: Win32FileTime,
    pub volume_serial_number: u32,
    pub file_size_high: u32,
    pub file_size_low: u32,
    pub number_of_links: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
}

#[repr(C)]
pub struct Win32FindData {
    pub file_attributes: u32,
    pub creation_time: Win32FileTime,
    pub last_access_time: Win32FileTime,
    pub last_write_time: Win32FileTime,
    pub file_size_high: u32,
    pub file_size_low: u32,
    pub reserved0: u32,
    pub reserved1: u32,
    pub file_name: [u16; 260],
    pub alternate_file_name: [u16; 14],
}

#[repr(C)]
#[derive(Default)]
pub struct DokanOperations {
    pub zw_create_file: Option<DokanCreateFileCallback>,
    pub cleanup: Option<DokanCleanupCallback>,
    pub close_file: Option<DokanCleanupCallback>,
    pub read_file: Option<DokanReadFileCallback>,
    pub write_file: Option<DokanWriteFileCallback>,
    pub flush_file_buffers: Option<DokanFlushFileCallback>,
    pub get_file_information: Option<DokanGetFileInformationCallback>,
    pub find_files: Option<DokanFindDataCallback>,
    pub find_files_with_pattern: Option<DokanFindDataWithPatternCallback>,
    pub set_file_attributes: Option<DokanFileCallback>,
    pub set_file_time: Option<DokanFileCallback>,
    pub delete_file: Option<DokanFileCallback>,
    pub delete_directory: Option<DokanFileCallback>,
    pub move_file: Option<DokanMoveFileCallback>,
    pub set_end_of_file: Option<DokanSetEndOfFileCallback>,
    pub set_allocation_size: Option<DokanSetEndOfFileCallback>,
    pub lock_file: Option<DokanSetEndOfFileCallback>,
    pub unlock_file: Option<DokanSetEndOfFileCallback>,
    pub get_disk_free_space: Option<DokanGetDiskSpaceCallback>,
    pub get_volume_information: Option<DokanGetVolumeInformationCallback>,
    pub mounted: Option<DokanMountedCallback>,
    pub unmounted: Option<DokanUnmountedCallback>,
    pub get_file_security: Option<DokanFileCallback>,
    pub set_file_security: Option<DokanFileCallback>,
    pub find_streams: Option<DokanFileCallback>,
}

pub type DokanCreateFileSystemFn = unsafe extern "system" fn(
    options: *mut DokanOptions,
    operations: *mut DokanOperations,
    handle: *mut DokanHandle,
) -> i32;
pub type DokanCloseHandleFn = unsafe extern "system" fn(handle: DokanHandle);
pub type DokanWaitForFileSystemClosedFn =
    unsafe extern "system" fn(handle: DokanHandle, timeout_ms: u32) -> u32;
pub type DokanResetTimeoutFn =
    unsafe extern "system" fn(timeout_ms: u32, file_info: *mut DokanFileInfo) -> i32;
pub type DokanNtStatusFromWin32Fn = unsafe extern "system" fn(error: u32) -> i32;
pub type DokanInitFn = unsafe extern "system" fn();
pub type DokanShutdownFn = unsafe extern "system" fn();
pub type DokanMapKernelToUserCreateFileFlagsFn = unsafe extern "system" fn(
    desired_access: u32,
    file_attributes: u32,
    create_options: u32,
    create_disposition: u32,
    out_desired_access: *mut u32,
    out_file_attributes_and_flags: *mut u32,
    out_creation_disposition: *mut u32,
);

#[derive(Debug)]
pub enum DokanLoadError {
    Unavailable(String),
    MissingSymbol(&'static str),
}

impl std::fmt::Display for DokanLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "Dokan DLL 不可用: {reason}"),
            Self::MissingSymbol(symbol) => write!(formatter, "Dokan ABI 缺少入口: {symbol}"),
        }
    }
}

impl std::error::Error for DokanLoadError {}

/// Dokan 动态库及已解析导出符号。所有函数指针的存活期由 `_library` 字段托管。
#[allow(dead_code)]
pub struct DokanLibrary {
    _library: Library,
    pub create_file_system: DokanCreateFileSystemFn,
    pub close_handle: DokanCloseHandleFn,
    pub wait_for_file_system_closed: DokanWaitForFileSystemClosedFn,
    pub reset_timeout: DokanResetTimeoutFn,
    pub nt_status_from_win32: DokanNtStatusFromWin32Fn,
    pub init: DokanInitFn,
    pub shutdown: DokanShutdownFn,
    pub map_kernel_to_user_create_file_flags: DokanMapKernelToUserCreateFileFlagsFn,
}

// SAFETY: `Library` 底层为进程级只读 Windows HMODULE，导出函数指针与线程无关，可安全跨线程转移。
unsafe impl Send for DokanLibrary {}
// SAFETY: `DokanLibrary` 仅暴露不可变函数指针，Dokan 2 C API 允许跨线程并发调用。
unsafe impl Sync for DokanLibrary {}

fn load_symbol<T: Copy>(
    library: &Library,
    symbol_name: &'static [u8],
    display_name: &'static str,
) -> Result<T, DokanLoadError> {
    // SAFETY: `symbol_name` 以 NUL 结尾且与 Dokan 2 官方头文件导出签名严格一致；
    // 调用方保证返回的裸函数指针不超出 `library`（即 `DokanLibrary._library`）生命周期。
    unsafe {
        library
            .get::<T>(symbol_name)
            .map(|symbol| *symbol)
            .map_err(|_| DokanLoadError::MissingSymbol(display_name))
    }
}

impl DokanLibrary {
    fn from_library(library: Library) -> Result<Self, DokanLoadError> {
        let create_file_system = load_symbol(
            &library,
            b"DokanCreateFileSystem\0",
            "DokanCreateFileSystem",
        )?;
        let close_handle = load_symbol(&library, b"DokanCloseHandle\0", "DokanCloseHandle")?;
        let wait_for_file_system_closed = load_symbol(
            &library,
            b"DokanWaitForFileSystemClosed\0",
            "DokanWaitForFileSystemClosed",
        )?;
        let reset_timeout = load_symbol(&library, b"DokanResetTimeout\0", "DokanResetTimeout")?;
        let nt_status_from_win32 = load_symbol(
            &library,
            b"DokanNtStatusFromWin32\0",
            "DokanNtStatusFromWin32",
        )?;
        let init = load_symbol(&library, b"DokanInit\0", "DokanInit")?;
        let shutdown = load_symbol(&library, b"DokanShutdown\0", "DokanShutdown")?;
        let map_kernel_to_user_create_file_flags = load_symbol(
            &library,
            b"DokanMapKernelToUserCreateFileFlags\0",
            "DokanMapKernelToUserCreateFileFlags",
        )?;
        Ok(Self {
            _library: library,
            create_file_system,
            close_handle,
            wait_for_file_system_closed,
            reset_timeout,
            nt_status_from_win32,
            init,
            shutdown,
            map_kernel_to_user_create_file_flags,
        })
    }

    /// 在默认系统目录查找 `dokan2.dll`，并确认核心 ABI 符号齐全。
    pub fn load() -> Result<Self, DokanLoadError> {
        let mut last_error = None;
        for candidate in DOKAN_DLL_CANDIDATES {
            // SAFETY: DLL 名称来自固定系统库候选列表，加载后的句柄由返回值 `_library` 长期持有。
            let library = match unsafe { Library::new(candidate) } {
                Ok(library) => library,
                Err(error) => {
                    last_error = Some(error.to_string());
                    continue;
                }
            };
            return Self::from_library(library);
        }
        Err(DokanLoadError::Unavailable(
            last_error.unwrap_or_else(|| "找不到 dokan2.dll".to_string()),
        ))
    }

    #[allow(dead_code)]
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, DokanLoadError> {
        // SAFETY: 仅按调用方提供的路径加载动态库，句柄由返回值 `_library` 托管释放。
        let library = unsafe { Library::new(path.as_ref()) }
            .map_err(|error| DokanLoadError::Unavailable(error.to_string()))?;
        Self::from_library(library)
    }
}

#[cfg(test)]
mod layout_tests {
    use super::DokanOptions;
    use std::mem::MaybeUninit;
    use std::ptr::addr_of;

    #[test]
    fn dokan_options_v2_offsets_keep_global_context_aligned() {
        let options = MaybeUninit::<DokanOptions>::uninit();
        let base = options.as_ptr() as usize;
        // SAFETY: 仅通过 `addr_of!` 计算结构体字段偏移，不解引用未初始化内存。
        let options_offset = unsafe { addr_of!((*options.as_ptr()).options) as usize - base };
        // SAFETY: 仅通过 `addr_of!` 计算结构体字段偏移，不解引用未初始化内存。
        let global_ctx_offset =
            unsafe { addr_of!((*options.as_ptr()).global_context) as usize - base };
        assert_eq!(options_offset, 4);
        assert_eq!(global_ctx_offset, 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dokan2_c_layout_sizes_are_stable() {
        assert_eq!(std::mem::size_of::<DokanOptions>(), 16_432);
        assert_eq!(std::mem::size_of::<DokanFileInfo>(), 48);
        assert_eq!(
            std::mem::size_of::<DokanOperations>(),
            25 * std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn dokan2_version_candidates_and_find_files_signatures_match_abi() {
        assert_eq!(DOKAN_OPTIONS_VERSION, 200);
        assert_eq!(DOKAN_DLL_CANDIDATES, ["dokan2.dll"]);

        unsafe extern "system" fn dummy_find_files(
            _file_name: *const u16,
            _fill_find_data: FillFindDataFn,
            _file_info: *mut DokanFileInfo,
        ) -> DokanStatus {
            0
        }
        unsafe extern "system" fn dummy_find_files_with_pattern(
            _path_name: *const u16,
            _search_pattern: *const u16,
            _fill_find_data: FillFindDataFn,
            _file_info: *mut DokanFileInfo,
        ) -> DokanStatus {
            0
        }

        let find_cb: DokanFindDataCallback = dummy_find_files;
        let find_pattern_cb: DokanFindDataWithPatternCallback = dummy_find_files_with_pattern;
        let ops = DokanOperations {
            find_files: Some(find_cb),
            find_files_with_pattern: Some(find_pattern_cb),
            ..DokanOperations::default()
        };
        assert!(ops.find_files.is_some());
        assert!(ops.find_files_with_pattern.is_some());
    }
}
