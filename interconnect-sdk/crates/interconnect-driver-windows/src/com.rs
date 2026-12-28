//! Windows 线程 COM（MTA）初始化辅助。

/// 初始化当前线程的 COM（MTA）。
///
/// WinRT 激活前必须初始化调用线程；线程本地标记避免重复初始化。
pub fn ensure_com_initialized() {
    use std::cell::Cell;
    thread_local! {
        static INITIALIZED: Cell<Option<bool>> = const { Cell::new(None) };
    }
    INITIALIZED.with(|state| {
        if state.get().is_some() {
            return;
        }
        // `S_FALSE` / `RPC_E_CHANGED_MODE` 说明本线程已初始化，忽略即可。
        // SAFETY: `CoInitializeEx(None, COINIT_MULTITHREADED)` 为线程局部 COM MTA 套间初始化调用，无外部指针依赖，且通过 `thread_local!` 保证每线程至多调用一次。
        let hr = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        state.set(Some(hr.is_ok()));
    });
}
