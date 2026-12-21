use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use serde_json::Value;

use gpui::SharedString;

use crate::gpui_app::assets::resolve_file_name_icon;
use crate::host::storage::ClipboardRecord;
use crate::runtime::control_plane::snapshot::{
    ServiceApiSnapshot, UiNotificationHistoryItem, UiP2pLastJoin, UiP2pSnapshot,
    UiRecentAppSnapshot,
};
use crate::runtime::sync::DiscoveredDeviceSnapshot;
use crate::services::file_transfer::engine::TransferProgress;
use crate::services::hotspot::{HotspotDeviceState, HotspotPhase};

/// 统一的字节大小可读格式化函数（B / KB / MB / GB）。
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

mod device;
pub use device::*;
mod clipboard;
pub use clipboard::*;
mod transfer;
pub use transfer::*;
mod notification;
pub use notification::*;
mod diagnostics;
pub use diagnostics::*;
mod interconnect;
pub use interconnect::*;
mod snapshot;
pub use snapshot::*;

#[cfg(test)]
mod mishare_transfer_tests {
    use super::MiShareTransferView;

    #[test]
    fn transfer_model_does_not_guess_local_path_from_file_name() {
        let view = MiShareTransferView::from_json(&serde_json::json!({
            "transfer_id": "fixture-transfer",
            "file_name": "fixture.mp4",
            "is_complete": true,
        }));
        assert!(view.file_path.is_none());
    }

    #[test]
    fn parses_speed_and_progress() {
        let view = MiShareTransferView::from_json(&serde_json::json!({
            "transfer_id": "inbound-test",
            "file_name": "movie.mp4",
            "total_bytes": 4_000_000u64,
            "transferred_bytes": 1_000_000u64,
            "is_complete": false,
            "failed": false,
            "start_time_ms": 0,
            "speed_bps": 1_048_576,
        }));
        assert_eq!(view.pct(), 25);
        assert_eq!(view.speed_bps, 1_048_576);
        assert_eq!(
            MiShareTransferView::format_speed(view.speed_bps),
            "1.0 MB/s"
        );
        assert_eq!(MiShareTransferView::format_speed(0), "");
    }

    #[test]
    fn completed_transfer_has_no_speed_label() {
        let view = MiShareTransferView::from_json(&serde_json::json!({
            "transfer_id": "inbound-test",
            "file_name": "movie.mp4",
            "total_bytes": 4_000_000u64,
            "transferred_bytes": 4_000_000u64,
            "is_complete": true,
            "failed": false,
            "start_time_ms": 0,
        }));
        assert_eq!(view.pct(), 100);
        assert_eq!(view.speed_bps, 0);
        assert_eq!(MiShareTransferView::format_speed(view.speed_bps), "");
    }
}

#[cfg(test)]
mod ble_view_tests {
    use super::BleView;
    use serde_json::json;

    #[test]
    fn parses_running_snapshot_with_adapter_info() {
        let snapshot = json!({
            "ble": {
                "state": "running",
                "capabilities": {
                    "observe": true, "connect": true, "serve": true,
                    "advertise_manufacturer": true, "advertise_connectable": false,
                    "extended_advertising": true, "mtu_hint": 247
                }
            },
            "ble_adapter_info": {
                "name": "蓝牙", "address": "AA:BB:CC:DD:EE:FF",
                "powered": true, "discoverable": false, "pairable": false
            },
            "ble_observed_devices": 3,
            "ble_authenticated_peers": 1,
            "ble_clipboard_ready": true,
            "ble_observed": [
                { "device_id": "A1B2C3D4", "address": "AA:BB:CC:DD:EE:FF" }
            ]
        });
        let view = BleView::from_snapshot(&snapshot);
        assert_eq!(view.state, "running");
        assert_eq!(view.state_label(), "运行中");
        assert_eq!(view.adapter.as_deref(), Some("蓝牙"));
        assert_eq!(view.adapter_address, "AA:BB:CC:DD:EE:FF");
        assert_eq!(view.radio_on, Some(true));
        assert!(view.observe && view.serve && view.extended_advertising);
        assert!(!view.advertise_connectable);
        assert_eq!(view.mtu_hint, Some(247));
        assert_eq!(view.observed_devices, 3);
        assert_eq!(view.authenticated_peers, 1);
        assert!(view.clipboard_ready);
        assert_eq!(view.observed.len(), 1);
        assert_eq!(view.observed[0].device_id, "A1B2C3D4");
        assert_eq!(view.observed[0].address, "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn parses_unsupported_snapshot_reason() {
        let snapshot = json!({
            "ble": { "state": "unsupported", "reason": "蓝牙无线电已关闭" }
        });
        let view = BleView::from_snapshot(&snapshot);
        assert_eq!(view.state_label(), "平台/硬件不支持");
        assert_eq!(view.reason, "蓝牙无线电已关闭");
        assert!(view.adapter.is_none());
        assert_eq!(view.adapter_address, "");
        assert_eq!(view.radio_on, None);
    }

    #[test]
    fn missing_snapshot_fields_default_cleanly() {
        let view = BleView::from_snapshot(&json!({}));
        assert_eq!(view.state, "unknown");
        assert_eq!(view.state_label(), "unknown");
        assert_eq!(view.observed_devices, 0);
        assert!(!view.clipboard_ready);
    }
}

#[cfg(test)]
mod p2p_view_tests {
    use super::P2pView;
    use serde_json::json;

