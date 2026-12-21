//! 桌面服务可用性探测，供通知与互传窗口共用。

pub(crate) fn has_desktop() -> bool {
    cfg!(target_os = "windows")
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}
