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
use interconnect_core::driver_api::wifi_p2p::WifiP2pDriver;
use interconnect_core::sdk::host_adapter::HostAdapter;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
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
    pub vendor: &'static str,
    pub bus_type: &'static str,
    pub driver_version: String,
    pub sta_go_state: &'static str,
    pub sta_gc_state: &'static str,
    pub same_channel_state: &'static str,
    pub multi_channel_state: &'static str,
    pub active_path: &'static str,
    pub wifi_direct_mode: crate::host::device_profile::WifiDirectMode,
    pub protection_healthy: bool,
    pub primary_interruptions: u64,
    pub scan_suppressed: bool,
    pub self_test: crate::host::device_profile::WifiSelfTestReport,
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
    pub from_cloud: bool,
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
    /// v1 兼容字段，表示应用已请求运行服务。
    pub running: bool,
    pub service_requested: bool,
    pub service_running: bool,
    pub engine_state: &'static str,
    pub wlan_listener_error: Option<String>,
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
    pub firewall: crate::platform::firewall::FirewallProfileSnapshot,
    pub service_start_count: u64,
    pub pending_event_count: usize,
    pub logged_in: bool,
    pub state: SyncState,
    pub devices: Vec<DiscoveredDeviceSnapshot>,
    pub last_error: Option<String>,
}

/// 对外 `ui.full_snapshot` 的 v1 兼容模型，包含额外的诊断数据。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiFullSnapshot {
    #[serde(flatten)]
    pub service: ServiceApiSnapshot,
    pub local_device_name: String,
    pub local_device_id: String,
    pub history: Vec<ClipboardRecord>,
    pub clipboard_apply_outcomes: Vec<crate::runtime::clipboard_store::ClipboardApplyOutcome>,
    pub clipboard_publications: Vec<crate::runtime::clipboard_publication::ClipboardPublicationSnapshot>,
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
    pub mirror_operation_states: HashMap<String, crate::services::mirror::session::CastSessionState>,
    pub mirror_stats: Option<MiPlayStreamStats>,
    pub mirror_device_stats: HashMap<String, MiPlayStreamStats>,
    pub hotspot_devices: Vec<HotspotDeviceState>,
    pub recent_apps: Vec<UiRecentAppSnapshot>,
    pub history_persistence_enabled: bool,
    pub history_ttl_seconds: i64,
    pub spoof_as_pad: bool,
    pub device_profile: crate::host::device_profile::DeviceProfileState,
    pub notifications_enabled: bool,
    pub tray_flash_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub mishare_save_dir: String,
    pub autostart_enabled: bool,
    pub account_user_name: String,
}

impl Runtime {
    pub(super) fn notification_history_with_icons(&self) -> Vec<UiNotificationHistoryItem> {
        self.notification_page(0, usize::MAX)
    }

    pub(crate) fn notification_page(&self, offset: usize, limit: usize) -> Vec<UiNotificationHistoryItem> {
        self.notification_icons_for(self.plugin_host.notify_trans.history_page(offset, limit))
    }

