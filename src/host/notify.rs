//! 跨平台桌面通知的尽力投递；可见窗口和托盘模式均使用本模块。
//!
//! Linux 共用进程持有的 D-Bus 连接，其他平台沿用 notify-rust。
//! 无图形会话或系统通知服务不可用时不影响同步，投递失败仅记录诊断。

use std::process::Command;

mod phone;
pub(crate) use phone::app_display_name;
pub use phone::phone_notification_received;

#[cfg(target_os = "linux")]
mod freedesktop;
#[cfg(target_os = "linux")]
use freedesktop::show as show_notification;

#[cfg(not(target_os = "linux"))]
fn show_notification(
    notification: &notify_rust::Notification,
) -> Result<notify_rust::NotificationHandle, notify_rust::error::Error> {
    notification.show()
}

/// Emits a desktop notification for a text clipboard item received from a
/// Xiaomi device. Truncates long or multiline content to keep notifications
/// clean and readable. Never fails: notification delivery problems are ignored.
pub fn text_received(text: &str, source_device: Option<&str>) {
    let preview = summarize_text(text, 60);
    if preview.is_empty() {
        return;
    }
    notify_desktop("收到剪贴板", &preview, source_device);
}

/// Emits a desktop notification for a media/file clipboard item received from a
/// Xiaomi device. Never fails: notification delivery problems are ignored.
pub fn media_received(media_kind: &str, file_name: &str, source_device: Option<&str>) {
    notify_desktop(&format!("收到{media_kind}"), file_name, source_device);
}

/// Emits a desktop notification when a media/file clipboard item starts receiving
/// from a Xiaomi device. Never fails: notification delivery problems are
/// ignored.
pub fn media_receiving(media_kind: &str, file_name: &str, source_device: Option<&str>) {
    notify_desktop(&format!("正在接收{media_kind}"), file_name, source_device);
}

/// Emits a desktop notification when MiShare file transfer starts receiving.
pub fn mishare_receiving(file_name: &str, size_str: &str, source_device: Option<&str>) {
    notify_mishare_desktop(
        "隔空互传 · 正在接收",
        &format!("{file_name} ({size_str})"),
        source_device,
    );
}

/// Emits a desktop notification when MiShare file transfer completes receiving.
pub fn mishare_received(file_name: &str, source_device: Option<&str>) {
    let dl_path = crate::continuity::channel_rpc::resolve_download_dir().join(file_name);
    notify_mishare_desktop_with_open(
        "隔空互传 · 接收完成",
        &format!("{file_name} 已保存至「下载」目录"),
        source_device,
        Some(dl_path),
    );
}

/// Emits a desktop notification when MiShare file transfer starts sending.
pub fn mishare_sending(
    file_name: &str,
    size_str: &str,
    target_device: Option<&str>,
    file_path: Option<&std::path::Path>,
) {
    notify_mishare_send_popup(
        "隔空互传 · 正在发送",
        &format!("{file_name} ({size_str})"),
        target_device,
        file_path,
    );
}

/// Emits a desktop notification when MiShare file transfer completes sending.
pub fn mishare_sent(
    file_name: &str,
    target_device: Option<&str>,
    file_path: Option<&std::path::Path>,
) {
    notify_mishare_send_popup(
        "隔空互传 · 发送完成",
        &format!("{file_name} 已成功传输"),
        target_device,
        file_path,
    );
}
/// Emits a critical desktop notification when a remote RingFind request triggers this device.
pub fn ringfind_alert(device_name: &str) {
    let caller = if device_name.trim().is_empty() {
        "小米互联设备"
    } else {
        device_name.trim()
    };
    notify_mishare_desktop(
        "正在查找此设备（响铃中）",
        "已在电脑端播放响铃提示音",
        Some(caller),
    );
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
    if !session_has_desktop() {
        return;
    }
    let body = match target_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_string(),
    };
    let mut n = notify_rust::Notification::new();
    n.appname("小米互联")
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
        n.action("default", "打开互传窗口");
        let _ = std::thread::Builder::new()
            .name("mishare-notify-send-action".into())
            .spawn(move || {
                if let Ok(handle) = show_notification(&n) {
                    handle.wait_for_action(move |action| {
                        if action == "default" {
                            // 当前仅有一个主应用窗口，激活它以查看「小米互传」记录。
                            if let Some(ui_exe) = resolve_ui_executable() {
                                let _ = Command::new(ui_exe)
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn();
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
    if !session_has_desktop() {
        return;
    }
    let body = match source_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_string(),
    };
    let mut n = notify_rust::Notification::new();
    n.appname("小米互联")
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
        n.action("default", "查看文件");
        let _ = std::thread::Builder::new()
            .name("mishare-recv-notify".into())
            .spawn(move || {
                if let Ok(handle) = show_notification(&n) {
                    handle.wait_for_action(move |action| {
                        if action == "default" {
                            let target = if path.exists() {
                                path
                            } else {
                                crate::continuity::channel_rpc::resolve_download_dir()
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

fn notify_mishare_desktop(summary: &str, content: &str, source_device: Option<&str>) {
    notify_desktop(summary, content, source_device);
}

fn notify_desktop(summary: &str, content: &str, source_device: Option<&str>) {
    if !session_has_desktop() {
        return;
    }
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
    n.appname("小米互联")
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
    match show_notification(notification) {
        Ok(_) => tracing::info!("Desktop notification accepted by notification service"),
        Err(error) => tracing::warn!(%error, "Desktop notification delivery failed"),
    }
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

/// A desktop session exists only when at least one display server is present.
fn session_has_desktop() -> bool {
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    }
}
