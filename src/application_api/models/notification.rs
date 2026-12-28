//! 通知历史视图。

use super::*;

pub use crate::services::notify_trans::NotificationSource;

impl NotificationSource {
    pub(crate) fn display_name(&self) -> String {
        if self.device_name.is_empty() || self.device_name == "小米手机" {
            crate::i18n::device::default_phone_name().into()
        } else {
            strip_owner_prefix(&self.device_name)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotificationHistoryView {
    pub id: i64,
    pub package_name: String,
    pub app_label: String,
    pub app_icon_path: Option<PathBuf>,
    pub category: String,
    pub title: String,
    pub content: String,
    pub verify_code: String,
    pub device_name: String,
    pub peer_id: String,
    pub timestamp_ms: i64,
    pub time_label: String,
}

impl NotificationHistoryView {
    pub fn app_display_name(package_name: &str) -> String {
        crate::host::notify::app_display_name(package_name).to_owned()
    }

    /// 动态派生的来源设备名（空值或默认占位符按当前语言投影）。
    pub fn localized_device_name(&self) -> &str {
        if self.device_name.is_empty() || self.device_name == "小米手机" {
            crate::i18n::device::default_phone_name()
        } else {
            &self.device_name
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        id: i64,
        raw_package_name: &str,
        app_icon_path: Option<String>,
        raw_category: &str,
        raw_title: &str,
        raw_content: &str,
        raw_verify_code: &str,
        raw_device_name: &str,
        raw_peer_id: &str,
        timestamp_ms: i64,
    ) -> Self {
        let package_name = raw_package_name.trim().to_string();
        let app_label = Self::app_display_name(&package_name);
        let app_icon_path = app_icon_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let title = raw_title.trim().to_string();
        let resolved_title = if title.is_empty() {
            app_label.clone()
        } else {
            title
        };
        Self {
            id,
            package_name,
            app_label,
            app_icon_path,
            category: raw_category.trim().to_string(),
            title: resolved_title,
            content: raw_content.trim().to_string(),
            verify_code: raw_verify_code.trim().to_string(),
            device_name: strip_owner_prefix(raw_device_name.trim()),
            peer_id: raw_peer_id.trim().to_string(),
            timestamp_ms,
            time_label: format_local_transfer_time(timestamp_ms),
        }
    }

    /// 从强类型 [`UiNotificationHistoryItem`] 构造通知历史视图。
    pub(crate) fn from_snapshot_item(item: &UiNotificationHistoryItem) -> Self {
        let raw_dev = if item.item.device_name.trim().is_empty() {
            "小米手机"
        } else {
            item.item.device_name.as_str()
        };
        Self::build(
            item.item.id,
            &item.item.package_name,
            item.app_icon_path.clone(),
            &item.item.category,
            &item.item.title,
            &item.item.content,
            &item.item.verify_code,
            raw_dev,
            &item.item.peer_id,
            item.item.timestamp_ms,
        )
    }

    #[cfg(test)]
    pub fn from_json(val: &Value) -> Self {
        Self::build(
            val.get("id").and_then(Value::as_i64).unwrap_or(0),
            val.get("package_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            val.get("app_icon_path")
                .and_then(Value::as_str)
                .map(str::to_owned),
            val.get("category").and_then(Value::as_str).unwrap_or(""),
            val.get("title").and_then(Value::as_str).unwrap_or(""),
            val.get("content").and_then(Value::as_str).unwrap_or(""),
            val.get("verify_code").and_then(Value::as_str).unwrap_or(""),
            val.get("device_name")
                .and_then(Value::as_str)
                .unwrap_or("小米手机"),
            val.get("peer_id").and_then(Value::as_str).unwrap_or(""),
            val.get("timestamp_ms").and_then(Value::as_i64).unwrap_or(0),
        )
    }
}
