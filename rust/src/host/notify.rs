//! Best-effort freedesktop desktop notifications.
//!
//! The long-lived daemon owns inbound Xiaomi clipboard events in every UI
//! mode (visible window, `--hidden` Flutter client, or the GTK-only tray
//! host), so notifications are emitted here rather than from Dart. Delivery
//! is deliberately best effort: a missing `notify-send` binary, a headless
//! session or a desktop without a notification daemon must never affect
//! synchronization.

use std::process::Command;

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
    let dl_path =
        crate::continuity::channel_rpc::resolve_download_dir().join(file_name);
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
/// Emits a desktop notification when a cross-device phone notification (`notifi_trans`) is forwarded.
pub fn phone_notification_received(
    title: &str,
    content: &str,
    verify_code: &str,
    source_device: Option<&str>,
) {
    let summary = if title.trim().is_empty() {
        "手机通知流转".to_string()
    } else {
        format!("手机通知 · {}", summarize_text(title, 32))
    };
    let body = if !verify_code.trim().is_empty() {
        format!(
            "{} [验证码: {}]",
            summarize_text(content, 80),
            verify_code.trim()
        )
    } else {
        summarize_text(content, 100)
    };
    notify_desktop(&summary, &body, source_device);
}

/// Emits a critical desktop notification when a remote RingFind request triggers this device.
pub fn ringfind_alert(device_name: &str) {
    let caller = if device_name.trim().is_empty() {
        "小米互联设备"
    } else {
        device_name.trim()
    };
    notify_mishare_desktop("正在查找此设备（响铃中）", "已在电脑端播放响铃提示音", Some(caller));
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
    let Some(path) = file_path.map(std::path::Path::to_path_buf) else {
        notify_mishare_desktop(summary, content, target_device);
        return;
    };
    let summary_owned = summary.to_string();
    let target_owned = target_device.unwrap_or("").to_string();
    let _ = std::thread::Builder::new()
        .name("mishare-notify-action".into())
        .spawn(move || {
            let output = Command::new("notify-send")
                .args([
                    "--app-name",
                    "小米互联",
                    "--icon",
                    "xiaomi-interconnect",
                    "--hint",
                    "string:desktop-entry:com.xiaomi.interconnect",
                    "--urgency=critical",
                    "--expire-time=8000",
                    "--action=default=打开互传窗口",
                    &summary_owned,
                    &body,
                ])
                .output();
            if let Ok(out) = output {
                let clicked = String::from_utf8_lossy(&out.stdout);
                if clicked.trim() == "default" {
                    if let Some(ui_exe) = resolve_ui_executable() {
                        let mut cmd = Command::new(ui_exe);
                        if !target_owned.is_empty() {
                            cmd.arg("--mishare-target").arg(&target_owned);
                        }
                        cmd.arg("--mishare-send").arg(&path);
                        let _ = cmd
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn();
                    }
                }
            }
        });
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
    let Some(path) = open_path else {
        notify_mishare_desktop(summary, content, source_device);
        return;
    };
    let summary_owned = summary.to_string();
    let _ = std::thread::Builder::new()
        .name("mishare-recv-notify".into())
        .spawn(move || {
            let output = Command::new("notify-send")
                .args([
                    "--app-name",
                    "小米互联",
                    "--icon",
                    "xiaomi-interconnect",
                    "--hint",
                    "string:desktop-entry:com.xiaomi.interconnect",
                    "--urgency=critical",
                    "--expire-time=8000",
                    "--action=default=查看文件",
                    &summary_owned,
                    &body,
                ])
                .output();
            if let Ok(out) = output {
                if String::from_utf8_lossy(&out.stdout).trim() == "default" {
                    let target = if path.exists() {
                        path
                    } else {
                        crate::continuity::channel_rpc::resolve_download_dir()
                    };
                    let _ = Command::new("xdg-open")
                        .arg(target)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                }
            }
        });
}

