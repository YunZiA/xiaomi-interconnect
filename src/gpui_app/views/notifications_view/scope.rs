//! 通知流转视图的设备范围聚合、筛选匹配与卡片元信息纯逻辑。

use crate::application_api::{NotificationHistoryView, NotificationSource, DeviceInfo, strip_owner_prefix};
use crate::application_api::{ClientPhase, ClientStatus};
use crate::application_api::{AppSnapshot, SharedList};
use std::{collections::HashSet, sync::Arc};

/// 查询词和正文页不影响设备范围。只保留轻量来源与设备列表，避免持有旧的通知正文。
#[derive(Default)]
pub(super) struct ScopeIndex {
    inputs: Option<(SharedList<DeviceInfo>, SharedList<NotificationSource>)>,
    pub(super) options: Vec<NotificationDeviceOption>,
    scope: NotificationDeviceScope,
    /// 全部设备直接读取来源总数，无需创建 ID 集合。
    pub(super) ids: Option<Arc<HashSet<i64>>>,
}

impl ScopeIndex {
    pub(super) fn update(&mut self, snap: &AppSnapshot, selected: &NotificationDeviceScope) -> NotificationDeviceScope {
        let changed = self.inputs.as_ref().is_none_or(|(devices, sources)| {
            !devices.shares_storage(&snap.devices) || !sources.shares_storage(&snap.notification_sources)
        });
        if changed {
            self.options = build_device_options(&snap.devices, &snap.notification_sources);
            self.inputs = Some((snap.devices.clone(), snap.notification_sources.clone()));
        }
        let scope = resolve_effective_scope(selected, &self.options);
        if changed || scope != self.scope {
            self.scope = scope.clone();
            self.ids = (scope != NotificationDeviceScope::All).then(|| {
                Arc::new(snap.notification_sources.iter()
                    .filter(|item| notification_matches_scope(item, &scope, &self.options))
                    .map(|item| item.id).collect())
            });
        }
        scope
    }
}

/// 通知列表当前的设备筛选范围。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum NotificationDeviceScope {
    #[default]
    All,
    DeviceId(String),
    DeviceName(String),
}

impl NotificationDeviceScope {
    pub(super) fn matches_option(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::All, Self::All) => true,
            (Self::DeviceId(a), Self::DeviceId(b)) => a.eq_ignore_ascii_case(b),
            (Self::DeviceName(a), Self::DeviceName(b)) => {
                a.eq_ignore_ascii_case(b)
                    || strip_owner_prefix(a).eq_ignore_ascii_case(&strip_owner_prefix(b))
            }
            _ => false,
        }
    }
}

/// 设备范围下拉浮层中的一个可选设备条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NotificationDeviceOption {
    pub(super) scope: NotificationDeviceScope,
    pub(super) label: String,
    pub(super) match_name: String,
    pub(super) count: usize,
    pub(super) connected: bool,
}

/// 合并当前已发现设备与历史通知中的来源设备，避免同设备因归属前缀或离线状态分裂。
pub(super) fn build_device_options(
    devices: &[DeviceInfo],
    notifications: &[NotificationSource],
) -> Vec<NotificationDeviceOption> {
    let mut options: Vec<NotificationDeviceOption> = Vec::new();

    for dev in devices {
        let dev_id = dev.id.trim();
        let raw_name = dev.name.trim();
        if dev_id.is_empty() && raw_name.is_empty() {
            continue;
        }
        let label = if raw_name.is_empty() {
            dev_id.to_string()
        } else {
            raw_name.to_string()
        };
        let match_name = strip_owner_prefix(&label);
        let scope = if !dev_id.is_empty() {
            NotificationDeviceScope::DeviceId(dev_id.to_string())
        } else {
            NotificationDeviceScope::DeviceName(label.clone())
        };
        if let Some(existing) = options
            .iter_mut()
            .find(|opt| opt.scope.matches_option(&scope))
        {
            existing.connected |= dev.connected();
            continue;
        }
        options.push(NotificationDeviceOption {
            scope,
            label,
            match_name,
            count: 0,
            connected: dev.connected(),
        });
    }

    for item in notifications {
        let peer_id = item.peer_id.trim();
        let display_name = item.display_name();
        let dev_name = display_name.as_str();
        if peer_id.is_empty() && dev_name.is_empty() {
            continue;
        }

        let matched_idx = if !peer_id.is_empty() {
            options
                .iter()
                .position(|opt| matches!(&opt.scope, NotificationDeviceScope::DeviceId(id) if id.eq_ignore_ascii_case(peer_id)))
                .or_else(|| {
                    if dev_name.is_empty() {
                        None
                    } else {
                        let norm_name = strip_owner_prefix(dev_name);
                        options.iter().position(|opt| {
                            opt.match_name.eq_ignore_ascii_case(&norm_name)
                                || opt.label.eq_ignore_ascii_case(dev_name)
                        })
                    }
                })
        } else {
            let norm_name = strip_owner_prefix(dev_name);
            options.iter().position(|opt| {
                opt.match_name.eq_ignore_ascii_case(&norm_name)
                    || opt.label.eq_ignore_ascii_case(dev_name)
            })
        };

        if let Some(idx) = matched_idx {
            options[idx].count += 1;
            continue;
        }

        let label = if !dev_name.is_empty() {
            dev_name.to_string()
        } else {
            peer_id.to_string()
        };
        let match_name = strip_owner_prefix(&label);
        let scope = if !peer_id.is_empty() {
            NotificationDeviceScope::DeviceId(peer_id.to_string())
        } else {
            NotificationDeviceScope::DeviceName(label.clone())
        };
        options.push(NotificationDeviceOption {
            scope,
            label,
            match_name,
            count: 1,
            connected: false,
        });
    }

    options
}

