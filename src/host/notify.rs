//! 跨平台桌面通知的尽力投递；可见窗口和托盘模式均使用本模块。
//!
//! Linux 共用进程持有的 D-Bus 连接；macOS 在 `.app` 包内使用 `UNUserNotificationCenter`；
//! Windows 手机通知使用原生 WinRT Toast（`win_toast`），其余路径沿用 `notify-rust`。
//! 无图形会话或系统通知服务不可用时不影响同步，投递失败仅记录诊断。

use super::notification_preferences::{NotificationCategory, NotificationPreferences};
use std::process::Command;

mod phone;
pub(crate) use phone::app_display_name;
pub use phone::phone_notification_received;

#[cfg(target_os = "linux")]
mod freedesktop;
#[cfg(target_os = "linux")]
use freedesktop::show as show_notification;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "windows")]
mod win_toast;

#[cfg(not(target_os = "linux"))]
fn show_notification(
    notification: &notify_rust::Notification,
) -> Result<notify_rust::NotificationHandle, notify_rust::error::Error> {
    notification.show()
}

/// 为来自小米设备的文本剪贴板条目发送桌面通知；会截断过长或多行内容以保持简洁，投递失败静默忽略。
pub fn text_received(text: &str, source_device: Option<&str>) {
    if text.trim().is_empty() {
        return;
    }
    deliver(NotificationCategory::Clipboard, || {
        notify_desktop(
            crate::i18n::host::notify_clipboard_received(),
            &summarize_text(text, 60),
            source_device,
        );
    });
}

/// 为来自小米设备的媒体或文件剪贴板条目发送桌面通知，投递失败静默忽略。
pub fn media_received(media_kind: &str, file_name: &str, source_device: Option<&str>) {
    deliver(NotificationCategory::Clipboard, || {
        notify_desktop(
            &crate::i18n::host::notify_media_received(media_kind),
            file_name,
            source_device,
        );
    });
}

/// 当开始从小米设备接收媒体或文件剪贴板条目时发送桌面通知，投递失败静默忽略。
pub fn media_receiving(media_kind: &str, file_name: &str, source_device: Option<&str>) {
    deliver(NotificationCategory::Clipboard, || {
        notify_desktop(
            &crate::i18n::host::notify_media_receiving(media_kind),
            file_name,
            source_device,
        );
    });
}

/// 当小米互传（MiShare）开始接收文件时发送桌面通知。
pub fn mishare_receiving(file_name: &str, size_str: &str, source_device: Option<&str>) {
    deliver(NotificationCategory::MiShare, || {
        notify_desktop(
            crate::i18n::host::notify_mishare_receiving(),
            &format!("{file_name} ({size_str})"),
            source_device,
        );
    });
}

static NOTIFICATION_POLICY: std::sync::OnceLock<
    Box<dyn Fn() -> NotificationPreferences + Send + Sync>,
> = std::sync::OnceLock::new();
static ACTIVATE_UI_HANDLER: std::sync::OnceLock<std::sync::Arc<dyn Fn() + Send + Sync>> =
    std::sync::OnceLock::new();

/// 应用启动时注入桌面通知策略，宿主模块不读取应用运行时。
pub(crate) fn install_notification_policy(
    policy: Box<dyn Fn() -> NotificationPreferences + Send + Sync>,
) {
    let _ = NOTIFICATION_POLICY.set(policy);
}

/// 后台宿主启动时注入界面激活回调，点击通知时直接唤醒或拉起 `--ui` 进程。
pub(crate) fn install_activate_ui_handler(handler: std::sync::Arc<dyn Fn() + Send + Sync>) {
    let _ = ACTIVATE_UI_HANDLER.set(handler);
}

/// 在 Windows 便携版运行时为 `com.xiaomi.interconnect` 登记通知显示名与应用图标路径，
/// 避免未通过安装器创建开始菜单快捷方式时系统通知栏缺少应用图标。
pub(crate) fn ensure_platform_notification_identity(data_dir: &std::path::Path) {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = data_dir;
    }
    #[cfg(target_os = "windows")]
    {
        if let Err(err) = register_windows_aumid_identity(data_dir) {
            tracing::debug!(%err, "注册 Windows 通知应用身份失败，继续运行");
        }
    }
}

