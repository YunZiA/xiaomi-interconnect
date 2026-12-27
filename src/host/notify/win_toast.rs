//! Windows 手机通知的原生 Toast 投递：来源应用图标以 `appLogoOverride` 小方图标显示在标题左侧。

use std::path::Path;

use tauri_winrt_notification::{Duration, IconCrop, Toast};

pub(super) fn show_phone_notification(
    notification: &notify_rust::Notification,
) -> Result<(), String> {
    // `Toast::new` 默认使用 `Sound::Default`，显式传 `None` 写入 `<audio silent="true"/>` 以保持原有静音行为。
    let mut toast = Toast::new("com.xiaomi.interconnect")
        .title(&notification.summary)
        .text2(&notification.body)
        .sound(None)
        .duration(Duration::Short);
    let icon = Path::new(&notification.icon);
    if icon.is_file() {
        toast = toast.icon(icon, IconCrop::Square, "");
    }
    toast.show().map_err(|error| format!("{error:?}"))
}