/// 解析当前有效的设备范围：若原选中的离线历史设备已无记录，则平滑回退到「全部设备」。
pub(super) fn resolve_effective_scope(
    selected: &NotificationDeviceScope,
    options: &[NotificationDeviceOption],
) -> NotificationDeviceScope {
    if *selected == NotificationDeviceScope::All {
        return NotificationDeviceScope::All;
    }
    options
        .iter()
        .find(|opt| opt.scope.matches_option(selected))
        .map(|opt| opt.scope.clone())
        .unwrap_or(NotificationDeviceScope::All)
}

/// 判断单条通知是否属于当前设备范围（无 `peer_id` 的旧历史按归一化设备名回退匹配）。
pub(super) fn notification_matches_scope(
    item: &NotificationSource,
    scope: &NotificationDeviceScope,
    options: &[NotificationDeviceOption],
) -> bool {
    match scope {
        NotificationDeviceScope::All => true,
        NotificationDeviceScope::DeviceId(target_id) => {
            let peer_id = item.peer_id.trim();
            if !peer_id.is_empty() {
                return peer_id.eq_ignore_ascii_case(target_id);
            }
            let display_name = item.display_name();
            let dev_name = display_name.as_str();
            if dev_name.is_empty() {
                return false;
            }
            let norm_name = strip_owner_prefix(dev_name);
            options.iter().any(|opt| {
                matches!(&opt.scope, NotificationDeviceScope::DeviceId(id) if id.eq_ignore_ascii_case(target_id))
                    && (opt.match_name.eq_ignore_ascii_case(&norm_name)
                        || opt.label.eq_ignore_ascii_case(dev_name))
            })
        }
        NotificationDeviceScope::DeviceName(target_name) => {
            let display_name = item.display_name();
            let dev_name = display_name.as_str();
            if dev_name.is_empty() {
                return false;
            }
            dev_name.eq_ignore_ascii_case(target_name)
                || strip_owner_prefix(dev_name).eq_ignore_ascii_case(&strip_owner_prefix(target_name))
        }
    }
}

/// 根据设备范围、连接态与流转握手阶段推导空状态文案。
pub(super) fn resolve_empty_state_copy(
    scope: &NotificationDeviceScope,
    scope_label: &str,
    query_empty: bool,
    options: &[NotificationDeviceOption],
    relay_statuses: &[ClientStatus],
) -> (String, String) {
    if !query_empty {
        return ("未找到匹配通知".to_string(), String::new());
    }
    if *scope == NotificationDeviceScope::All {
        return (
            "暂无通知".to_string(),
            "已连接设备收到短信、验证码或应用消息时自动同步至此".to_string(),
        );
    }

    let title = format!("暂无来自 {scope_label} 的通知");
    if let NotificationDeviceScope::DeviceId(target_id) = scope {
        if let Some(status) = relay_statuses
            .iter()
            .find(|s| s.peer_id.trim().eq_ignore_ascii_case(target_id) && s.phase != ClientPhase::Ready)
        {
            return (title, status.description.to_string());
        }
    }

    let is_connected = options
        .iter()
        .find(|opt| opt.scope.matches_option(scope))
        .is_some_and(|opt| opt.connected);
    let subtitle = if is_connected {
        "该设备收到短信、验证码或应用消息时自动同步至此"
    } else {
        "设备离线，重新连接后将自动同步新通知"
    };
    (title, subtitle.to_string())
}

/// 通知卡片展示所需的归一化元信息，负责去重与空值回退。
pub(super) struct NotificationCardMeta {
    pub(super) app_tag: Option<String>,
    pub(super) device_label: Option<String>,
    pub(super) time_label: String,
    pub(super) badge_char: String,
    pub(super) copy_text: String,
}

