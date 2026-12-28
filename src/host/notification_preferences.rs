//! 桌面弹窗的本机偏好。配置文件、设置 IPC 和只读快照共用同一组字段名。

use serde::{Deserialize, Deserializer, Serialize};

/// 同一业务的发送、接收和进度提示共用一个分类，不控制业务本身的启停。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum NotificationCategory {
    Clipboard,
    MiShare,
    PhoneNotification,
    RingFind,
}

impl NotificationCategory {
    pub(crate) const ALL: [Self; 4] = [
        Self::Clipboard,
        Self::MiShare,
        Self::PhoneNotification,
        Self::RingFind,
    ];
}

/// 总开关只影响投递，关闭期间仍保留各分类的原始选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct NotificationPreferences {
    #[serde(rename = "notifications_enabled", deserialize_with = "read_switch")]
    pub(crate) enabled: bool,
    #[serde(
        rename = "clipboard_notification_enabled",
        deserialize_with = "read_switch"
    )]
    clipboard: bool,
    #[serde(
        rename = "mishare_notification_enabled",
        deserialize_with = "read_switch"
    )]
    mishare: bool,
    #[serde(
        rename = "phone_notification_enabled",
        deserialize_with = "read_switch"
    )]
    phone: bool,
    #[serde(
        rename = "ringfind_notification_enabled",
        deserialize_with = "read_switch"
    )]
    ringfind: bool,
}

// 旧配置缺字段时沿用默认开启。显式给出非法值时仅关闭该项，避免整份配置解析失败并重建设备身份。
fn read_switch<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?
        .as_bool()
        .unwrap_or(false))
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self::uniform(true)
    }
}

impl NotificationPreferences {
    /// 权威配置不可读时禁止弹窗，不能把读取失败当作首次启动。
    pub(crate) const DISABLED: Self = Self::uniform(false);

    const fn uniform(enabled: bool) -> Self {
        Self {
            enabled,
            clipboard: enabled,
            mishare: enabled,
            phone: enabled,
            ringfind: enabled,
        }
    }

    /// 设置页展示和修改的是分类原值，不受总开关影响。
    pub(crate) fn is_enabled(&self, category: NotificationCategory) -> bool {
        match category {
            NotificationCategory::Clipboard => self.clipboard,
            NotificationCategory::MiShare => self.mishare,
            NotificationCategory::PhoneNotification => self.phone,
            NotificationCategory::RingFind => self.ringfind,
        }
    }

    pub(crate) fn set(&mut self, category: NotificationCategory, enabled: bool) {
        match category {
            NotificationCategory::Clipboard => self.clipboard = enabled,
            NotificationCategory::MiShare => self.mishare = enabled,
            NotificationCategory::PhoneNotification => self.phone = enabled,
            NotificationCategory::RingFind => self.ringfind = enabled,
        }
    }

    /// 桌面投递须同时满足总开关与对应业务偏好。
    pub(crate) fn allows(&self, category: NotificationCategory) -> bool {
        self.enabled && self.is_enabled(category)
    }
}