    pub(crate) fn notification_icons_for(&self, items: Vec<NotificationHistoryItem>) -> Vec<UiNotificationHistoryItem> {
        items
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
        use interconnect_core::sdk::{EngineState, MediumKind};
        let sdk = self.engine.snapshot();
        let service_requested = self.transport.service_requested.load(Ordering::Acquire);
        let service_running = sdk.state == EngineState::Running && self.service_bus.active_events().is_some();
        let listener_running = service_running && sdk.wlan_endpoint.is_some();
        let engine_state = match sdk.state {
            EngineState::Created => "created", EngineState::Starting => "starting", EngineState::Running => "running",
            EngineState::Stopping => "stopping", EngineState::Stopped => "stopped",
        };
        let ble_clipboard_ready = service_running && self.cross_device_flow_enabled() && self.clipboard_sync_enabled()
            && (sdk.message_center_peers.iter().any(|entry| entry.medium == MediumKind::Ble)
                || !self.transport.ble_clipboard_peers.lock_or_recover().is_empty());
        let transport_ready = service_running && (!sdk.message_center_peers.is_empty() || ble_clipboard_ready);
        let mut state = self.transport.client.state();
        if !sdk.message_center_peers.is_empty() && service_running {
            let peers: HashSet<_> = sdk.message_center_peers.iter().map(|entry| entry.peer.short_id).collect();
            state = SyncState::MessageCenterReady { trusted_devices: peers.len() };
        } else if matches!(state, SyncState::MessageCenterReady { .. }) {
            state = SyncState::AwaitingTrustedIdentity {
                observed_devices: sdk.peers.len(), account_ready: self.current_credential().is_some(),
                identity_enrolled: sdk.local_identity_ready, reason: String::new(),
            };
        }
        let last_error = crate::host::lock_policy::reset_cache(&self.last_error, "运行时诊断").clone();
        let connected_device_count = if service_running {
            let aliases = self.transport.sdk_peer_aliases.lock_or_recover();
            let mut ids: HashSet<_> = sdk.message_center_peers.iter().map(|entry| entry.peer.short_id.to_string()).collect();
            ids.extend(devices.iter().filter(|device| {
                device.connection_state == crate::continuity::discovery::mdns::ConnectionState::Connected && device.sync_capable
            }).map(|device| {
                let short_id = device.device_id.to_ascii_uppercase();
                aliases.get(&short_id).map_or(short_id, ToString::to_string)
            }));
            ids.len()
        } else { 0 };
        let (ble_status, adapter_info) = self.transport.ble_roles.snapshot();
        let admitted_endpoints = self.admitted_ble_endpoints();
        let ble_observed_devices = admitted_endpoints.len();
        let ble_observed = {
            let mut rows: Vec<(String, String)> = admitted_endpoints
                .into_iter()
                .map(|(device_id, endpoint)| (device_id.to_ascii_uppercase(), endpoint.to_string()))
                .collect();
            rows.sort();
            rows.into_iter()
                .map(|(device_id, address)| UiBleObservedRow { device_id, address })
                .collect()
        };
        let ble_authenticated_peers = if service_running { self.authenticated_ble_device_ids().len() } else { 0 };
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
            &self.identity_data_dir(),
            credential.as_ref().map(|token| token.user_id.as_str()),
            &self.device_images,
        );
        let local_interfaces = self.sdk_host.local_interfaces();
        let has_active_lan_wlan_peer = sdk.message_center_peers.iter().any(|entry| {
            entry.medium == MediumKind::Wlan
                && entry.peer.endpoint.is_some_and(|ep| {
                    interconnect_core::sdk::protocol::p2p::endpoint_on_local_lan(
                        ep,
                        &local_interfaces,
                    )
                })
        });
        if has_active_lan_wlan_peer {
            self.p2p_policy.note_lan_peer_visible();
        }
        let p2p = {
            let status = self.p2p_driver.status();
            let preference = match self.p2p_policy.p2p_preference() {
                interconnect_core::sdk::P2pPreference::Auto => "auto",
                interconnect_core::sdk::P2pPreference::Always => "always",
                interconnect_core::sdk::P2pPreference::Never => "never",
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
            let caps = self.p2p_policy.effective_concurrency_capabilities();
            let primary_interruptions = self.p2p_policy.primary_interruption_count();
            let active_path = {
                use crate::host::device_profile::ActiveDiagnosticPath;
                use interconnect_core::driver_api::wifi_p2p::P2pAction;

                match self.p2p_policy.active_p2p_action() {
                    Some(P2pAction::HostAutonomousGo) => ActiveDiagnosticPath::StaGo.as_str(),
                    Some(P2pAction::JoinConcurrentGc) => ActiveDiagnosticPath::StaGc.as_str(),
                    Some(P2pAction::JoinLegacySwitchSta) => {
                        ActiveDiagnosticPath::LegacySwitch.as_str()
                    }
                    None if self.p2p_policy.has_active_p2p_association() => {
                        ActiveDiagnosticPath::WifiP2p.as_str()
                    }
                    None if has_active_lan_wlan_peer => ActiveDiagnosticPath::Lan.as_str(),
                    None if ble_authenticated_peers > 0 => ActiveDiagnosticPath::Ble.as_str(),
                    None => ActiveDiagnosticPath::Idle.as_str(),
                }
            };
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
                lan_peer: self.p2p_policy.lan_peer_visible() || has_active_lan_wlan_peer,
                lan_wifi: wifi.state == interconnect_core::driver_api::wifi_p2p::WifiConnectionState::Connected,
                joins,
                failures,
                last_join,
                vendor: caps.vendor.display_name(),
                bus_type: caps.bus_type.display_name(),
                driver_version: caps.driver_version.unwrap_or_default(),
                sta_go_state: caps.sta_go.as_str(),
                sta_gc_state: caps.sta_gc.as_str(),
                same_channel_state: caps.same_channel.as_str(),
                multi_channel_state: caps.multi_channel.as_str(),
                active_path,
                wifi_direct_mode: self.wifi_direct_mode(),
                protection_healthy: primary_interruptions == 0,
                primary_interruptions,
                scan_suppressed: self.p2p_driver.is_background_scan_suppressed(),
                self_test: self.wifi_self_test_report(),
            }
        };
        let firewall = crate::platform::firewall::inspect_current_exe_firewall();
        ServiceApiSnapshot {
            running: service_requested,
            service_requested,
            service_running,
            engine_state,
            wlan_listener_error: sdk.wlan_listener_error,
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
            firewall,
            service_start_count: self.transport.service_start_count.load(Ordering::Acquire),
            pending_event_count: self.history.event_count(),
            logged_in: self.is_logged_in() == 1,
            state,
            devices: device_snapshots,
            last_error,
        }
    }

    pub(crate) fn service_api_snapshot(self: &Arc<Self>) -> serde_json::Value {
        serde_json::to_value(self.service_api_snapshot_typed()).unwrap_or(serde_json::Value::Null)
    }

    pub(crate) fn history_persistence_enabled(&self) -> bool {
        self.history.history_persistence_enabled()
    }

    /// 组装 v1 兼容快照。应用订阅只读取所属业务的数据。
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
                from_cloud: info.from_cloud,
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
        let status_event = ringfind.latest_status_event();
        let ringfind_status_event_id = status_event.as_ref().map_or(0, |(sequence, _)| *sequence);
        let ringfind_status_message = status_event.map(|(_, message)| message);
        let (active_mirror_devices, mirror_stats, mirror_device_stats, recent_apps) = self.mirror_details();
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
            notifications_enabled: self.notifications_enabled(),
            tray_flash_enabled: self.tray_flash_enabled(),
            clipboard_sync_enabled: self.clipboard_sync_enabled(),
            mishare_save_dir: self
                .mishare_save_dir()
                .unwrap_or_else(|| self.file_transfer.download_dir().to_string_lossy().into_owned()),
            autostart_enabled: crate::host::autostart::is_enabled().unwrap_or(false),
            account_user_name,
        }
    }

    pub(crate) fn mirror_details(&self) -> (
        Vec<String>, Option<MiPlayStreamStats>, HashMap<String, MiPlayStreamStats>, Vec<UiRecentAppSnapshot>,
    ) {
        // 窗口列表描述实际渲染窗口，业务操作状态另从会话协调器读取。
        let mut active_mirror_devices = self.plugin_host.cast.miplay_sink()
            .map(|sink| sink.active_window_ips())
            .unwrap_or_default();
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

        (active_mirror_devices, mirror_stats, mirror_device_stats, recent_apps)
    }

    pub(super) fn handle_ui_full_snapshot(self: &Arc<Self>) -> ServiceApiResponse {
        service_api_success(
            serde_json::to_value(self.ui_full_snapshot_typed()).unwrap_or(serde_json::Value::Null),
        )
    }
}