/// 从 `NotificationHistoryView` 推导卡片元信息：当标题已等同于应用名时不重复展示应用标签。
pub(super) fn build_notification_card_meta(item: &NotificationHistoryView) -> NotificationCardMeta {
    let app_trimmed = item.app_label.trim();
    let title_trimmed = item.title.trim();
    let app_tag = if app_trimmed.is_empty() || app_trimmed.eq_ignore_ascii_case(title_trimmed) {
        None
    } else {
        Some(app_trimmed.to_string())
    };
    let dev_trimmed = item.device_name.trim();
    let device_label = if dev_trimmed.is_empty() {
        None
    } else {
        Some(dev_trimmed.to_string())
    };
    let time_trimmed = item.time_label.trim();
    let time_label = if !time_trimmed.is_empty() {
        time_trimmed.to_string()
    } else if item.timestamp_ms > 0 {
        let formatted = crate::application_api::format_local_transfer_time(item.timestamp_ms);
        if formatted.is_empty() {
            "刚刚".to_string()
        } else {
            formatted
        }
    } else {
        "刚刚".to_string()
    };
    let badge_char = app_trimmed
        .chars()
        .next()
        .or_else(|| title_trimmed.chars().next())
        .unwrap_or('通')
        .to_string();
    let copy_text = if item.content.is_empty() {
        item.title.clone()
    } else {
        item.content.clone()
    };
    NotificationCardMeta {
        app_tag,
        device_label,
        time_label,
        badge_char,
        copy_text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_device(id: &str, name: &str, connected: bool) -> DeviceInfo {
        DeviceInfo::from_json(&json!({
            "device_id": id,
            "device_name": name,
            "connection_state": if connected { "connected" } else { "not_connected" },
            "sync_capable": connected,
        }))
    }

    fn sample_notification(
        id: i64,
        app_label: &str,
        title: &str,
        content: &str,
        device_name: &str,
        peer_id: &str,
        time_label: &str,
    ) -> NotificationHistoryView {
        NotificationHistoryView {
            id,
            package_name: "com.example.app".to_string(),
            app_label: app_label.to_string(),
            app_icon_path: None,
            category: String::new(),
            title: title.to_string(),
            content: content.to_string(),
            verify_code: String::new(),
            device_name: device_name.to_string(),
            peer_id: peer_id.to_string(),
            timestamp_ms: 0,
            time_label: time_label.to_string(),
        }
    }

    #[test]
    fn scope_index_reuses_ids_and_invalidates_when_sources_change() {
        let mut snapshot = AppSnapshot::default();
        snapshot.devices.push(sample_device("fixture-peer", "示例手机", true));
        snapshot.notification_sources.push(NotificationSource {
            id: 1, device_name: "示例用户的示例手机".into(), peer_id: String::new(),
        });
        let mut index = ScopeIndex::default();
        let scope = NotificationDeviceScope::DeviceId("fixture-peer".into());
        assert_eq!(index.update(&snapshot, &scope), scope);
        let old = index.ids.clone().unwrap();
        assert!(old.contains(&1));
        index.update(&snapshot, &scope);
        assert!(Arc::ptr_eq(&old, index.ids.as_ref().unwrap()));
        snapshot.notification_sources.clear();
        index.update(&snapshot, &scope);
        assert!(index.ids.as_ref().unwrap().is_empty());
        assert_eq!(old.len(), 1);
        snapshot.devices.clear();
        assert_eq!(index.update(&snapshot, &scope), NotificationDeviceScope::All);
        assert!(index.ids.is_none());
    }

    #[test]
    fn device_options_merge_online_device_with_stripped_history_and_keep_offline_history() {
        let devices = vec![sample_device("DEV-01", "测试用户的示例手机", true)];
        let notifications = vec![
            sample_notification(1, "示例聊天", "联系人A", "第一条", "示例手机", "dev-01", "20:22"),
            sample_notification(2, "示例聊天", "联系人B", "第二条", "示例手机", "", "20:23"),
            sample_notification(3, "示例邮箱", "收件箱", "第三条", "离线平板", "DEV-02", "19:00"),
        ];

        let notifications = sources(&notifications);
        let options = build_device_options(&devices, &notifications);
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].scope, NotificationDeviceScope::DeviceId("DEV-01".into()));
        assert_eq!(options[0].count, 2);
        assert!(options[0].connected);
        assert_eq!(options[1].scope, NotificationDeviceScope::DeviceId("DEV-02".into()));
        assert_eq!(options[1].label, "离线平板");
        assert_eq!(options[1].count, 1);
        assert!(!options[1].connected);
    }

    #[test]
    fn scope_matching_supports_all_device_id_and_legacy_name_fallback() {
        let devices = vec![sample_device("DEV-01", "测试用户的示例手机", true)];
        let notifications = vec![
            sample_notification(1, "示例聊天", "联系人A", "正文1", "示例手机", "DEV-01", "20:22"),
            sample_notification(2, "示例聊天", "联系人B", "正文2", "示例手机", "", "20:23"),
            sample_notification(3, "示例邮箱", "收件箱", "正文3", "另一台设备", "DEV-02", "19:00"),
        ];
        let notifications = sources(&notifications);
        let options = build_device_options(&devices, &notifications);
        let scope_dev1 = NotificationDeviceScope::DeviceId("dev-01".into());
        let scope_dev2 = NotificationDeviceScope::DeviceId("DEV-02".into());

        assert!(notification_matches_scope(&notifications[0], &NotificationDeviceScope::All, &options));
        assert!(notification_matches_scope(&notifications[0], &scope_dev1, &options));
        assert!(notification_matches_scope(&notifications[1], &scope_dev1, &options));
        assert!(!notification_matches_scope(&notifications[2], &scope_dev1, &options));
        assert!(notification_matches_scope(&notifications[2], &scope_dev2, &options));
    }

    fn sources(rows: &[NotificationHistoryView]) -> Vec<NotificationSource> {
        rows.iter().map(|row| NotificationSource {
            id: row.id, peer_id: row.peer_id.clone(), device_name: row.device_name.clone(),
        }).collect()
    }

    #[test]
    fn resolve_effective_scope_falls_back_to_all_when_device_disappears() {
        let options = vec![NotificationDeviceOption {
            scope: NotificationDeviceScope::DeviceId("DEV-01".into()),
            label: "示例手机".into(),
            match_name: "示例手机".into(),
            count: 0,
            connected: true,
        }];
        let active = resolve_effective_scope(&NotificationDeviceScope::DeviceId("dev-01".into()), &options);
        assert_eq!(active, NotificationDeviceScope::DeviceId("DEV-01".into()));

        let missing = resolve_effective_scope(&NotificationDeviceScope::DeviceId("DEV-99".into()), &options);
        assert_eq!(missing, NotificationDeviceScope::All);
    }

    #[test]
    fn empty_state_copy_prefers_relay_permission_hint_for_single_device() {
        let options = vec![NotificationDeviceOption {
            scope: NotificationDeviceScope::DeviceId("DEV-01".into()),
            label: "示例手机".into(),
            match_name: "示例手机".into(),
            count: 0,
            connected: true,
        }];
        let statuses = vec![ClientStatus {
            peer_id: "dev-01".into(),
            phase: ClientPhase::PermissionDenied,
            description: "等待手机授予通知流转权限，授权后将继续协商",
        }];
        let (title, subtitle) = resolve_empty_state_copy(
            &NotificationDeviceScope::DeviceId("DEV-01".into()),
            "示例手机",
            true,
            &options,
            &statuses,
        );
        assert_eq!(title, "暂无来自 示例手机 的通知");
        assert_eq!(subtitle, statuses[0].description);
    }

    #[test]
    fn card_meta_preserves_distinct_app_tag_and_device_fields() {
        let item = sample_notification(
            1,
            "示例聊天",
            "示例群聊(3条新消息)",
            "发送了一条测试消息",
            "示例设备",
            "DEV-01",
            "20:22",
        );
        let meta = build_notification_card_meta(&item);
        assert_eq!(meta.app_tag.as_deref(), Some("示例聊天"));
        assert_eq!(meta.device_label.as_deref(), Some("示例设备"));
        assert_eq!(meta.time_label, "20:22");
        assert_eq!(meta.badge_char, "示");
        assert_eq!(meta.copy_text, "发送了一条测试消息");
    }

    #[test]
    fn card_meta_deduplicates_app_tag_when_matching_title() {
        let item = sample_notification(
            2,
            " ExampleApp ",
            "exampleapp",
            "系统通知正文",
            "示例设备",
            "DEV-01",
            "09:15",
        );
        let meta = build_notification_card_meta(&item);
        assert_eq!(meta.app_tag, None);
    }

    #[test]
    fn card_meta_falls_back_for_empty_content_device_and_time() {
        let item = sample_notification(3, "", "新提醒", "", "  ", "", "");
        let meta = build_notification_card_meta(&item);
        assert_eq!(meta.app_tag, None);
        assert_eq!(meta.device_label, None);
        assert_eq!(meta.time_label, "刚刚");
        assert_eq!(meta.badge_char, "新");
        assert_eq!(meta.copy_text, "新提醒");
    }

    #[test]
    fn card_meta_formats_valid_timestamp_when_time_label_is_blank() {
        let mut item = sample_notification(4, "示例应用", "通知标题", "正文", "示例设备", "DEV-01", "");
        let dt = chrono::Local::now();
        item.timestamp_ms = dt.timestamp_millis();
        let meta = build_notification_card_meta(&item);
        assert_eq!(meta.time_label, dt.format("%H:%M").to_string());
    }
}
