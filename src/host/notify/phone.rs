//! 手机通知的来源应用名称与图片展示；历史列表共用同一名称映射。

use std::path::Path;

use notify_rust::Notification;

use super::{
    desktop_notification, desktop_notifications_allowed, session_has_desktop,
    show_phone_desktop_notification, summarize_text,
};

/// 已知应用使用常用名称；未知应用保留完整包名，避免末段重名造成误认。
pub(crate) fn app_display_name(package_name: &str) -> &str {
    crate::i18n::host::app_display_name(package_name)
}

/// 使用已缓存的应用图标投递手机通知；不等待图标下载，也不修改通知历史。
pub fn phone_notification_received(
    package_name: &str,
    title: &str,
    content: &str,
    verify_code: &str,
    app_icon: Option<&Path>,
) {
    if !session_has_desktop() || !desktop_notifications_allowed() {
        return;
    }
    show_phone_desktop_notification(&notification(
        package_name,
        title,
        content,
        verify_code,
        app_icon,
    ));
}

fn notification(
    package_name: &str,
    title: &str,
    content: &str,
    verify_code: &str,
    app_icon: Option<&Path>,
) -> Notification {
    let app_name = app_display_name(package_name);
    let title = title.trim();
    let summary = if !title.is_empty() && !title.eq_ignore_ascii_case(app_name) {
        summarize_text(title, 32)
    } else if app_name == package_name.trim() {
        crate::i18n::host::notify_phone_fallback_title().to_owned()
    } else {
        app_name.to_owned()
    };
    let code = verify_code.trim();
    let mut body = summarize_text(content, if code.is_empty() { 100 } else { 80 });
    if body == summary {
        body.clear();
    }
    // 按实际可见的预览去重，避免截断正文时丢失验证码。
    if !code.is_empty() && !summary.contains(code) && !body.contains(code) {
        if body.is_empty() {
            body = crate::i18n::host::notify_verify_code_only(code);
        } else {
            body.push_str(&crate::i18n::host::notify_verify_code_suffix(code));
        }
    }
    let mut notification = desktop_notification(&summary, &body, None);
    if let Some(path) = app_icon.filter(|path| path.is_file()) {
        let rounded = crate::host::app_icon_cache::rounded_notification_icon(path).ok();
        let path = rounded.as_deref().unwrap_or(path).to_string_lossy();
        notification.icon(&path);
        // GNOME 46 从 desktop-entry 识别发送者后，内容图标只读 image-path/image-data。
        // 同时设置标准 app_icon 与 image-path，兼容其他 freedesktop 通知实现。
        // Windows 不使用 image_path，避免 notify-rust 将其渲染为正文下方的大图。
        #[cfg(not(target_os = "windows"))]
        notification.image_path(&path);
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
            image::RgbaImage::from_pixel(96, 96, image::Rgba([20, 200, 90, 255]))
                .save(&path)
                .unwrap();
            Self(path)
        }
    }

    impl Drop for CachedIcon {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.with_extension("rounded.png"));
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn desktop_notification_shows_only_title_preview_and_rounded_icon() {
        let icon = CachedIcon::new();
        let notification = notification(
            "com.tencent.mobileqq",
            "示例联系人",
            "新消息",
            "",
            Some(&icon.0),
        );
        assert_eq!(notification.summary, "示例联系人");
        assert_eq!(notification.subtitle, None);
        assert_eq!(notification.body, "新消息");
        let rounded = image::open(&notification.icon).unwrap().into_rgba8();
        assert_eq!(rounded.dimensions(), (96, 96));
        for (x, y) in [(0, 0), (95, 0), (95, 95), (0, 95)] {
            assert_eq!(rounded.get_pixel(x, y)[3], 0);
        }
        assert_eq!(rounded.get_pixel(48, 0).0, [20, 200, 90, 255]);
        assert!(rounded.pixels().any(|p| (1..255).contains(&p[3])));
        let original = image::open(&icon.0).unwrap().into_rgba8();
        assert_eq!(original.get_pixel(0, 0)[3], 255);
        // 发送者仍归属于小米互联，系统通知开关和通知中心分组保持一致。
        assert_eq!(notification.appname, "小米互联");
        #[cfg(target_os = "linux")]
        {
            assert!(notification
                .hints
                .contains(&notify_rust::Hint::ImagePath(notification.icon.clone())));
            assert!(notification
                .hints
                .contains(&notify_rust::Hint::DesktopEntry(
                    "com.xiaomi.interconnect".into()
                )));
        }
    }

    #[test]
    fn refreshed_icon_replaces_rounded_copy_and_preserves_transparency() {
        let icon = CachedIcon::new();
        let build = || notification("com.tencent.mm", "", "新消息", "", Some(&icon.0));
        let first = build();
        let source_time = std::fs::metadata(&icon.0).unwrap().modified().unwrap();
        assert_eq!(
            std::fs::metadata(&first.icon).unwrap().modified().unwrap(),
            source_time
        );

        image::RgbaImage::from_pixel(48, 48, image::Rgba([10, 20, 30, 120]))
            .save(&icon.0)
            .unwrap();
        // 显式改变时间，避免依赖文件系统的时间精度和两次写入的间隔。
        std::fs::File::options()
            .write(true)
            .open(&icon.0)
            .unwrap()
            .set_modified(source_time + std::time::Duration::from_secs(60))
            .unwrap();
        let refreshed = image::open(build().icon).unwrap().into_rgba8();
        assert_eq!(refreshed.dimensions(), (48, 48));
        assert_eq!(refreshed.get_pixel(24, 24).0, [10, 20, 30, 120]);
        assert_eq!(refreshed.get_pixel(0, 0)[3], 0);
    }

    #[test]
    fn failed_rounding_keeps_original_icon() {
        let icon = CachedIcon::new();
        image::RgbaImage::new(128, 128).save(&icon.0).unwrap();
        let n = notification("org.example.chat", "", "新消息", "", Some(&icon.0));
        assert_eq!(n.icon, icon.0.to_string_lossy());
        assert_eq!(n.summary, "手机通知");
    }

    #[test]
    fn missing_or_repeated_title_shows_app_only_once() {
        for title in [" ", " qq "] {
            let n = notification("com.tencent.mobileqq", title, "新消息", "", None);
            assert_eq!(n.summary, "QQ");
            assert_eq!(n.subtitle, None);
            assert_eq!(n.body, "新消息");
        }
    }

    #[test]
    fn title_only_notification_does_not_fill_empty_space_with_metadata() {
        for content in ["", "示例联系人"] {
            let n = notification("com.tencent.mm", "示例联系人", content, "", None);
            assert_eq!(n.summary, "示例联系人");
            assert_eq!(n.subtitle, None);
            assert!(n.body.is_empty());
        }
    }

    #[test]
    fn code_appears_once_even_if_the_preview_would_cut_it_off() {
        let long = format!("{}123456", "示例".repeat(50));
        for (title, content) in [
            ("短信", "验证码 123456"),
            ("验证码 123456", "登录提醒"),
            ("短信", long.as_str()),
            ("短信", ""),
        ] {
            let n = notification("com.android.mms", title, content, "123456", None);
            let visible = format!("{}\n{}", n.summary, n.body);
            assert_eq!(visible.matches("123456").count(), 1);
        }
    }

    #[test]
    fn missing_icon_preserves_app_name_code_and_fallback_without_invalid_image_hint() {
        let missing = std::env::temp_dir().join(format!(
            "missing-notification-icon-{}.png",
            uuid::Uuid::new_v4()
        ));
        for icon in [None, Some(missing.as_path())] {
            let notification = notification("com.tencent.mm", " ", "测试短信", "123456", icon);
            assert_eq!(notification.summary, "微信");
            assert_eq!(notification.subtitle, None);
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

    #[test]
    fn english_locale_localizes_phone_notifications_and_app_names() {
        use crate::i18n::{with_test_locale, Locale};

        with_test_locale(Locale::EnUs, || {
            assert_eq!(app_display_name("com.android.incallui"), "Phone");
            assert_eq!(app_display_name("com.tencent.mm"), "WeChat");
            assert_eq!(app_display_name(""), "System Notification");
            let n = notification("com.tencent.mm", " ", "Hello", "654321", None);
            assert_eq!(n.appname, "Xiaomi Interconnect");
            assert_eq!(n.summary, "WeChat");
            assert_eq!(n.body, "Hello [Code: 654321]");
        });
    }
}
