//! 按用户会话约束桌面单实例并唤醒现有窗口。

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

#[cfg(unix)]
pub(super) fn ui_single_instance_socket_path() -> PathBuf {
    crate::paths::default_data_directory().join("ui.sock")
}

/// 确保同一用户会话内最多只运行一个 GPUI 主窗口实例；若已有实例运行则唤醒它并返回 `None`。
#[cfg(unix)]
pub(super) fn acquire_single_ui_instance() -> Option<UnixListener> {
    let sock_path = ui_single_instance_socket_path();
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
        let _ = stream.write_all(b"activate\n");
        let _ = stream.flush();
        return None;
    }
    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&sock_path);
    use std::os::unix::fs::PermissionsExt;
    let listener = UnixListener::bind(&sock_path).ok()?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).ok()?;
    listener.set_nonblocking(true).ok()?;
    Some(listener)
}

/// Windows `std` 不支持 Unix 域套接字，因此改用会话局部命名互斥锁做单实例仲裁；
/// 二次启动时按窗口标题唤醒已有窗口后退出。
#[cfg(target_os = "windows")]
pub(super) fn acquire_single_ui_instance() -> Option<()> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    unsafe {
        let name = HSTRING::from("Local\\com.xiaomi.interconnect.ui");
        let Ok(handle) = CreateMutexW(None, true, &name) else {
            // 即使创建互斥锁失败也应允许应用启动；宁可多开实例也不拒绝运行。
            return Some(());
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            activate_existing_window();
            return None;
        }
        // 刻意不关闭该互斥锁句柄：须由当前进程整个生命周期持续持有（仅丢弃 HANDLE 变量不会关闭内核句柄）。
        let _held = handle;
        Some(())
    }
}

/// 唤醒并置顶已在运行的实例窗口。
///
/// `ShowWindow(SW_RESTORE)` 可恢复被 `SW_HIDE` 隐藏的窗口；切换 `HWND_TOPMOST` 再取消
/// 可绕过其他进程的前台锁限制将其抬至 Z 序顶层；若仍未获得焦点，则用 `AttachThreadInput` 兜底。
#[cfg(target_os = "windows")]
fn activate_existing_window() {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        AttachThreadInput, EVENT_MODIFY_STATE, GetCurrentThreadId, OpenEventW, SetEvent,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, BringWindowToTop, FindWindowW, GetForegroundWindow,
        GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE,
        SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, ShowWindow, SW_RESTORE,
    };

    unsafe {
        let Ok(window) = FindWindowW(None, &HSTRING::from("小米互联")) else {
            return;
        };
        let _ = ShowWindow(window, SW_RESTORE);
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        if let Ok(event) = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            &HSTRING::from(UI_ACTIVATE_EVENT_NAME),
        ) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetWindowPos(
            window,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = BringWindowToTop(window);
        let _ = SetForegroundWindow(window);
        if GetForegroundWindow() == window {
            return;
        }
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return;
        }
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let current_thread = GetCurrentThreadId();
        if foreground_thread == 0 || foreground_thread == current_thread {
            return;
        }
        if AttachThreadInput(current_thread, foreground_thread, true).as_bool() {
            let _ = SetForegroundWindow(window);
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
    }
}

/// 二次启动时触发的命名事件，通知已运行实例自行抬升窗口（仅靠 `SW_RESTORE` 可能仍被前台窗口遮挡）。
#[cfg(target_os = "windows")]
const UI_ACTIVATE_EVENT_NAME: &str = "Local\\com.xiaomi.interconnect.activate";

/// 由系统线程池等待自动复位事件。回调只发唤醒通知，不持有窗口或 GPUI 上下文。
#[cfg(target_os = "windows")]
pub(super) struct ActivationWait {
    event: windows::Win32::Foundation::HANDLE,
    wait: windows::Win32::Foundation::HANDLE,
}

#[cfg(target_os = "windows")]
impl ActivationWait {
    pub(super) fn register() -> windows::core::Result<Self> {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Threading::{
            CreateEventW, RegisterWaitForSingleObject, INFINITE, WT_EXECUTEDEFAULT,
        };

        unsafe extern "system" fn activate(_: *mut std::ffi::c_void, _: bool) {
            super::desktop_events::OPEN.notify_one();
        }

        unsafe {
            let event = CreateEventW(None, false, false, &HSTRING::from(UI_ACTIVATE_EVENT_NAME))?;
            let mut wait = HANDLE::default();
            if let Err(error) = RegisterWaitForSingleObject(
                &mut wait, event, Some(activate), None, INFINITE, WT_EXECUTEDEFAULT,
            ) {
                let _ = CloseHandle(event);
                return Err(error);
            }
            Ok(Self { event, wait })
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ActivationWait {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows::Win32::System::Threading::UnregisterWaitEx;

        // 必须先等待回调退出，再关闭被等待的句柄。
        unsafe {
            if UnregisterWaitEx(self.wait, Some(INVALID_HANDLE_VALUE)).is_ok() {
                let _ = CloseHandle(self.event);
            }
        }
    }
}

#[cfg(not(any(unix, target_os = "windows")))]
pub(super) fn acquire_single_ui_instance() -> Option<()> {
    Some(())
}

#[cfg(unix)]
pub(super) struct UiSocketGuard {
    pub(super) path: PathBuf,
}

#[cfg(unix)]
impl Drop for UiSocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
