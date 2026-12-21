//! 运行时状态快照与 UI 完整快照组装。

use crate::bluetooth::capabilities::BleStatus;
use crate::host::storage::ClipboardRecord;
use crate::runtime::clipboard_source::history_with_device_names;
use crate::runtime::runtime_build_id;
use crate::runtime::sync::{discovered_device_snapshots, DiscoveredDeviceSnapshot};
use crate::runtime::sync_lock::MutexExt;
use crate::runtime::sync_state::SyncState;
use crate::runtime::Runtime;
use crate::service_api::success as service_api_success;
use crate::service_api::Response as ServiceApiResponse;
use crate::services::file_transfer::engine::TransferProgress;
use crate::services::hotspot::HotspotDeviceState;
use crate::services::mirror::session::MiPlayStreamStats;
use crate::services::notify_trans::{ClientStatus, NotificationHistoryItem};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// 强类型蓝牙适配器基础信息。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiBleAdapterInfo {
    pub name: String,
    pub address: String,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
}

/// 强类型 BLE 扫描观测条目。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiBleObservedRow {
    pub device_id: String,
    pub address: String,
}

/// 强类型 Wi-Fi Direct 最近一次加入尝试。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiP2pLastJoin {
    pub ssid: String,
    pub result: &'static str,
    pub elapsed_ms: u64,
    pub error: String,
    pub at_ms: u64,
}

/// 强类型 Wi-Fi Direct 诊断与偏好状态。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiP2pSnapshot {
    pub state: &'static str,
    pub reason: String,
    pub backend: &'static str,
    pub interface: String,
    pub interface_guid: String,
    pub advertised_medium: bool,
    pub preference: &'static str,
    pub wifi_mac: String,
    pub wifi_frequency: u32,
    pub winrt_p2p: bool,
    pub lan_peer: bool,
    pub lan_wifi: bool,
    pub joins: u64,
    pub failures: u64,
    pub last_join: Option<UiP2pLastJoin>,
}

/// 强类型跨端通知历史条目（附带解析后的应用图标路径）。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiNotificationHistoryItem {
    #[serde(flatten)]
    pub item: NotificationHistoryItem,
    pub app_icon_path: Option<String>,
}

/// 强类型远端设备电量和充电状态摘要。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiDeviceProfileSnapshot {
    pub device_id: String,
    pub battery: Option<u8>,
    pub charging_state: Option<u8>,
    pub charging: bool,
    pub update_time: Option<u64>,
}

/// 强类型最近任务应用快照（附带本机图标路径）。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiRecentAppSnapshot {
    pub device_id: String,
    pub package_name: String,
    pub app_name: String,
    pub sub_screen_enabled: bool,
    pub support_out_screen: bool,
    pub app_icon_path: Option<String>,
}

/// 对外 `service.snapshot` 强类型快照。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ServiceApiSnapshot {
    pub running: bool,
    pub cross_device_flow_enabled: bool,
    pub notification_relay_enabled: bool,
    pub mirror_relay_enabled: bool,
    pub listener_running: bool,
    pub transport_ready: bool,
    pub clipboard_monitor_running: bool,
    pub connected_device_count: usize,
    pub protocol: &'static str,
    pub platform: &'static str,
    pub app_version: &'static str,
    pub build_id: &'static str,
    pub ble: BleStatus,
    pub ble_adapter_info: Option<UiBleAdapterInfo>,
    pub ble_observed_devices: usize,
    pub ble_observed: Vec<UiBleObservedRow>,
    pub ble_authenticated_peers: usize,
    pub ble_clipboard_ready: bool,
    pub ble_long_text_refusals: u64,
    pub wlan_clipboard_deliveries: u64,
    pub p2p: UiP2pSnapshot,
    pub service_start_count: u64,
    pub pending_event_count: usize,
    pub logged_in: bool,
    pub state: SyncState,
    pub devices: Vec<DiscoveredDeviceSnapshot>,
    pub last_error: Option<String>,
}

