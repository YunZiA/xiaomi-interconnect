//! 桌面服务可用性探测，供通知与互传窗口共用。

pub(crate) fn has_desktop() -> bool {
    cfg!(any(target_os = "windows", target_os = "macos"))
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}
