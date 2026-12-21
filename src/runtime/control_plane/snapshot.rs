//! 运行时状态快照与 UI 完整快照组装。

use crate::runtime::clipboard_source::history_with_device_names;
use crate::runtime::runtime_build_id;
use crate::runtime::sync::discovered_device_values;
use crate::runtime::sync_lock::MutexExt;
use crate::runtime::Runtime;
use crate::service_api::success as service_api_success;
use crate::service_api::Response as ServiceApiResponse;
use std::sync::atomic::Ordering;
use std::sync::Arc;

impl Runtime {
    pub(super) fn notification_history_with_icons(&self) -> Vec<serde_json::Value> {
        self.plugin_host
            .notify_trans
            .list_history()
            .into_iter()
            .map(|item| {
                let icon = self.notification_icons.resolve(&item.package_name);
                let mut value = serde_json::json!(item);
                value["app_icon_path"] =
                    serde_json::json!(icon.map(|path| path.to_string_lossy().into_owned()));
                value
            })
            .collect()
    }

    pub(crate) fn service_api_snapshot(self: &Arc<Self>) -> serde_json::Value {
        let devices = self.current_visible_discovered_devices();
        let authenticated_routes = self
            .transport
            .connected_xiaomi_devices
            .lock_or_recover()
            .len();
        let state = self.transport.client.lock_or_recover().state();
        let message_center_ready = matches!(
            state,
            crate::runtime::sync_state::SyncState::MessageCenterReady { .. }
        );
        // BLE advertisements only prove proximity. A Xiaomi device is connected
        // for clipboard purposes once an authenticated logical route exists;
        // counting advertisements here made the UI claim sync was ready while
        // phone-to-PC events could not arrive.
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
        let ble_status = self.transport.ble_status.lock_or_recover().clone();
        let ble_observed_devices = self.transport.ble_device_addresses.lock_or_recover().len();
        let ble_observed: Vec<serde_json::Value> = {
            let map = self.transport.ble_device_addresses.lock_or_recover();
            let mut rows: Vec<(String, String)> = map
                .iter()
                .map(|(device_id, address)| (device_id.to_ascii_uppercase(), address.to_string()))
                .collect();
            rows.sort();
            rows.into_iter()
                .map(|(device_id, address)| {
                    serde_json::json!({ "device_id": device_id, "address": address })
                })
                .collect()
        };
        let ble_authenticated_peers = self
            .transport
            .ble_authenticated_devices
            .lock_or_recover()
            .len();
        let ble_adapter_info = self
            .transport
            .ble_adapter_info
            .lock_or_recover()
            .as_ref()
            .map(|info| {
                serde_json::json!({
                    "name": info.name,
                    "address": info.address.to_string(),
                    "powered": info.powered,
                    "discoverable": info.discoverable,
                    "pairable": info.pairable,
                })
            });
        let device_values = discovered_device_values(&devices);
        let p2p = {
            let status = crate::platform::wifi_p2p::p2p_status();
            let preference = match crate::platform::wifi_p2p::p2p_preference() {
                crate::platform::wifi_p2p::P2pPreference::Auto => "auto",
                crate::platform::wifi_p2p::P2pPreference::Always => "always",
                crate::platform::wifi_p2p::P2pPreference::Never => "never",
            };
            let (wifi_mac, wifi_frequency) = crate::platform::wifi_p2p::local_wifi_mac_and_freq();
            let (joins, failures) = crate::platform::wifi_p2p::join_stats();
            let last_join = crate::platform::wifi_p2p::last_join().map(|record| {
                serde_json::json!({
                    "ssid": record.ssid,
                    "result": record.result.as_str(),
                    "elapsed_ms": record.elapsed_ms,
                    "error": record.error,
                    "at_ms": record.at_ms,
                })
            });
            serde_json::json!({
                "state": status.state_str(),
                "reason": status.reason(),
                "backend": status.backend().map(|backend| backend.as_str()).unwrap_or(""),
                "interface": status.interface(),
                "interface_guid": status.interface_guid(),
                "advertised_medium": crate::platform::wifi_p2p::p2p_advertise_medium(),
                "preference": preference,
                "wifi_mac": wifi_mac,
                "wifi_frequency": wifi_frequency,
                "winrt_p2p": crate::platform::wifi_p2p::winrt_p2p_available(),
                "lan_peer": crate::platform::wifi_p2p::lan_peer_visible(),
                "lan_wifi": crate::platform::wifi_p2p::lan_wifi_connected(),
                "joins": joins,
                "failures": failures,
                "last_join": last_join,
            })
        };
        serde_json::json!({
            "running": self.transport.service_requested.load(Ordering::Acquire),
            "cross_device_flow_enabled": self.cross_device_flow_enabled(),
            "notification_relay_enabled": self.notification_relay_enabled(),
            "mirror_relay_enabled": self.mirror_relay_enabled(),
            "listener_running": listener_running,
            "transport_ready": transport_ready,
            "clipboard_monitor_running": self.clipboard.clipboard_monitor_running.load(Ordering::Acquire),
            "connected_device_count": connected_device_count,
            "protocol": "xiaomi_lyra",
            "platform": std::env::consts::OS,
            "app_version": env!("CARGO_PKG_VERSION"),
            "build_id": runtime_build_id(),
            "ble": ble_status,
            "ble_adapter_info": ble_adapter_info,
            "ble_observed_devices": ble_observed_devices,
            "ble_observed": ble_observed,
            "ble_authenticated_peers": ble_authenticated_peers,
            "ble_clipboard_ready": ble_clipboard_ready,
            "ble_long_text_refusals": self
                .transport
                .ble_long_text_refusals
                .load(Ordering::Acquire),
            "wlan_clipboard_deliveries": crate::runtime::sync::wlan_clipboard_delivery_count(),
            "p2p": p2p,
            "service_start_count": self.transport.service_start_count.load(Ordering::Acquire),
            "pending_event_count": self.history.pending_events.lock_or_recover().len(),
            "logged_in": self.is_logged_in() == 1,
            "state": state,
            "devices": device_values,
            "last_error": last_error,
        })
    }