fn notify_mishare_desktop(summary: &str, content: &str, source_device: Option<&str>) {
    if !session_has_desktop() {
        return;
    }
    let body = match source_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_string(),
    };
    let mut args = vec![
        "--app-name".to_string(),
        "小米互联".to_string(),
        "--icon".to_string(),
        "xiaomi-interconnect".to_string(),
        "--hint".to_string(),
        "string:desktop-entry:com.xiaomi.interconnect".to_string(),
        "--urgency=critical".to_string(),
        "--expire-time=5000".to_string(),
    ];
    args.push(summary.to_string());
    args.push(body);
    match Command::new("notify-send").args(args).status() {
        Ok(status) if !status.success() => eprintln!("notify-send exited with {status}"),
        Ok(_) => {}
        Err(error) => eprintln!("notify-send failed: {error}"),
    }
}

fn notify_desktop(summary: &str, content: &str, source_device: Option<&str>) {
    if !session_has_desktop() {
        return;
    }
    let body = match source_device {
        Some(device) if !device.is_empty() => format!("{device} · {content}"),
        _ => content.to_owned(),
    };
    // `.status()` waits for notify-send so the notification daemon receives
    // the request before the daemon drops the payload.
    match Command::new("notify-send")
        .args(notify_args(summary, &body))
        .status()
    {
        Ok(status) if !status.success() => eprintln!("notify-send exited with {status}"),
        Ok(_) => {}
        Err(error) => eprintln!("notify-send failed: {error}"),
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

/// Builds the `notify-send` argument list so the exact command is testable.
fn notify_args(summary: &str, body: &str) -> Vec<String> {
    vec![
        "--app-name".to_owned(),
        "小米互联".to_owned(),
        "--icon".to_owned(),
        "xiaomi-interconnect".to_owned(),
        "--hint".to_owned(),
        "string:desktop-entry:com.xiaomi.interconnect".to_owned(),
        summary.to_owned(),
        body.to_owned(),
    ]
}

/// A desktop session exists only when at least one display server is present.
fn session_has_desktop() -> bool {
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_args_pass_summary_and_body_as_plain_arguments() {
        let args = notify_args("收到图片", "Xiaomi 13 · photo.png");
        assert_eq!(
            args,
            [
                "--app-name",
                "小米互联",
                "--icon",
                "xiaomi-interconnect",
                "--hint",
                "string:desktop-entry:com.xiaomi.interconnect",
                "收到图片",
                "Xiaomi 13 · photo.png",
            ]
        );
    }

    #[test]
    fn media_received_without_display_is_a_no_op() {
        if session_has_desktop() {
            // A real desktop may lack notify-send; the point of this test is
            // that no process is spawned without a display server.
            return;
        }
        media_received("视频", "clip.mp4", Some("Xiaomi 13"));
    }

    #[test]
    fn receiving_notification_uses_a_distinct_summary() {
        let args = notify_args("正在接收图片", "Xiaomi 17 · photo.heic");
        assert_eq!(args[6], "正在接收图片");
        assert_eq!(args[7], "Xiaomi 17 · photo.heic");
    }
    #[test]
    fn summarize_text_flattens_and_truncates() {
        assert_eq!(summarize_text("hello world", 20), "hello world");
        assert_eq!(
            summarize_text("line 1\n\n  line 2  \nline 3", 50),
            "line 1 line 2 line 3"
        );
        assert_eq!(
            summarize_text("abcdefghijklmnopqrstuvwxyz", 10),
            "abcdefghij..."
        );
        assert_eq!(summarize_text("   \n\t  \n  ", 10), "");
        assert_eq!(summarize_text("你好世界，这是测试", 4), "你好世界...");
    }

    #[test]
    fn text_received_args_use_standard_summary() {
        let preview = summarize_text("测试验证码 123456", 60);
        let args = notify_args("收到剪贴板", &format!("Xiaomi 13 · {preview}"));
        assert_eq!(args[6], "收到剪贴板");
        assert_eq!(args[7], "Xiaomi 13 · 测试验证码 123456");
    }
}
