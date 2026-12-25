//! 剪贴板来源名称与已发现设备的关联。

use super::Runtime;
use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
use crate::host::storage::ClipboardRecord;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) fn needs_device_name(device_id: &str, name: &str) -> bool {
    let device_id = device_id.trim();
    if device_id.len() != 8 || !device_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let name = name.trim();
    name.is_empty()
        || name == "Xiaomi Device"
        || name
            .strip_prefix("Xiaomi Device (")
            .and_then(|value| value.strip_suffix(')'))
            .is_some_and(|value| value.eq_ignore_ascii_case(device_id))
}

fn matching_device_name<'a>(
    device_id: &str,
    candidates: impl Iterator<Item = (&'a str, &'a str)>,
) -> Option<&'a str> {
    candidates
        .filter(|(candidate_id, _)| candidate_id.eq_ignore_ascii_case(device_id.trim()))
        .map(|(_, name)| name.trim())
        .find(|name| !name.is_empty() && *name != "Xiaomi Device" && !name.starts_with("Xiaomi Device ("))
}

pub(super) struct ClipboardDeviceNames {
    devices: Vec<DiscoveredXiaomiDevice>,
    data_dir: PathBuf,
    account_uid: Option<String>,
    saved: Option<Map<String, Value>>,
}

impl ClipboardDeviceNames {
    pub(super) fn new(runtime: &Arc<Runtime>) -> Self {
        Self {
            devices: runtime.current_visible_discovered_devices(),
            data_dir: runtime.identity_data_dir(),
            account_uid: runtime.current_credential().map(|token| token.user_id),
            saved: None,
        }
    }

    pub(super) fn resolve(&mut self, device_id: &str, current_name: &str) -> Option<&str> {
        if !needs_device_name(device_id, current_name) {
            return None;
        }
        if let Some(name) = matching_device_name(
            device_id,
            self.devices.iter().map(|device| (device.device_id.as_str(), device.device_name.as_str())),
        ) {
            return Some(name);
        }
        let saved = self.saved.get_or_insert_with(|| {
            crate::continuity::discovery::endpoint_cache::load_account_endpoints(&self.data_dir, self.account_uid.as_deref()).unwrap_or_default()
        });
        matching_device_name(
            device_id,
            saved.iter().filter_map(|(id, value)| {
                value.get("device_name").and_then(Value::as_str).map(|name| (id.as_str(), name))
            }),
        )
    }

    fn apply_history(&mut self, records: &mut [ClipboardRecord]) {
        for record in records {
            if !record.is_across_devices {
                continue;
            }
            let Some(device_id) = record.source_device_id.as_deref() else {
                continue;
            };
            if let Some(name) = self.resolve(device_id, record.source_device_name.as_deref().unwrap_or("")) {
                record.source_device_name = Some(name.to_owned());
            }
        }
    }
}

pub(super) fn history_with_device_names(runtime: &Arc<Runtime>) -> anyhow::Result<Vec<ClipboardRecord>> {
    runtime.clipboard_page(0, usize::MAX)
}

impl Runtime {
    /// 只为本次查询解析来源名称，不加载正文。返回值按工作台展示顺序排列。
    pub(crate) fn clipboard_headers(self: &Arc<Self>, offset: usize, limit: usize) -> anyhow::Result<Vec<ClipboardRecord>> {
        Ok(resolve_names(self, self.history.headers(offset, limit)?))
    }

    pub(crate) fn fill_clipboard_content(&self, records: &mut [ClipboardRecord]) -> anyhow::Result<()> {
        self.history.fill_content(records)
    }

    pub(crate) fn clipboard_page(self: &Arc<Self>, offset: usize, limit: usize) -> anyhow::Result<Vec<ClipboardRecord>> {
        let records = self.history.page(offset, limit)?;
        Ok(resolve_names(self, records))
    }
}

fn resolve_names(runtime: &Arc<Runtime>, mut records: Vec<ClipboardRecord>) -> Vec<ClipboardRecord> {
    if !records.iter().any(|record| {
        record.is_across_devices
            && record.source_device_id.as_deref().is_some_and(|id| {
                needs_device_name(id, record.source_device_name.as_deref().unwrap_or(""))
            })
    }) {
        return records;
    }
    let mut names = ClipboardDeviceNames::new(runtime);
    names.apply_history(&mut records);
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_resolve_only_to_the_matching_device() {
        let candidates = [("A1B2C3D4", "Xiaomi 15S Pro"), ("B2C3D4E5", "K60 Pro")];
        assert!(needs_device_name("b2c3d4e5", "Xiaomi Device (B2C3D4E5)"));
        assert_eq!(matching_device_name("b2c3d4e5", candidates.into_iter()), Some("K60 Pro"));
        assert_eq!(matching_device_name("AAAAAAAA", candidates.into_iter()), None);
        assert!(!needs_device_name("A1B2C3D4", "Xiaomi Device (B2C3D4E5)"));
    }

    #[test]
    fn actual_names_and_unidentifiable_sources_are_preserved() {
        assert!(!needs_device_name("B2C3D4E5", "My phone"));
        assert!(!needs_device_name("BLE_GATT", "Xiaomi Phone"));
        assert!(needs_device_name("B2C3D4E5", ""));
        assert_eq!(
            matching_device_name("B2C3D4E5", [("B2C3D4E5", "Xiaomi Device (B2C3D4E5)")].into_iter()),
            None,
        );
    }

    #[test]
    fn legacy_history_uses_the_matching_saved_name_without_changing_other_records() {
        fn record(device_id: &str, name: &str, is_across_devices: bool) -> ClipboardRecord {
            ClipboardRecord {
                id: 1,
                content: "text".to_string(),
                mime_type: "text/plain".to_string(),
                is_across_devices,
                source_device_id: Some(device_id.to_string()),
                source_device_name: Some(name.to_string()),
                source_device_type: Some("phone".to_string()),
                created_at_ms: 0,
                is_favorite: false,
            }
        }

        let saved = serde_json::json!({
            "B2C3D4E5": { "device_name": "K60 Pro" },
            "A1B2C3D4": { "device_name": "Xiaomi 15S Pro" }
        }).as_object().unwrap().clone();
        let mut names = ClipboardDeviceNames {
            devices: Vec::new(),
            data_dir: std::path::PathBuf::new(),
            account_uid: Some("fixture-account".into()),
            saved: Some(saved),
        };
        let mut records = [
            record("b2c3d4e5", "Xiaomi Device (B2C3D4E5)", true),
            record("A1B2C3D4", "Xiaomi Device (A1B2C3D4)", true),
            record("AAAAAAAA", "Xiaomi Device (AAAAAAAA)", true),
            record("B2C3D4E5", "已命名手机", true),
            record("B2C3D4E5", "Xiaomi Device (B2C3D4E5)", false),
        ];
        names.apply_history(&mut records);
        assert_eq!(records[0].source_device_name.as_deref(), Some("K60 Pro"));
        assert_eq!(records[1].source_device_name.as_deref(), Some("Xiaomi 15S Pro"));
        assert_eq!(records[2].source_device_name.as_deref(), Some("Xiaomi Device (AAAAAAAA)"));
        assert_eq!(records[3].source_device_name.as_deref(), Some("已命名手机"));
        assert_eq!(records[4].source_device_name.as_deref(), Some("Xiaomi Device (B2C3D4E5)"));
    }
}