    pub(super) fn handle_ui_full_snapshot(self: &Arc<Self>) -> ServiceApiResponse {
        let mut snap = self.service_api_snapshot();
        let history = history_with_device_names(self).unwrap_or_default();
        let transfers = self.file_transfer.list_transfers();
        let notifications = self.notification_history_with_icons();
        let profiles: Vec<serde_json::Value> = self
            .plugin_host
            .deviceprofile
            .remote_devices()
            .into_iter()
            .map(|info| {
                serde_json::json!({
                    "device_id": info.dev_id,
                    "battery": info.battery,
                    "charging_state": info.charging_state,
                    "charging": info.is_charging(),
                    "update_time": info.update_time,
                })
            })
            .collect();
        let user_name = self
            .account
            .credential
            .lock_or_recover()
            .as_ref()
            .and_then(|token| token.user_name.clone())
            .unwrap_or_else(|| "未登录".to_string());
        let ringfind = self.plugin_host.ringfind.impl_handle();
        let peer_status = ringfind.latest_peer_status();
        let ringfind_status_event_id = peer_status.map_or(0, |(sequence, _)| sequence);
        let ringfind_status_message = peer_status.and_then(|(_, status)| {
            crate::services::ringfind::packet::ring_state::user_message(status)
        });
        if let Some(obj) = snap.as_object_mut() {
            obj.insert(
                "local_device_name".to_string(),
                serde_json::json!(self.device_name()),
            );
            obj.insert(
                "local_device_id".to_string(),
                serde_json::json!(self.config.device_id),
            );
            obj.insert("history".to_string(), serde_json::json!(history));
            obj.insert("transfers".to_string(), serde_json::json!(transfers));
            obj.insert("notifications".to_string(), serde_json::json!(notifications));
            obj.insert(
                "notification_relay".to_string(),
                serde_json::json!(self.plugin_host.notify_trans.client_statuses()),
            );
            obj.insert("device_profiles".to_string(), serde_json::json!(profiles));
            obj.insert(
                "ringfind_active".to_string(),
                serde_json::json!(ringfind.is_ringing()),
            );
            obj.insert(
                "ringfind_status_event_id".to_string(),
                serde_json::json!(ringfind_status_event_id),
            );
            obj.insert(
                "ringfind_status_message".to_string(),
                serde_json::json!(ringfind_status_message),
            );
            // 投屏生命周期严格取决于投屏子窗口是否打开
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
            let device_stream_stats = self
                .plugin_host
                .cast
                .miplay_sink()
                .map(|s| s.all_stats())
                .unwrap_or_default();
            obj.insert(
                "mirror_active".to_string(),
                serde_json::json!(!active_mirror_devices.is_empty()),
            );
            obj.insert(
                "mirror_device".to_string(),
                serde_json::json!(active_mirror_devices.first().cloned()),
            );
            obj.insert(
                "mirror_devices".to_string(),
                serde_json::json!(active_mirror_devices),
            );
            obj.insert(
                "mirror_stats".to_string(),
                serde_json::json!(self.plugin_host.cast.miplay_sink().map(|s| s.stats())),
            );
            obj.insert(
                "mirror_device_stats".to_string(),
                serde_json::json!(device_stream_stats),
            );
            obj.insert(
                "hotspot_devices".to_string(),
                serde_json::json!(self.plugin_host.hotspot.all_device_states()),
            );
            let recent_apps: Vec<serde_json::Value> = self
                .plugin_host
                .mirror_cast
                .all_recent_apps()
                .into_iter()
                .map(|(peer_id, app)| {
                    let icon = self.notification_icons.resolve(&app.package_name);
                    serde_json::json!({
                        "device_id": peer_id,
                        "package_name": app.package_name,
                        "app_name": app.app_name,
                        "sub_screen_enabled": app.sub_screen_enabled,
                        "support_out_screen": app.support_out_screen,
                        "app_icon_path": icon.map(|p| p.to_string_lossy().into_owned()),
                    })
                })
                .collect();
            obj.insert("recent_apps".to_string(), serde_json::json!(recent_apps));
            obj.insert(
                "history_persistence_enabled".to_string(),
                serde_json::json!(self.history_persistence_enabled()),
            );
            obj.insert(
                "history_ttl_seconds".to_string(),
                serde_json::json!(self.history.history_ttl_seconds.load(Ordering::Acquire)),
            );
            obj.insert(
                "spoof_as_pad".to_string(),
                serde_json::json!(self.spoof_as_pad()),
            );
            obj.insert(
                "notifications_enabled".to_string(),
                serde_json::json!(self.notifications_enabled()),
            );
            obj.insert(
                "tray_flash_enabled".to_string(),
                serde_json::json!(self.tray_flash_enabled.load(Ordering::Acquire)),
            );
            obj.insert("account_user_name".to_string(), serde_json::json!(user_name));
        }
        service_api_success(snap)
    }
}