/// 对外 `ui.full_snapshot` 与桌面 GPUI 共用的强类型完整快照。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiFullSnapshot {
    #[serde(flatten)]
    pub service: ServiceApiSnapshot,
    pub local_device_name: String,
    pub local_device_id: String,
    pub history: Vec<ClipboardRecord>,
    pub transfers: Vec<TransferProgress>,
    pub notifications: Vec<UiNotificationHistoryItem>,
    pub notification_relay: Vec<ClientStatus>,
    pub device_profiles: Vec<UiDeviceProfileSnapshot>,
    pub ringfind_active: bool,
    pub ringfind_status_event_id: u64,
    pub ringfind_status_message: Option<String>,
    pub mirror_active: bool,
    pub mirror_device: Option<String>,
    pub mirror_devices: Vec<String>,
    pub mirror_stats: Option<MiPlayStreamStats>,
    pub mirror_device_stats: HashMap<String, MiPlayStreamStats>,
    pub hotspot_devices: Vec<HotspotDeviceState>,
    pub recent_apps: Vec<UiRecentAppSnapshot>,
    pub history_persistence_enabled: bool,
    pub history_ttl_seconds: i64,
    pub spoof_as_pad: bool,
    pub notifications_enabled: bool,
    pub tray_flash_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub mishare_save_dir: String,
    pub autostart_enabled: bool,
    pub account_user_name: String,
}

impl Runtime {
    pub(super) fn notification_history_with_icons(&self) -> Vec<UiNotificationHistoryItem> {
        self.plugin_host
            .notify_trans
            .list_history()
            .into_iter()
            .map(|item| {
                let icon = self.notification_icons.resolve(&item.package_name);
                UiNotificationHistoryItem {
                    item,
                    app_icon_path: icon.map(|path| path.to_string_lossy().into_owned()),
                }
            })
            .collect()
    }

