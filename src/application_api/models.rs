use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use serde_json::Value;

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
mod operations;
pub use operations::*;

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
        assert_eq!(view.backend_label(), "wlanapi");
        assert_eq!(view.channel_label(), "5 GHz（信道 149）");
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
            "DIRECT-ab-AndroidShare_… 密钥错误（5.9 s）"
        );
        assert_eq!(view.join_stats_label(), "尝试 3 / 失败 1");
        assert_eq!(view.channel_label(), "2.4 GHz（信道 6）");
        let line = view.diagnostic_line();
        assert!(line.contains("p2p.last_join=auth_failed/5900ms"), "{line}");
        assert!(line.contains("p2p.error=\"WlanConnect code 5\""), "{line}");
    }
}

#[cfg(test)]
mod connection_tests;

#[cfg(test)]
mod device_capability_tests {
    use super::DeviceInfo;

    fn device(capabilities: serde_json::Value) -> DeviceInfo {
        DeviceInfo::from_json(&serde_json::json!({
            "device_id": "A1B2C3D4",
            "device_name": "Xiaomi 15S Pro",
            "device_type": "xiaomi_phone",
            "connection_state": "connected",
            "sync_capable": true,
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

    #[test]
    fn device_info_projects_kind_labels_and_capabilities_from_single_source() {
        let pc = DeviceInfo::from_json(&serde_json::json!({
            "device_id": "PC000001",
            "device_name": "示例电脑",
            "device_type": "xiaomi_pc",
            "connection_state": "connected",
            "sync_capable": true,
            "capabilities": [],
        }));
        assert!(pc.is_pc());
        assert_eq!(pc.category_label(), "小米电脑");
        assert!(!pc.supports_mirror());
        assert!(!pc.supports_hotspot());
        assert!(!pc.supports_remote_files());
        assert!(pc.supports_ringfind());
        assert!(!pc.supports_notification_relay());
        assert!(pc.supports_file_transfer());
        assert_eq!(pc.effective_capabilities(), vec!["跨端剪贴板", "小米互传", "响铃查找"]);

        let mac = DeviceInfo::from_json(&serde_json::json!({
            "device_id": "MAC00001",
            "device_name": "Studio Mac",
            "device_type": "apple_mac",
        }));
        assert!(mac.is_pc());
        assert_eq!(mac.category_label(), "Mac");
        assert!(!mac.supports_mirror());
        assert!(mac.supports_ringfind());
        assert!(mac.supports_file_transfer());

        let pad = DeviceInfo::from_json(&serde_json::json!({
            "device_id": "PAD00001",
            "device_name": "示例平板",
            "device_type": "xiaomi_pad",
        }));
        assert!(pad.is_tablet());
        assert!(pad.supports_mirror());
        assert!(pad.supports_remote_files());
        assert!(pad.supports_ringfind());
        assert!(pad.supports_notification_relay());
        assert!(!pad.supports_hotspot());

        let iphone = DeviceInfo::from_json(&serde_json::json!({
            "device_id": "IOS00001",
            "device_name": "Example iPhone",
            "device_type": "apple_iphone",
        }));
        assert_eq!(iphone.category_label(), "iPhone");
        assert!(!iphone.supports_mirror());
        assert!(!iphone.supports_hotspot());
        assert!(!iphone.supports_ringfind());
        assert!(iphone.supports_file_transfer());

        let tv = DeviceInfo::from_json(&serde_json::json!({
            "device_id": "TV000001",
            "device_name": "示例电视",
            "device_type": "xiaomi_tv",
        }));
        assert_eq!(tv.category_label(), "小米电视");
        assert!(!tv.supports_mirror());
        assert!(!tv.supports_file_transfer());
    }
}

#[cfg(test)]
mod hotspot_and_recent_apps_view_tests {
    use super::{AppSnapshot, HotspotDeviceView, RecentAppView, DeviceInfo};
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
        snap.devices.push(DeviceInfo::from_json(&json!({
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

#[cfg(test)]
mod serde_roundtrip_tests {
    use super::*;
    use crate::application_api::{
        events::Domain, AppError, FindCommand, HistoryQuery, HistoryRead, LoginAction, LoginError,
        LoginOutcome, MirrorNavigation, RemoteDeviceFileState, RemoteFileCategory, RemoteFileEntry,
        VerifyChannel,
    };
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn roundtrip<T>(value: &T) -> T
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let encoded = serde_json::to_string(value).expect("serialize should succeed");
        serde_json::from_str(&encoded).expect("deserialize should succeed")
    }

    #[test]
    fn session_id_roundtrips_and_rejects_invalid_uuid() {
        let id = SessionId(uuid::Uuid::parse_str("12345678-1234-5678-9abc-def012345678").unwrap());
        let encoded = serde_json::to_string(&id).unwrap();
        assert_eq!(encoded, "\"12345678-1234-5678-9abc-def012345678\"");
        assert_eq!(serde_json::from_str::<SessionId>(&encoded).unwrap(), id);
        assert!(serde_json::from_str::<SessionId>("\"not-a-uuid\"").is_err());
    }

    #[test]
    fn clipboard_item_view_roundtrips_all_kind_labels_and_falls_back_for_unknown() {
        let samples = [
            ("image/png", false, "图片"),
            ("application/pdf", false, "文件"),
            ("text/plain", true, "跨端文本"),
            ("text/plain", false, "文本"),
        ];
        for (idx, (mime, across, expected_label)) in samples.into_iter().enumerate() {
            let item = ClipboardItemView::from_json(&serde_json::json!({
                "id": idx as i64 + 1,
                "content": if mime.starts_with("text/") { "hello" } else { "/tmp/fixture.bin" },
                "mime_type": mime,
                "is_across_devices": across,
                "source_device_id": across.then_some("DEV-01"),
                "source_device_name": across.then_some("示例手机"),
                "source_device_type": across.then_some("phone"),
                "created_at_ms": 1_700_000_000_000i64,
                "is_favorite": idx % 2 == 0,
            }));
            assert_eq!(item.kind_label, expected_label);
            assert_eq!(roundtrip(&item), item);
        }

        let mut raw = serde_json::to_value(ClipboardItemView::from_json(&serde_json::json!({
            "id": 99,
            "content": "fallback",
            "mime_type": "text/plain",
        })))
        .unwrap();
        raw["kind_label"] = serde_json::json!("未知标签");
        let decoded: ClipboardItemView = serde_json::from_value(raw).unwrap();
        assert_eq!(decoded.kind_label, "文本");
    }

    #[test]
    fn client_status_roundtrips_all_notify_descriptions_and_falls_back_for_unknown() {
        use crate::services::notify_trans::ClientPhase as ServicePhase;

        let phases = [
            ServicePhase::Disconnected,
            ServicePhase::ExchangingKey,
            ServicePhase::Subscribing,
            ServicePhase::Ready,
            ServicePhase::PermissionDenied,
            ServicePhase::SwitchOff,
            ServicePhase::Failed,
            ServicePhase::TimedOut,
        ];
        for phase in phases {
            let status = ClientStatus {
                peer_id: "DEV-01".into(),
                phase: phase.into(),
                description: phase.description(),
            };
            assert_eq!(roundtrip(&status), status);
        }

        let raw = serde_json::json!({
            "peer_id": "DEV-02",
            "phase": "Failed",
            "description": "未收录的历史文案",
        });
        let decoded: ClientStatus = serde_json::from_value(raw).unwrap();
        assert_eq!(decoded.description, "");
    }

    #[test]
    fn history_read_roundtrips_notifications_with_arc_hashset() {
        let with_ids = HistoryRead {
            query: HistoryQuery::Notifications {
                ids: Some(Arc::new(HashSet::from([101, 202, 303]))),
                search: "验证码".into(),
            },
            after: Some(202),
            offset: 16,
            limit: 64,
        };
        assert_eq!(roundtrip(&with_ids), with_ids);

        let without_ids = HistoryRead {
            query: HistoryQuery::Notifications {
                ids: None,
                search: String::new(),
            },
            after: None,
            offset: 0,
            limit: 64,
        };
        assert_eq!(roundtrip(&without_ids), without_ids);

        let clipboard = HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::Favorites,
                search: "rust".into(),
                ascending: true,
            },
            after: Some(42),
            offset: 64,
            limit: 64,
        };
        assert_eq!(roundtrip(&clipboard), clipboard);
    }

    #[test]
    fn app_error_and_boundary_enums_roundtrip() {
        let errors = [
            AppError::NotLoggedIn,
            AppError::Login(LoginError::QrVerificationRequired),
            AppError::Login(LoginError::InvalidVerificationCode),
            AppError::DeviceOffline,
            AppError::UnsupportedDevice,
            AppError::TransferRejected,
            AppError::FileAlreadyExists,
            AppError::Internal("remote_file_rename_failed".into()),
        ];
        for err in errors {
            assert_eq!(roundtrip(&err), err);
        }

        for domain in Domain::ALL {
            assert_eq!(roundtrip(&domain), domain);
        }
        assert_eq!(roundtrip(&MirrorNavigation::Recents), MirrorNavigation::Recents);
        assert_eq!(roundtrip(&FindCommand::Ring), FindCommand::Ring);
        assert_eq!(
            roundtrip(&LoginAction::Verify("123456".into())),
            LoginAction::Verify("123456".into())
        );
        let outcome = LoginOutcome::CodeSent {
            channel: VerifyChannel::Email,
            cooldown_secs: 60,
            rate_limited: true,
        };
        assert_eq!(roundtrip(&outcome), outcome);
    }

    #[test]
    fn remote_file_models_roundtrip() {
        let entry = RemoteFileEntry {
            name: "photo.jpg".into(),
            path: "/DCIM/Camera/photo.jpg".into(),
            parent_path: "/DCIM/Camera".into(),
            is_dir: false,
            size: 2_048_576,
            category: RemoteFileCategory::Image,
            mirror_resource_url: Some("http://127.0.0.1:8080/fixture".into()),
            local_cache_path: Some("/tmp/fixture/photo.jpg".into()),
        };
        assert_eq!(roundtrip(&entry), entry);

        let state = RemoteDeviceFileState {
            device_id: "DEV-01".into(),
            device_name: "示例手机".into(),
            reachable: true,
            mount_ready: false,
            auth_status: "ready".into(),
            indexed_file_count: 128,
            storage_info: vec![crate::application_api::remote_file::StorageInfo {
                total_size: 256_000_000_000,
                available_size: 128_000_000_000,
            }],
            last_error: Some("远程文件连接失败，请重新连接".into()),
        };
        assert_eq!(roundtrip(&state), state);
    }

    #[test]
    fn update_variants_including_tasks_and_shared_lists_roundtrip() {
        let transfer = MiShareTransferView::from_json(&serde_json::json!({
            "transfer_id": "inbound-001",
            "file_name": "archive.zip",
            "local_path": "/tmp/archive.zip",
            "total_bytes": 10_000u64,
            "transferred_bytes": 5_000u64,
            "is_complete": false,
            "failed": false,
            "start_time_ms": 1_700_000_000_000i64,
            "speed_bps": 2_048u64,
            "peer_device_name": "示例手机",
            "transport_channel": "wlan",
        }));
        let tasks_update = Update::Tasks(vec![
            ("inbound-001".into(), Some(transfer.clone())),
            ("outbound-002".into(), None),
        ]);
        assert_eq!(roundtrip(&tasks_update), tasks_update);

        let mirror_update = Update::from(MirrorSnapshot {
            mirror_active: true,
            mirror_device: Some("DEV-01".into()),
            mirror_devices: vec!["DEV-01".into()],
            mirror_sessions: vec![MirrorSession {
                id: SessionId(uuid::Uuid::nil()),
                device_id: "DEV-01".into(),
                screen_id: 0,
                state: MirrorState::Streaming,
                audio_enabled: true,
            }],
            mirror_operation_states: HashMap::from([("DEV-01".into(), MirrorState::Streaming)]),
            mirror_video_frames: 42,
            mirror_device_frames: HashMap::from([("DEV-01".into(), 42)]),
            mirror_audio_enabled: true,
            mirror_device_audio: HashMap::from([("DEV-01".into(), true)]),
            recent_apps: vec![RecentAppView {
                device_id: "DEV-01".into(),
                package_name: "com.example.app".into(),
                app_name: "示例应用".into(),
                sub_screen_enabled: true,
                support_out_screen: false,
                app_icon_path: Some(PathBuf::from("/tmp/icon.png")),
            }],
        });
        assert_eq!(roundtrip(&mirror_update), mirror_update);

        let notif_update = Update::from(NotificationState {
            notifications: vec![NotificationHistoryView::from_json(&serde_json::json!({
                "id": 7,
                "package_name": "com.example.chat",
                "title": "标题",
                "content": "正文",
                "device_name": "示例手机",
                "peer_id": "DEV-01",
                "timestamp_ms": 1_700_000_000_000i64,
            }))]
            .into(),
            notifications_more: true,
            notification_sources: vec![NotificationSource {
                id: 7,
                device_name: "示例手机".into(),
                peer_id: "DEV-01".into(),
            }]
            .into(),
        });
        assert_eq!(roundtrip(&notif_update), notif_update);

        let relay_update = Update::from(RelayState {
            notification_relay: vec![ClientStatus {
                peer_id: "DEV-01".into(),
                phase: ClientPhase::Ready,
                description: "手机通知流转已就绪",
            }],
        });
        assert_eq!(roundtrip(&relay_update), relay_update);
    }

    #[test]
    fn english_locale_localizes_labels_and_keeps_diagnostic_line_stable() {
        use crate::i18n::{with_test_locale, Locale};

        let p2p = P2pView::from_snapshot(&serde_json::json!({
            "p2p": {
                "state": "ready",
                "backend": "wlanapi",
                "interface": "WLAN",
                "advertised_medium": true,
                "preference": "auto",
                "wifi_frequency": 5745,
                "joins": 2,
                "failures": 1,
                "last_join": null
            }
        }));
        let zh_diag = p2p.diagnostic_line();
        with_test_locale(Locale::EnUs, || {
            assert_eq!(p2p.diagnostic_line(), zh_diag);
            assert_eq!(p2p.state_label(), "Ready");
            assert_eq!(p2p.channel_label(), "5 GHz (Ch 149)");
            assert_eq!(p2p.join_stats_label(), "Attempts 2 / Failed 1");
            assert_eq!(HistoryFilter::All.label(), "All");
            assert_eq!(HistoryFilter::Favorites.label(), "Favorites");
        });
    }
}
