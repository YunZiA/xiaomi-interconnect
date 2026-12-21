//! 手机通知的来源应用名称与图片展示；历史列表共用同一名称映射。

use std::path::Path;

use notify_rust::Notification;

use super::{
    desktop_notification, desktop_notifications_allowed, session_has_desktop,
    show_desktop_notification, summarize_text,
};

/// 已知应用使用常用名称；未知应用保留完整包名，避免末段重名造成误认。
pub(crate) fn app_display_name(package_name: &str) -> &str {
    match package_name.trim() {
        "com.android.incallui" => "电话",
        "com.android.mms" | "com.miui.mms" => "短信",
        "com.tencent.mm" => "微信",
        "com.tencent.mobileqq" => "QQ",
        "com.tencent.wework" => "企业微信",
        "com.alibaba.android.rimet" => "钉钉",
        "com.ss.android.lark" => "飞书",
        "com.xingin.xhs" => "小红书",
        "com.coolapk.market" | "com.Coolapk.market" => "酷安",
        "com.eg.android.AlipayGphone" => "支付宝",
        "com.sankuai.meituan" => "美团",
        "com.jingdong.app.mall" => "京东",
        "com.taobao.taobao" => "淘宝",
        "tv.danmaku.bili" => "哔哩哔哩",
        "" => "系统通知",
        other => other,
    }
}

/// 使用已缓存的应用图标投递手机通知；不等待图标下载，也不修改通知历史。
pub fn phone_notification_received(
    package_name: &str,
    title: &str,
    content: &str,
    verify_code: &str,
    source_device: Option<&str>,
    app_icon: Option<&Path>,
) {
    if !session_has_desktop() || !desktop_notifications_allowed() {
        return;
    }
    show_desktop_notification(&notification(
        package_name,
        title,
        content,
        verify_code,
        source_device,
        app_icon,
    ));
}

fn notification(
    package_name: &str,
    title: &str,
    content: &str,
    verify_code: &str,
    source_device: Option<&str>,
    app_icon: Option<&Path>,
) -> Notification {
    let app_name = app_display_name(package_name);
    let summary = if title.trim().is_empty() {
        app_name.to_owned()
    } else {
        format!("{app_name} · {}", summarize_text(title, 32))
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
    let mut notification = desktop_notification(&summary, &body, source_device);
    if let Some(path) = app_icon.filter(|path| path.is_file()) {
        let path = path.to_string_lossy();
        // GNOME 46 从 desktop-entry 识别发送者后，内容图标只读 image-path/image-data。
        // 同时设置标准 app_icon 与 image-path，兼容其他 freedesktop 通知实现。
        notification.icon(&path).image_path(&path);
    }
    notification
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CachedIcon(std::path::PathBuf);

    impl CachedIcon {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("notification-icon-{}.png", uuid::Uuid::new_v4()));
            image::RgbaImage::new(1, 1).save(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for CachedIcon {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn source_app_name_and_cached_image_survive_desktop_notification_construction() {
        let icon = CachedIcon::new();
        let notification = notification(
            "com.tencent.mobileqq",
            "示例联系人",
            "新消息",
            "",
            Some("示例手机"),
            Some(&icon.0),
        );
        assert_eq!(notification.summary, "QQ · 示例联系人");
        assert_eq!(notification.body, "示例手机 · 新消息");
        assert_eq!(notification.icon, icon.0.to_string_lossy());
        // 发送者仍归属于小米互联，系统通知开关和通知中心分组保持一致。
        assert_eq!(notification.appname, "小米互联");
        #[cfg(target_os = "linux")]
        {
            assert!(notification.hints.contains(&notify_rust::Hint::ImagePath(
                icon.0.to_string_lossy().into_owned()
            )));
            assert!(notification
                .hints
                .contains(&notify_rust::Hint::DesktopEntry(
                    "com.xiaomi.interconnect".into()
                )));
        }
    }

    #[test]
    fn missing_icon_preserves_app_name_code_and_fallback_without_invalid_image_hint() {
        let missing = std::env::temp_dir().join(format!(
            "missing-notification-icon-{}.png",
            uuid::Uuid::new_v4()
        ));
        for icon in [None, Some(missing.as_path())] {
            let notification =
                notification("com.tencent.mm", " ", "测试短信", "123456", None, icon);
            assert_eq!(notification.summary, "微信");
            assert_eq!(notification.body, "测试短信 [验证码: 123456]");
            #[cfg(target_os = "linux")]
            {
                assert_eq!(notification.icon, "xiaomi-interconnect");
                assert!(!notification
                    .hints
                    .iter()
                    .any(|hint| matches!(hint, notify_rust::Hint::ImagePath(_))));
            }
        }
    }

    #[test]
    fn app_labels_cover_default_apps_and_identify_unknown_packages() {
        assert_eq!(app_display_name("com.android.incallui"), "电话");
        assert_eq!(app_display_name("com.tencent.wework"), "企业微信");
        assert_eq!(app_display_name(" com.tencent.mm "), "微信");
        assert_eq!(app_display_name("org.example.chat"), "org.example.chat");
        assert_eq!(app_display_name("net.example.chat"), "net.example.chat");
        assert_eq!(app_display_name(""), "系统通知");
    }
}