    pub(crate) fn service_api_snapshot_typed(self: &Arc<Self>) -> ServiceApiSnapshot {
        let devices = self.current_visible_discovered_devices();
        let authenticated_routes = self.engine.snapshot().message_center_peers.iter()
            .filter(|entry| entry.medium == interconnect_core::sdk::MediumKind::Wlan)
            .count();
        let state = self.transport.client.lock_or_recover().state();
        let message_center_ready = matches!(state, SyncState::MessageCenterReady { .. });
        // 仅看到 BLE 广播不代表剪贴板就绪；必须已建立经过认证的逻辑路由或 BLE 剪贴板通路。
        let ble_clipboard_ready = self.transport.ble_clipboard_ready.load(Ordering::Acquire);
        let transport_ready =
            message_center_ready || authenticated_routes > 0 || ble_clipboard_ready;
        let listener_running = self.transport.service_running.load(Ordering::Acquire);
        let last_error = self.last_error.lock_or_recover().clone();
        let visible_connected = devices
            .iter()
            .filter(|d| {
                d.connection_state
                    == crate::continuity::discovery::mdns::ConnectionState::Connected
                    && d.sync_capable
            })
            .count();
        let connected_device_count = visible_connected
            .max(authenticated_routes)
            .max(usize::from(message_center_ready))
            .max(usize::from(ble_clipboard_ready));
        let (ble_status, adapter_info) = self.transport.ble_roles.snapshot();
        let admitted_addresses = self.admitted_ble_addresses();
        let ble_observed_devices = admitted_addresses.len();
        let ble_observed = {
            let mut rows: Vec<(String, String)> = admitted_addresses
                .into_iter()
                .map(|(device_id, address)| (device_id.to_ascii_uppercase(), address.to_string()))
                .collect();
            rows.sort();
            rows.into_iter()
                .map(|(device_id, address)| UiBleObservedRow { device_id, address })
                .collect()
        };
        let ble_authenticated_peers = self.authenticated_ble_device_ids().len();
        let ble_adapter_info = adapter_info.as_ref()
            .map(|info| UiBleAdapterInfo {
                name: info.name.clone(),
                address: info.address.map(|address| address.to_string()).unwrap_or_default(),
                powered: info.powered,
                discoverable: info.discoverable,
                pairable: info.pairable,
            });
        let credential = self.current_credential();
        let device_snapshots = discovered_device_snapshots(
            &devices,
            &self.config.data_dir,
            credential.as_ref().map(|token| token.user_id.as_str()),
        );
        let p2p = {
            let status = self.p2p_driver.status();
            let preference = match self.p2p_policy.p2p_preference() {
                crate::continuity::transport::p2p::P2pPreference::Auto => "auto",
                crate::continuity::transport::p2p::P2pPreference::Always => "always",
                crate::continuity::transport::p2p::P2pPreference::Never => "never",
            };
            let wifi = self.p2p_policy.local_wifi_info();
            #[cfg(target_os = "windows")]
            let winrt_p2p = self.p2p_driver.winrt_p2p_available();
            #[cfg(not(target_os = "windows"))]
            let winrt_p2p = false;
            let (joins, failures) = self.p2p_driver.join_stats();
            let last_join = self.p2p_driver.last_join().map(|record| UiP2pLastJoin {
                ssid: record.ssid,
                result: record.result.as_str(),
                elapsed_ms: record.elapsed_ms,
                error: record.error,
                at_ms: record.at_ms,
            });
            UiP2pSnapshot {
                state: status.state_str(),
                reason: status.reason().to_owned(),
                backend: status.backend().map(|backend| backend.as_str()).unwrap_or(""),
                interface: status.interface().to_owned(),
                interface_guid: status.interface_guid().to_owned(),
                advertised_medium: self.p2p_policy.p2p_advertise_medium(),
                preference,
                wifi_mac: wifi.mac_addr,
                wifi_frequency: wifi.frequency_mhz,
                winrt_p2p,
                lan_peer: self.p2p_policy.lan_peer_visible(),
                lan_wifi: wifi.state == interconnect_core::driver_api::wifi_p2p::WifiConnectionState::Connected,
                joins,
                failures,
                last_join,
            }
        };
        ServiceApiSnapshot {
            running: self.transport.service_requested.load(Ordering::Acquire),
            cross_device_flow_enabled: self.cross_device_flow_enabled(),
            notification_relay_enabled: self.notification_relay_enabled(),
            mirror_relay_enabled: self.mirror_relay_enabled(),
            listener_running,
            transport_ready,
            clipboard_monitor_running: self
                .clipboard
                .clipboard_monitor_running
                .load(Ordering::Acquire),
            connected_device_count,
            protocol: "xiaomi_lyra",
            platform: std::env::consts::OS,
            app_version: env!("CARGO_PKG_VERSION"),
            build_id: runtime_build_id(),
            ble: ble_status,
            ble_adapter_info,
            ble_observed_devices,
            ble_observed,
            ble_authenticated_peers,
            ble_clipboard_ready,
            ble_long_text_refusals: self
                .transport
                .ble_long_text_refusals
                .load(Ordering::Acquire),
            wlan_clipboard_deliveries: self.service_bus.wlan_count.load(std::sync::atomic::Ordering::Relaxed),
            p2p,
            service_start_count: self.transport.service_start_count.load(Ordering::Acquire),
            pending_event_count: self.history.pending_events.lock_or_recover().len(),
            logged_in: self.is_logged_in() == 1,
            state,
            devices: device_snapshots,
            last_error,
        }
    }

    pub(crate) fn service_api_snapshot(self: &Arc<Self>) -> serde_json::Value {
        serde_json::to_value(self.service_api_snapshot_typed()).unwrap_or(serde_json::Value::Null)
    }