    #[test]
    fn missing_section_is_unknown_not_unsupported() {
        let view = P2pView::from_snapshot(&json!({}));
        assert_eq!(view.state, "unknown");
        assert_eq!(view.state_label(), "未探测");
        assert!(!view.is_ready());
        assert_eq!(view.last_join, None);
        assert_eq!(view.last_join_label(), "未发生");
        assert!(view.diagnostic_line().contains("p2p.state=unknown"));
    }

    #[test]
    fn unsupported_snapshot_shows_reason() {
        let view = P2pView::from_snapshot(&json!({
            "p2p": {
                "state": "unsupported",
                "reason": "未找到无线网卡（或 WLAN 服务未运行）",
                "preference": "auto",
                "advertised_medium": false
            }
        }));
        assert_eq!(view.state_label(), "平台/硬件不支持");
        assert_eq!(view.reason, "未找到无线网卡（或 WLAN 服务未运行）");
        let line = view.diagnostic_line();
        assert!(
            line.contains("p2p.reason=\"未找到无线网卡（或 WLAN 服务未运行）\""),
            "{line}"
        );
        assert_eq!(view.advertised_medium_label(), "否（平台不支持）");
        assert_eq!(view.backend_label(), "—");
    }

    #[test]
    fn ready_without_join_records() {
        let view = P2pView::from_snapshot(&json!({
            "p2p": {
                "state": "ready",
                "backend": "wlanapi",
                "interface": "WLAN",
                "advertised_medium": true,
                "preference": "auto",
                "wifi_mac": "AA:BB:CC:DD:EE:FF",
                "wifi_frequency": 5745,
                "joins": 0,
                "failures": 0,
                "last_join": null
            }
        }));
        assert!(view.is_ready());
        assert_eq!(view.backend_label(), "wlanapi (Windows)");
        assert_eq!(view.channel_label(), "5 GHz · 149 · 5745 MHz");
        assert_eq!(view.preference_label(), "自动（同网不升级）");
        assert_eq!(view.advertised_medium_label(), "是");
        assert_eq!(view.join_stats_label(), "尝试 0 / 失败 0");
    }

    #[test]
    fn failed_join_is_summarised_with_reason() {
        let view = P2pView::from_snapshot(&json!({
            "p2p": {
                "state": "ready",
                "backend": "wlanapi",
                "advertised_medium": true,
                "preference": "always",
                "wifi_frequency": 2437,
                "joins": 3,
                "failures": 1,
                "last_join": {
                    "ssid": "DIRECT-ab-AndroidShare_1234",
                    "result": "auth_failed",
                    "elapsed_ms": 5900,
                    "error": "WlanConnect code 5",
                    "at_ms": 1762400000000u64
                }
            }
        }));
        assert_eq!(
            view.last_join_label(),
            "DIRECT-ab-AndroidShare_… · 失败（密钥错误）· 5.9 s"
        );
        assert_eq!(view.join_stats_label(), "尝试 3 / 失败 1");
        assert_eq!(view.channel_label(), "2.4 GHz · 6 · 2437 MHz");
        let line = view.diagnostic_line();
        assert!(line.contains("p2p.last_join=auth_failed/5900ms"), "{line}");
        assert!(line.contains("p2p.error=\"WlanConnect code 5\""), "{line}");
    }
}

#[cfg(test)]
mod connection_tests;

#[cfg(test)]
mod device_capability_tests {
    use super::SyncDeviceView;

