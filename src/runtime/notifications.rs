//! 展示已经接收并写入历史的手机通知，遵循桌面通知开关并解析应用图标。

use super::Runtime;
use crate::services::notify_trans::NotificationMessage;

impl Runtime {
    /// 只负责桌面提示；历史写入和去重由 NotifyTransService 的接收入口负责。
    pub(crate) fn present_phone_notification(&self, peer_id: &str, message: &NotificationMessage) {
        self.changes.notify(super::Domain::Notification);
        let icon = self.notification_icons.resolve(&message.package_name);
        if !self.notifications_enabled() {
            tracing::info!(
                "Phone notification presentation skipped: desktop notifications are disabled"
            );
            return;
        }
        tracing::info!("Presenting forwarded phone notification on desktop");
        let source = if message.device_name.is_empty() {
            peer_id
        } else {
            &message.device_name
        };
        crate::host::notify::phone_notification_received(
            &message.package_name,
            &message.title,
            &message.content,
            &message.verify_code,
            Some(source),
            icon.as_deref(),
        );
    }
}