#[cfg(target_os = "windows")]
fn register_windows_aumid_identity(data_dir: &std::path::Path) -> anyhow::Result<()> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/images/app_icon.png");
    const AUMID_SUBKEY: &str = r"Software\Classes\AppUserModelId\com.xiaomi.interconnect";

    let cache_dir = data_dir.join("Cache");
    std::fs::create_dir_all(&cache_dir)?;
    let icon_path = cache_dir.join("app-icon.png");
    let needs_write = match std::fs::read(&icon_path) {
        Ok(existing) => existing != APP_ICON_PNG,
        Err(_) => true,
    };
    if needs_write {
        std::fs::write(&icon_path, APP_ICON_PNG)?;
    }

    fn to_wide_nul(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn set_reg_sz(key: HKEY, name: &str, value: &str) -> windows::core::Result<()> {
        let wide_name = to_wide_nul(name);
        let wide_value = to_wide_nul(value);
        // SAFETY: `wide_value` 为已初始化的 `Vec<u16>`，按字节视图重新切片满足 `u8` 对齐与长度边界要求。
        let bytes = unsafe {
            std::slice::from_raw_parts(
                wide_value.as_ptr() as *const u8,
                wide_value.len() * std::mem::size_of::<u16>(),
            )
        };
        // SAFETY: `key` 为已打开的有效注册表句柄，`wide_name` 与 `bytes` 在同步调用期间保持存活。
        unsafe {
            RegSetValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
            .ok()
        }
    }

    let subkey = to_wide_nul(AUMID_SUBKEY);
    let mut hkey = HKEY::default();
    // SAFETY: `subkey` 为以 NUL 结尾的有效 UTF-16 切片，`&mut hkey` 为有效输出指针；成功打开的句柄在下方由 `RegCloseKey` 释放。
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()?;
    }

    let icon_uri = icon_path.to_string_lossy();
    let res_name = set_reg_sz(hkey, "DisplayName", crate::i18n::common::app_name());
    let res_icon = set_reg_sz(hkey, "IconUri", &icon_uri);
    // SAFETY: `hkey` 由上方 `RegCreateKeyExW` 成功打开并独占，此处仅关闭一次。
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res_name?;
    res_icon?;
    Ok(())
}

/// 优先调用宿主注入的界面激活回调；已安装回调时返回 `true`。
pub(super) fn trigger_activate_ui() -> bool {
    if let Some(handler) = ACTIVATE_UI_HANDLER.get() {
        handler();
        true
    } else {
        false
    }
}

fn current_preferences() -> NotificationPreferences {
    #[cfg(test)]
    if let Some(preferences) = tests::preferences() {
        return preferences;
    }
    NOTIFICATION_POLICY
        .get()
        .map(|read| read())
        .unwrap_or(NotificationPreferences::DISABLED)
}

/// 先判定偏好再准备预览、图标和动作线程。测试捕获替代桌面会话及原生后端，仍走真实的分类判定。
fn deliver(category: NotificationCategory, show: impl FnOnce()) {
    if !current_preferences().allows(category) {
        return;
    }
    #[cfg(test)]
    if tests::capture(category) {
        return;
    }
    if super::desktop_session::has_desktop() {
        show();
    }
}

/// 当小米互传（MiShare）接收文件完成时发送桌面通知（附带打开文件动作）。
pub fn mishare_received(file_name: &str, source_device: Option<&str>, dl_path: std::path::PathBuf) {
    deliver(NotificationCategory::MiShare, || {
        notify_mishare_desktop_with_open(
            crate::i18n::host::notify_mishare_received_title(),
            &crate::i18n::host::notify_mishare_received_body(file_name),
            source_device,
            Some(dl_path),
        );
    });
}

/// 当小米互传（MiShare）开始发送文件时发送桌面通知。
pub fn mishare_sending(
    file_name: &str,
    size_str: &str,
    target_device: Option<&str>,
    file_path: Option<&std::path::Path>,
) {
    deliver(NotificationCategory::MiShare, || {
        notify_mishare_send_popup(
            crate::i18n::host::notify_mishare_sending_title(),
            &format!("{file_name} ({size_str})"),
            target_device,
            file_path,
        );
    });
}

/// 当小米互传（MiShare）发送文件完成时发送桌面通知。
pub fn mishare_sent(
    file_name: &str,
    target_device: Option<&str>,
    file_path: Option<&std::path::Path>,
) {
    deliver(NotificationCategory::MiShare, || {
        notify_mishare_send_popup(
            crate::i18n::host::notify_mishare_sent_title(),
            &crate::i18n::host::notify_mishare_sent_body(file_name),
            target_device,
            file_path,
        );
    });
}

/// 当远端设备发起查找响铃（RingFind）触发本机响铃时发送桌面提示通知。
pub fn ringfind_alert(device_name: &str) {
    deliver(NotificationCategory::RingFind, || {
        let caller = if device_name.trim().is_empty() {
            crate::i18n::host::notify_ringfind_default_caller()
        } else {
            device_name.trim()
        };
        notify_desktop(
            crate::i18n::host::notify_ringfind_title(),
            crate::i18n::host::notify_ringfind_body(),
            Some(caller),
        );
    });
}