    /// 组装桌面 GPUI 与 `ui.full_snapshot` 接口共用的完整强类型快照。
    pub(crate) fn ui_full_snapshot_typed(self: &Arc<Self>) -> UiFullSnapshot {
        let service = self.service_api_snapshot_typed();
        let history = history_with_device_names(self).unwrap_or_default();
        let transfers = self.file_transfer.list_transfers();
        let notifications = self.notification_history_with_icons();
        let device_profiles = self
            .plugin_host
            .deviceprofile
            .remote_devices()
            .into_iter()
            .map(|info| UiDeviceProfileSnapshot {
                charging: info.is_charging(),
                device_id: info.dev_id,
                battery: info.battery,
                charging_state: info.charging_state,
                update_time: info.update_time,
            })
            .collect();
        let account_user_name = self
            .account
            .credential
            .lock_or_recover()
            .as_ref()
            .and_then(|token| token.user_name.clone())
            .unwrap_or_else(|| "未登录".to_string());
        let ringfind = self.plugin_host.ringfind.impl_handle();
        let peer_status = ringfind.latest_peer_status();
        let ringfind_status_event_id = peer_status.map_or(0, |(sequence, _)| sequence);
        let ringfind_status_message = peer_status
            .and_then(|(_, status)| {
                crate::services::ringfind::packet::ring_state::user_message(status)
            })
            .map(str::to_owned);
        // 投屏生命周期严格取决于投屏子窗口是否打开。
        let mut active_mirror_devices =
            crate::services::mirror::wgpu_window::active_mirror_window_ips();
        if !active_mirror_devices.is_empty() {
            for sess in self.plugin_host.mirror_cast.sessions_snapshot() {
                let ip_matches = sess.peer_ip.as_deref().is_some_and(|ip| {
                    active_mirror_devices
                        .iter()
                        .any(|w_ip| w_ip.eq_ignore_ascii_case(ip))
                });
                if ip_matches
                    && !active_mirror_devices
                        .iter()
                        .any(|id| id.eq_ignore_ascii_case(&sess.peer_id))
                {
                    active_mirror_devices.push(sess.peer_id.clone());
                }
            }
        }
        let mirror_stats = self.plugin_host.cast.miplay_sink().map(|s| s.stats());
        let mirror_device_stats = self
            .plugin_host
            .cast
            .miplay_sink()
            .map(|s| s.all_stats())
            .unwrap_or_default();
        let recent_apps = self
            .plugin_host
            .mirror_cast
            .all_recent_apps()
            .into_iter()
            .map(|(peer_id, app)| {
                let icon = self.notification_icons.resolve(&app.package_name);
                UiRecentAppSnapshot {
                    device_id: peer_id,
                    package_name: app.package_name,
                    app_name: app.app_name,
                    sub_screen_enabled: app.sub_screen_enabled,
                    support_out_screen: app.support_out_screen,
                    app_icon_path: icon.map(|p| p.to_string_lossy().into_owned()),
                }
            })
            .collect();

        UiFullSnapshot {
            service,
            local_device_name: self.device_name(),
            local_device_id: self.config.device_id.clone(),
            history,
            transfers,
            notifications,
            notification_relay: self.plugin_host.notify_trans.client_statuses(),
            device_profiles,
            ringfind_active: ringfind.is_ringing(),
            ringfind_status_event_id,
            ringfind_status_message,
            mirror_active: !active_mirror_devices.is_empty(),
            mirror_device: active_mirror_devices.first().cloned(),
            mirror_devices: active_mirror_devices,
            mirror_stats,
            mirror_device_stats,
            hotspot_devices: self.plugin_host.hotspot.all_device_states(),
            recent_apps,
            history_persistence_enabled: self.history_persistence_enabled(),
            history_ttl_seconds: self.history.history_ttl_seconds.load(Ordering::Acquire),
            spoof_as_pad: self.spoof_as_pad(),
            notifications_enabled: self.notifications_enabled(),
            tray_flash_enabled: self.tray_flash_enabled.load(Ordering::Acquire),
            clipboard_sync_enabled: self.clipboard_sync_enabled(),
            mishare_save_dir: self
                .mishare_save_dir()
                .unwrap_or_else(|| self.file_transfer.download_dir().to_string_lossy().into_owned()),
            autostart_enabled: crate::host::autostart::is_enabled().unwrap_or(false),
            account_user_name,
        }
    }

    pub(super) fn handle_ui_full_snapshot(self: &Arc<Self>) -> ServiceApiResponse {
        service_api_success(
            serde_json::to_value(self.ui_full_snapshot_typed()).unwrap_or(serde_json::Value::Null),
        )
    }
}
