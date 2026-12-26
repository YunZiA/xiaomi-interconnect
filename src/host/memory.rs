//! 进程级内存分配器参数收敛与空闲物理页主动归还。
//!
//! 统一服务于常驻后台守护进程（`--daemon`）与按需拉起的界面/弹窗子进程，
//! 避免各模块散落平台专属的底层分配器 FFI 调用。

/// 按目标平台收敛进程级堆分配器参数，降低多线程并发后的长期内存碎片。
pub(crate) fn configure_process_allocator() {
    #[cfg(target_os = "linux")]
    // SAFETY: `M_ARENA_MAX` 与非负上限 `2` 为 glibc `mallopt` 标准参数，可安全在进程初始化阶段调用。
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// 提示底层堆分配器将可释放的空闲脏页归还给操作系统内核。
///
/// 仅应在启动引导完成或交互窗口断开后的空闲边界调用，避免在高频热路径中引入额外锁竞争。
pub(crate) fn release_free_memory_to_os() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(
                zone: *mut libc::c_void,
                goal: libc::size_t,
            ) -> libc::size_t;
        }
        // SAFETY: 传入空指针与 `goal = 0` 为 Darwin `libsystem_malloc` 标准契约，指示全部分配区回收空闲脏页。
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: `malloc_trim(0)` 为 glibc 线程安全接口，尝试向操作系统归还主堆末尾空闲页。
        unsafe {
            let _ = malloc_trim(0);
        }
    }

    #[cfg(target_os = "windows")]
    {
        extern "C" {
            fn _heapmin() -> std::os::raw::c_int;
        }
        // SAFETY: `_heapmin()` 为 MSVC CRT 公共无参接口，归还 CRT 堆中未使用的空闲页。
        unsafe {
            let _ = _heapmin();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{configure_process_allocator, release_free_memory_to_os};

    #[test]
    fn configure_and_release_free_memory_are_idempotent() {
        configure_process_allocator();
        configure_process_allocator();

        let scratch = vec![0u8; 256 * 1024];
        std::hint::black_box(&scratch);
        drop(scratch);

        release_free_memory_to_os();
        release_free_memory_to_os();
    }
}