    fn device(capabilities: serde_json::Value) -> SyncDeviceView {
        SyncDeviceView::from_json(&serde_json::json!({
            "device_id": "A1B2C3D4",
            "device_name": "Xiaomi 15S Pro",
            "connection_state": "connected",
            "capabilities": capabilities,
        }))
    }

    #[test]
    fn capabilities_render_in_fixed_order() {
        // 手机上报顺序因机型而异，界面必须固定为白名单顺序。
        let view = device(serde_json::json!([
            "响铃查找",
            "跨端剪贴板",
            "通知流转",
            "小米互传"
        ]));
        assert_eq!(
            view.effective_capabilities(),
            vec!["跨端剪贴板", "小米互传", "通知流转", "响铃查找"]
        );
    }

    #[test]
    fn unknown_and_duplicate_capabilities_are_dropped() {
        let view = device(serde_json::json!([
            "小米互传",
            "小米互传",
            "某个未知能力",
            "跨端剪贴板"
        ]));
        assert_eq!(
            view.effective_capabilities(),
            vec!["跨端剪贴板", "小米互传"]
        );
    }
}

#[cfg(test)]
mod hotspot_and_recent_apps_view_tests {
    use super::{AppSnapshot, HotspotDeviceView, RecentAppView, SyncDeviceView};
    use serde_json::json;

    #[test]
    fn parses_hotspot_device_view_and_matches_case_insensitively() {
        let hs = HotspotDeviceView::from_json(&json!({
            "device_id": "a1b2c3d4",
            "phase": "Active",
            "ssid": "Xiaomi_Test_AP",
            "password": "secret_password",
            "battery": 86,
            "frequency_band": 2,
            "linked_device_numbers": 1,
        }));
        assert!(hs.is_active());
        assert!(hs.is_active_or_opening());
        assert_eq!(hs.band_label(), Some("5 GHz"));

        let mut snap = AppSnapshot::default();
        snap.devices.push(SyncDeviceView::from_json(&json!({
            "device_id": "A1B2C3D4",
            "device_name": "Xiaomi 15",
        })));
        snap.hotspot_devices.push(hs);

        let found = snap.hotspot_for_device("A1B2C3D4").expect("hotspot state");
        assert_eq!(found.ssid, "Xiaomi_Test_AP");
        assert_eq!(found.password, "secret_password");
    }

    #[test]
    fn parses_recent_apps_and_falls_back_to_package_name() {
        let app1 = RecentAppView::from_json(&json!({
            "device_id": "A1B2C3D4",
            "package_name": "com.tencent.mm",
            "app_name": "微信",
            "sub_screen_enabled": true,
            "support_out_screen": true,
        }));
        let app2 = RecentAppView::from_json(&json!({
            "device_id": "A1B2C3D4",
            "package_name": "com.xiaomi.notes",
            "app_name": "",
        }));
        assert_eq!(app1.display_name(), "微信");
        assert_eq!(app2.display_name(), "com.xiaomi.notes");

        let mut snap = AppSnapshot::default();
        snap.recent_apps = vec![app1, app2];
        assert_eq!(snap.recent_apps_for_device("a1b2c3d4").len(), 2);
    }

    #[test]
    fn parses_notification_history_view_peer_id() {
        let item = super::super::NotificationHistoryView::from_json(&json!({
            "id": 7,
            "package_name": "com.example.chat",
            "title": "示例联系人",
            "content": "你好",
            "device_name": "测试用户的示例手机",
            "peer_id": " DEV-01 ",
            "timestamp_ms": 0,
        }));
        assert_eq!(item.id, 7);
        assert_eq!(item.device_name, "示例手机");
        assert_eq!(item.peer_id, "DEV-01");
    }
}
