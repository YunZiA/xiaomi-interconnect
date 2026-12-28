//! 本机桌面提醒偏好的读写与已入库手机通知的展示。

use super::{Domain, Runtime};
use crate::host::notification_preferences::{NotificationCategory, NotificationPreferences};
use crate::services::notify_trans::NotificationMessage;

impl Runtime {
    /// 一次读取同一版本的总开关和分类偏好，配置锁异常时禁止投递。
    pub(crate) fn notification_preferences(&self) -> NotificationPreferences {
        self.settings
            .read()
            .map(|config| config.notification_preferences)
            .unwrap_or(NotificationPreferences::DISABLED)
    }

    /// 本机弹窗无需更新 SDK 宿主或重发广播。只在写事务内修改目标偏好，保留其他窗口的并发选择。
    fn update_notification_preferences(
        &self,
        update: impl FnOnce(&mut NotificationPreferences),
    ) -> anyhow::Result<()> {
        self.settings.update(
            |config| update(&mut config.notification_preferences),
            |_| {
                self.changes.notify(Domain::Settings);
                Ok(())
            },
        )?;
        Ok(())
    }

    pub(crate) fn set_notifications_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.update_notification_preferences(|preferences| preferences.enabled = enabled)
    }

    pub(crate) fn set_notification_category(
        &self,
        category: NotificationCategory,
        enabled: bool,
    ) -> anyhow::Result<()> {
        self.update_notification_preferences(|preferences| preferences.set(category, enabled))
    }

    /// 历史已由 NotifyTransService 去重入库。即使弹窗关闭，历史列表仍需刷新并解析图标。
    pub(crate) fn present_phone_notification(&self, message: &NotificationMessage) {
        self.changes.notify(Domain::Notification);
        let icon = self.notification_icons.resolve(&message.package_name);
        crate::host::notify::phone_notification_received(
            &message.package_name,
            &message.title,
            &message.content,
            &message.verify_code,
            icon.as_deref(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_notification_categories_gate_independently_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open_for_test(dir.path()).unwrap();
        let subscriptions = Domain::ALL.map(|domain| (domain, runtime.changes.subscribe(domain)));
        for category in NotificationCategory::ALL {
            runtime.set_notification_category(category, false).unwrap();
            let preferences = runtime.notification_preferences();
            for other in NotificationCategory::ALL {
                assert_eq!(preferences.allows(other), other != category);
            }
            runtime.set_notification_category(category, true).unwrap();
        }

        runtime
            .set_notification_category(NotificationCategory::MiShare, false)
            .unwrap();
        runtime.set_notifications_enabled(false).unwrap();
        for (domain, subscription) in subscriptions {
            assert_eq!(
                subscription.pending(),
                domain == Domain::Settings,
                "{domain:?}"
            );
        }
        runtime.shutdown_daemon_runtime();
        drop(runtime);

        let reopened = Runtime::open_for_test(dir.path()).unwrap();
        let preferences = reopened.notification_preferences();
        assert!(!preferences.enabled);
        for category in NotificationCategory::ALL {
            assert!(!preferences.allows(category));
            assert_eq!(
                preferences.is_enabled(category),
                category != NotificationCategory::MiShare
            );
        }
        reopened.set_notifications_enabled(true).unwrap();
        let preferences = reopened.notification_preferences();
        for category in NotificationCategory::ALL {
            assert_eq!(
                preferences.allows(category),
                category != NotificationCategory::MiShare
            );
        }
        reopened.shutdown_daemon_runtime();
    }
}
