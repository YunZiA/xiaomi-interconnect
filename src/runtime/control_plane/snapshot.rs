//! JSON v1 只读诊断快照（`service.snapshot` 与 `ui.full_snapshot`）组装。

use crate::host::notification_preferences::NotificationPreferences;
use crate::host::storage::ClipboardRecord;
use crate::runtime::clipboard_source::history_with_device_names;
use crate::runtime::radio_diagnostics::{
    ServiceApiSnapshot, UiNotificationHistoryItem, UiRecentAppSnapshot,
};
use crate::runtime::Runtime;
use crate::service_api::success as service_api_success;
use crate::service_api::Response as ServiceApiResponse;
use crate::services::file_transfer::engine::TransferProgress;
use crate::services::hotspot::HotspotDeviceState;
use crate::services::mirror::session::MiPlayStreamStats;
use crate::services::notify_trans::ClientStatus;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;

/// 强类型远端设备电量和充电状态摘要。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiDeviceProfileSnapshot {
    pub device_id: String,
    pub battery: Option<u8>,
    pub charging_state: Option<u8>,
    pub charging: bool,
    pub from_cloud: bool,
    pub update_time: Option<u64>,
}

/// 对外 `ui.full_snapshot` 的 v1 只读诊断模型，包含额外的诊断数据。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiFullSnapshot {
    #[serde(flatten)]
    pub service: ServiceApiSnapshot,
    pub local_device_name: String,
    pub local_device_id: String,
    pub history: Vec<ClipboardRecord>,
    pub clipboard_apply_outcomes: Vec<crate::runtime::clipboard_store::ClipboardApplyOutcome>,
    pub clipboard_publications:
        Vec<crate::runtime::clipboard_publication::ClipboardPublicationSnapshot>,
    pub transfers: Vec<TransferProgress>,
    pub notifications: Vec<UiNotificationHistoryItem>,
    pub notification_relay: Vec<ClientStatus>,
    pub device_profiles: Vec<UiDeviceProfileSnapshot>,
    pub ringfind_active: bool,
    pub ringfind_operations: Vec<crate::services::ringfind::remote_state::RemoteRingSnapshot>,
    pub ringfind_status_event_id: u64,
    pub ringfind_status_message: Option<String>,
    pub mirror_active: bool,
    pub mirror_device: Option<String>,
    pub mirror_devices: Vec<String>,
    pub mirror_operation_states:
        HashMap<String, crate::services::mirror::session::CastSessionState>,
    pub mirror_stats: Option<MiPlayStreamStats>,
    pub mirror_device_stats: HashMap<String, MiPlayStreamStats>,
    pub hotspot_devices: Vec<HotspotDeviceState>,
    pub recent_apps: Vec<UiRecentAppSnapshot>,
    pub history_persistence_enabled: bool,
    pub history_ttl_seconds: i64,
    pub spoof_as_pad: bool,
    pub device_profile: crate::host::device_profile::DeviceProfileState,
    #[serde(flatten)]
    pub notification_preferences: NotificationPreferences,
    pub tray_flash_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub mishare_save_dir: String,
    pub autostart_enabled: bool,
    pub windows_context_menu_enabled: bool,
    pub windows_sendto_enabled: bool,
    pub account_user_name: String,
}

impl Runtime {
    pub(crate) fn service_api_snapshot(self: &Arc<Self>) -> serde_json::Value {
        serde_json::to_value(self.service_api_snapshot_typed()).unwrap_or(serde_json::Value::Null)
    }

    /// 组装 v1 只读诊断完整快照。应用订阅只读取所属业务的数据。
    pub(crate) fn ui_full_snapshot_typed(self: &Arc<Self>) -> UiFullSnapshot {
        let service = self.service_api_snapshot_typed();
        let history = history_with_device_names(self).unwrap_or_default();
        let transfers = self.file_transfer.list_transfers();
        let notifications = self.notification_page(0, usize::MAX);
        let device_profiles = self
            .plugin_host
            .deviceprofile
            .remote_devices()
            .into_iter()
            .map(|info| UiDeviceProfileSnapshot {
                charging: info.is_charging(),
                from_cloud: info.from_cloud,
                device_id: info.dev_id,
                battery: info.battery,
                charging_state: info.charging_state,
                update_time: info.update_time,
            })
            .collect();
        let account_user_name = self
            .current_credential()
            .and_then(|token| token.user_name)
            .unwrap_or_else(|| "未登录".to_string());
        let ringfind = self.plugin_host.ringfind.impl_handle();
        let status_event = ringfind.latest_status_event();
        let ringfind_status_event_id = status_event.as_ref().map_or(0, |(sequence, _)| *sequence);
        let ringfind_status_message = status_event.map(|(_, message)| message);
        let (active_mirror_devices, mirror_stats, mirror_device_stats, recent_apps) =
            self.mirror_details();
        UiFullSnapshot {
            service,
            clipboard_apply_outcomes: self.clipboard_apply_outcomes(),
            clipboard_publications: self.clipboard.outbound.snapshots(),
            local_device_name: self.device_name(),
            local_device_id: self.local_application_id(),
            history,
            transfers,
            notifications,
            notification_relay: self.plugin_host.notify_trans.client_statuses(),
            device_profiles,
            ringfind_active: ringfind.is_ringing() || ringfind.has_remote_activity(),
            ringfind_operations: ringfind.remote_snapshots(),
            ringfind_status_event_id,
            ringfind_status_message,
            mirror_active: !active_mirror_devices.is_empty(),
            mirror_device: active_mirror_devices.first().cloned(),
            mirror_devices: active_mirror_devices,
            mirror_operation_states: self.plugin_host.cast.operation_states(),
            mirror_stats,
            mirror_device_stats,
            hotspot_devices: self.plugin_host.hotspot.all_device_states(),
            recent_apps,
            history_persistence_enabled: self.history_persistence_enabled(),
            history_ttl_seconds: i64::from(self.get_history_ttl_seconds()),
            spoof_as_pad: self.spoof_as_pad(),
            device_profile: self.device_profile_state(),
            notification_preferences: self.notification_preferences(),
            tray_flash_enabled: self.tray_flash_enabled(),
            clipboard_sync_enabled: self.clipboard_sync_enabled(),
            mishare_save_dir: self.mishare_save_dir().unwrap_or_else(|| {
                self.file_transfer
                    .download_dir()
                    .to_string_lossy()
                    .into_owned()
            }),
            autostart_enabled: crate::host::autostart::is_enabled().unwrap_or(false),
            windows_context_menu_enabled:
                crate::host::windows_context_menu::is_context_menu_enabled().unwrap_or(false),
            windows_sendto_enabled: crate::host::windows_context_menu::is_sendto_enabled()
                .unwrap_or(false),
            account_user_name,
        }
    }

    pub(super) fn handle_ui_full_snapshot(self: &Arc<Self>) -> ServiceApiResponse {
        service_api_success(
            serde_json::to_value(self.ui_full_snapshot_typed()).unwrap_or(serde_json::Value::Null),
        )
    }
}