fn resolve_ui_executable() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().and_then(|s| s.to_str()) == Some("xiaomi_interconnect") {
            return Some(exe);
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("xiaomi_interconnect");
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Some(parent) = dir.parent() {
                let parent_bin = parent.join("xiaomi_interconnect");
                if parent_bin.is_file() {
                    return Some(parent_bin);
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        let candidate = home.join(".local/opt/xiaomi-interconnect/xiaomi_interconnect");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn notify_mishare_send_popup(
    summary: &str,
    content: &str,
    target_device: Option<&str>,
    file_path: Option<&std::path::Path>,
) {
    let body = match target_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_string(),
    };
    #[cfg(target_os = "macos")]
    if macos::show_mishare_open_window(summary, &body, file_path.is_some()) {
        return;
    }
    let mut n = notify_rust::Notification::new();
    n.appname(crate::i18n::common::app_name())
        .summary(summary)
        .body(&body)
        .timeout(notify_rust::Timeout::Milliseconds(8000));

    #[cfg(target_os = "windows")]
    n.app_id("com.xiaomi.interconnect");
    #[cfg(target_os = "linux")]
    {
        n.icon("xiaomi-interconnect");
        n.hint(notify_rust::Hint::DesktopEntry(
            "com.xiaomi.interconnect".into(),
        ));
    }

    if let Some(path) = file_path {
        let path = path.to_path_buf();
        let _ = (path, target_device);
        n.action("default", crate::i18n::host::notify_action_open_mishare());
        let _ = std::thread::Builder::new()
            .name("mishare-notify-send-action".into())
            .spawn(move || {
                if let Ok(handle) = show_notification(&n) {
                    handle.wait_for_action(move |action| {
                        if action == "default" {
                            // 优先通过后台宿主注入的激活回调唤醒/拉起 `--ui` 窗口，无回调时回退外部拉起。
                            if !trigger_activate_ui() {
                                if let Some(ui_exe) = resolve_ui_executable() {
                                    let _ = Command::new(ui_exe)
                                        .stdin(std::process::Stdio::null())
                                        .stdout(std::process::Stdio::null())
                                        .stderr(std::process::Stdio::null())
                                        .spawn();
                                }
                            }
                        }
                    });
                }
            });
    } else {
        let _ = show_notification(&n);
    }
}

fn notify_mishare_desktop_with_open(
    summary: &str,
    content: &str,
    source_device: Option<&str>,
    open_path: Option<std::path::PathBuf>,
) {
    let body = match source_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_string(),
    };
    #[cfg(target_os = "macos")]
    if macos::show_mishare_open_file(summary, &body, open_path.as_deref()) {
        return;
    }
    let mut n = notify_rust::Notification::new();
    n.appname(crate::i18n::common::app_name())
        .summary(summary)
        .body(&body)
        .timeout(notify_rust::Timeout::Milliseconds(8000));

    #[cfg(target_os = "windows")]
    n.app_id("com.xiaomi.interconnect");
    #[cfg(target_os = "linux")]
    {
        n.icon("xiaomi-interconnect");
        n.hint(notify_rust::Hint::DesktopEntry(
            "com.xiaomi.interconnect".into(),
        ));
    }

    if let Some(path) = open_path {
        n.action("default", crate::i18n::host::notify_action_show_file());
        let _ = std::thread::Builder::new()
            .name("mishare-recv-notify".into())
            .spawn(move || {
                if let Ok(handle) = show_notification(&n) {
                    handle.wait_for_action(move |action| {
                        if action == "default" {
                            let target = if path.exists() {
                                path
                            } else {
                                path.parent().map(std::path::Path::to_path_buf).unwrap_or(path)
                            };
                            if let Err(err) = super::file_manager::open_path(&target) {
                                tracing::debug!(?err, "failed to open MiShare notification target");
                            }
                        }
                    });
                }
            });
    } else {
        let _ = show_notification(&n);
    }
}

fn notify_desktop(summary: &str, content: &str, source_device: Option<&str>) {
    show_desktop_notification(&desktop_notification(summary, content, source_device));
}

fn desktop_notification(
    summary: &str,
    content: &str,
    source_device: Option<&str>,
) -> notify_rust::Notification {
    let body = match source_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_owned(),
    };
    let mut n = notify_rust::Notification::new();
    n.appname(crate::i18n::common::app_name())
        .summary(summary)
        .body(&body)
        .timeout(notify_rust::Timeout::Milliseconds(3500));

    #[cfg(target_os = "windows")]
    n.app_id("com.xiaomi.interconnect");
    #[cfg(target_os = "linux")]
    {
        n.icon("xiaomi-interconnect");
        n.hint(notify_rust::Hint::DesktopEntry(
            "com.xiaomi.interconnect".into(),
        ));
    }

    n
}

fn show_desktop_notification(notification: &notify_rust::Notification) {
    #[cfg(target_os = "macos")]
    if macos::show_from_notification(notification) {
        tracing::info!("Desktop notification accepted by macOS UNUserNotificationCenter");
        return;
    }
    match show_notification(notification) {
        Ok(_) => tracing::info!("Desktop notification accepted by notification service"),
        Err(error) => tracing::warn!(%error, "Desktop notification delivery failed"),
    }
}

fn show_phone_desktop_notification(notification: &notify_rust::Notification) {
    #[cfg(target_os = "windows")]
    {
        match win_toast::show_phone_notification(notification) {
            Ok(()) => tracing::info!("Desktop notification accepted by notification service"),
            Err(error) => tracing::warn!(%error, "Desktop notification delivery failed"),
        }
    }
    #[cfg(not(target_os = "windows"))]
    show_desktop_notification(notification);
}

pub(crate) fn summarize_text(text: &str, max_chars: usize) -> String {
    let flattened: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = flattened.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests;
