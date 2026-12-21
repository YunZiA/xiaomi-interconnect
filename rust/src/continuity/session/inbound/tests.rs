use super::constants::LOGICAL_SYNC_TIMEOUT_MS;
use super::constants::MAX_CONCURRENT_SESSIONS;
use super::constants::MESSAGE_CENTER_SYNC_SERVICE;
use super::constants::MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE;
use super::constants::RECIPROCAL_SYNC_TRUST_LEVEL;
use super::constants::SAME_ACCOUNT_TRUST_LEVEL;
use super::constants::UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE;
use super::constants::WIFI_LAN_MEDIUM_GROUP;
use super::identity::local_device_info;
use super::identity::sanitize_device_name;
use super::identity::xiaomi_source_device_type;
use super::identity::PeerDisplayInfo;
use super::protocol::decode_authenticated_request;
use super::protocol::non_target_initial_sync_service;
use super::protocol::validate_message_center_request;
use super::routes::encode_auth_reciprocal_sync_info;
use super::routes::encode_quick_reciprocal_sync_info;
use super::server::reserve_session_worker;
use crate::host::config::AppConfig;
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::discovery::mdns::LYRA_PC_DEVICE_TYPE;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::profile::LinuxHardwareDescriptor;
use crate::continuity::wire::logical_channel::decode_protocol_logical_frame;
use crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::continuity::wire::netbus_frame::decode_miconnect_frame;
use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::sync_info_inner_frame;
use crate::continuity::wire::netbus_frame::ConfirmInfoFrame;
use crate::continuity::wire::netbus_frame::DeviceInfo;
use crate::continuity::wire::netbus_frame::LogiConnRequestFrame;
use crate::continuity::wire::netbus_frame::LogiConnSyncInfoFrame;
use crate::continuity::wire::netbus_frame::UidFeatureInfo;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::sync_frame::TrustedGroupInfoFrame;
use crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE;
use crate::continuity::session::ipc_bus::XiaomiClipboardCommand;
use crate::continuity::session::ipc_bus::XiaomiServiceCommandBus as ServiceCommandBus;
use crate::continuity::session::ipc_bus::XiaomiServiceConnectionTracker as ServiceConnectionTracker;
use prost::Message;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[test]
fn cli_defaults_and_timeout_bounds_are_preserved() {
    use super::cli::{parse_options, Invocation};
    use std::time::Duration;
    let Invocation::Run(defaults) = parse_options(Vec::new()).unwrap() else {
        panic!("expected run");
    };
    assert_eq!(defaults.accept_timeout, Duration::from_secs(60));
    assert_eq!(defaults.observe_duration, Duration::from_secs(30));
    let Invocation::Run(bounded) =
        parse_options(["--accept-seconds", "0", "--observe-seconds", "999"].map(str::to_owned))
            .unwrap()
    else {
        panic!("expected run");
    };
    assert_eq!(bounded.accept_timeout, Duration::from_secs(1));
    assert_eq!(bounded.observe_duration, Duration::from_secs(300));
}

#[test]
fn cli_rejects_invalid_arguments_and_help_has_no_process_exit() {
    use super::cli::{parse_options, Invocation};
    for args in [
        vec!["--unknown"],
        vec!["--accept-seconds"],
        vec!["--observe-seconds", "invalid"],
    ] {
        assert!(parse_options(args.into_iter().map(str::to_owned)).is_err());
    }
    assert!(matches!(
        parse_options(["--help".to_owned()]).unwrap(),
        Invocation::Help
    ));
}

#[test]
fn physical_device_info_uses_discovery_short_id() {
    let profile = LinuxDeviceProfile::create(&LinuxHardwareDescriptor {
        hardware: "test-hardware".into(),
        brand: "Linux".into(),
        product: "PC".into(),
        model: "test-model".into(),
    })
    .unwrap();
    let config = AppConfig {
        device_id: "unused-config-device-id".into(),
        device_name: "Linux PC".into(),
        sync_port: 14929,
        poll_interval_ms: 500,
        max_history: 50,
        persist_clipboard_history: true,
        ttl_seconds: 43_200,
        notifications_enabled: true,
        tray_flash_enabled: true,
        data_dir: PathBuf::from("/tmp"),
    };

    let info = local_device_info(&config, &profile, u32::from(LYRA_PC_DEVICE_TYPE));

    assert_eq!(info.device_id, profile.device_id_short_hex());
    assert_eq!(info.device_id.len(), 8);
    assert_ne!(info.device_id, profile.did());
}

fn canonical_request(private_data: Vec<u8>) -> LogiConnRequestFrame {
    LogiConnRequestFrame {
        further_confirm: false,
        service_name: MESSAGE_CENTER_SYNC_SERVICE.to_owned(),
        private_data,
        trust_level: SAME_ACCOUNT_TRUST_LEVEL,
        timeout: LOGICAL_SYNC_TIMEOUT_MS,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    }
}

#[test]
fn reciprocal_sync_info_is_plaintext_and_assigns_server_route() {
    const LOCAL_ID: u8 = 0x31;
    const PEER_ID: u8 = 0x52;
    const LOGI_CONN_ID: u32 = 0x0102_0304;
    const ACCOUNT_UID: &str = "test-account-uid";
    const PEER_SERVICE: &str = MESSAGE_CENTER_SYNC_SERVICE;

    let encoded = encode_auth_reciprocal_sync_info(
        LOCAL_ID,
        PEER_ID,
        LOGI_CONN_ID,
        ACCOUNT_UID,
        PEER_SERVICE,
    )
    .unwrap();
    let outer = decode_miconnect_frame(&encoded).unwrap();
    let frames = &outer.frame_v0.unwrap().logi_conn_frames;
    assert_eq!(frames.len(), 1);
    let logical = &frames[0];
    assert_eq!(logical.local_id, u32::from(LOCAL_ID));
    assert_eq!(logical.remote_id, u32::from(PEER_ID));
    assert_eq!(logical.logi_conn_id, LOGI_CONN_ID);
    assert!(!logical.encrypt);

    let inner = decode_protocol_logical_frame(logical, None).unwrap();
    let Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) = inner.frame else {
        panic!("reciprocal frame is not SyncInfo");
    };
    assert_eq!(sync_info.timeout, LOGICAL_SYNC_TIMEOUT_MS);
    assert_eq!(sync_info.trust_level, RECIPROCAL_SYNC_TRUST_LEVEL);
    assert_eq!(sync_info.device_key, 0);
    assert_eq!(sync_info.service_name, PEER_SERVICE);
    assert!(sync_info.encrypted_cred.is_empty());
    assert_eq!(sync_info.field7_unknown, 0);
    assert!(sync_info.field8_unknown.is_empty());
    assert!(sync_info
        .uid_feature
        .as_ref()
        .is_some_and(|feature| feature.matches_account_uid(ACCOUNT_UID)));
}

#[test]
fn quick_reciprocal_sync_info_carries_reusable_key_and_encrypted_credential() {
    const LOCAL_ID: u8 = 0x31;
    const PEER_ID: u8 = 0x52;
    const LOGI_CONN_ID: u32 = 0x0102_0304;
    const ACCOUNT_UID: &str = "test-account-uid";
    const PEER_SERVICE: &str = MESSAGE_CENTER_SYNC_SERVICE;
    const LOCAL_KEY_INDEX: u32 = 0x1122_3344;

    let keys = DirectionalD2dKeys::from_shared_session_key([0x5a; 32]);
    let credential = TrustedGroupInfoFrame {
        trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
        same_account_credential: vec![1, 2, 3],
        ..Default::default()
    }
    .encode_to_vec();
    let encoded = encode_quick_reciprocal_sync_info(
        LOCAL_ID,
        PEER_ID,
        LOGI_CONN_ID,
        ACCOUNT_UID,
        PEER_SERVICE,
        LOCAL_KEY_INDEX,
        &credential,
        &keys,
        0,
        0,
    )
    .unwrap();
    let outer = decode_miconnect_frame(&encoded).unwrap();
    let frames = &outer.frame_v0.unwrap().logi_conn_frames;
    assert_eq!(frames.len(), 1);
    let logical = &frames[0];
    assert_eq!(logical.local_id, u32::from(LOCAL_ID));
    assert_eq!(logical.remote_id, u32::from(PEER_ID));
    assert_eq!(logical.logi_conn_id, LOGI_CONN_ID);
    assert!(!logical.encrypt);

    let inner = decode_protocol_logical_frame(logical, None).unwrap();
    let Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) = inner.frame else {
        panic!("quick reciprocal frame is not SyncInfo");
    };
    assert_eq!(sync_info.trust_level, RECIPROCAL_SYNC_TRUST_LEVEL);
    assert_eq!(sync_info.device_key, LOCAL_KEY_INDEX);
    assert_eq!(sync_info.service_name, PEER_SERVICE);
    assert_eq!(
        keys.open_inbound(&sync_info.encrypted_cred).unwrap(),
        credential
    );
    assert!(sync_info.field8_unknown.is_empty());
    assert!(sync_info
        .uid_feature
        .as_ref()
        .is_some_and(|feature| feature.matches_account_uid(ACCOUNT_UID)));
}

#[test]
fn recognizes_non_target_service_as_an_independent_initial_route() {
    let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: LOGICAL_SYNC_TIMEOUT_MS,
        trust_level: SAME_ACCOUNT_TRUST_LEVEL,
        device_key: 1,
        service_name: "com.example.OtherService".to_owned(),
        uid_feature: Some(UidFeatureInfo::for_account_uid("test-account").unwrap()),
        encrypted_cred: vec![1],
        field7_unknown: 0,
        field8_unknown: vec![2],
    });
    let encoded = encode_protocol_miconnect_frame(2, 0, 0x0102_0304, &inner, None).unwrap();
    let outer = decode_miconnect_frame(&encoded).unwrap();
    let logical = &outer.frame_v0.unwrap().logi_conn_frames[0];

    assert_eq!(
        non_target_initial_sync_service(logical),
        Some("com.example.OtherService".to_owned())
    );
}

#[test]
fn does_not_classify_message_center_sync_as_a_non_target_route() {
    let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: LOGICAL_SYNC_TIMEOUT_MS,
        trust_level: SAME_ACCOUNT_TRUST_LEVEL,
        device_key: 1,
        service_name: MESSAGE_CENTER_SYNC_SERVICE.to_owned(),
        uid_feature: Some(UidFeatureInfo::for_account_uid("test-account").unwrap()),
        encrypted_cred: vec![1],
        field7_unknown: 0,
        field8_unknown: vec![2],
    });
    let encoded = encode_protocol_miconnect_frame(2, 0, 0x0102_0304, &inner, None).unwrap();
    let outer = decode_miconnect_frame(&encoded).unwrap();
    let logical = &outer.frame_v0.unwrap().logi_conn_frames[0];

    assert_eq!(non_target_initial_sync_service(logical), None);
}

#[test]
fn accepts_both_dedicated_clipboard_service_names_with_final_confirmation() {
    for service_name in [
        UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE,
        MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE,
    ] {
        let request = LogiConnRequestFrame {
            further_confirm: true,
            service_name: service_name.to_owned(),
            private_data: vec![1, 2, 3],
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        validate_message_center_request(&request).unwrap();
    }
}

#[test]
fn generic_message_center_still_rejects_final_confirmation() {
    let mut request = canonical_request(Vec::new());
    request.further_confirm = true;
    assert!(validate_message_center_request(&request).is_err());
}

#[test]
fn accepts_hyperos_request_with_omitted_default_confirm_info() {
    let request = canonical_request(Vec::new());
    validate_message_center_request(&request).unwrap();
    let wrapped = crate::continuity::wire::netbus_frame::request_inner_frame(request);
    let encoded = wrapped.encode_to_vec();
    decode_authenticated_request(&encoded).unwrap();
}

#[test]
fn accepts_explicit_native_generic_slave_confirm_info() {
    let private_data = ConfirmInfoFrame::generic_local_slave()
        .encode_private_data()
        .unwrap();
    validate_message_center_request(&canonical_request(private_data)).unwrap();
}

#[test]
fn rejects_non_default_confirm_info() {
    let invalid = ConfirmInfoFrame {
        field1_unknown: Some(1),
        field2_unknown: Some(0),
    }
    .encode_to_vec();
    assert!(validate_message_center_request(&canonical_request(invalid)).is_err());
}

#[test]
fn service_commands_are_broadcast_to_every_existing_session() {
    let commands = ServiceCommandBus::default();
    let mut phone_a = commands.subscribe();
    let mut phone_b = commands.subscribe();

    commands.publish("first".to_owned());
    commands.publish("second".to_owned());

    assert_eq!(
        commands.commands_after(&mut phone_a),
        vec![
            XiaomiClipboardCommand::Text("first".to_owned()),
            XiaomiClipboardCommand::Text("second".to_owned())
        ]
    );
    assert_eq!(
        commands.commands_after(&mut phone_b),
        vec![
            XiaomiClipboardCommand::Text("first".to_owned()),
            XiaomiClipboardCommand::Text("second".to_owned())
        ]
    );
    assert!(commands.commands_after(&mut phone_a).is_empty());
}

#[test]
fn late_service_command_subscriber_does_not_replay_stale_clipboard() {
    let commands = ServiceCommandBus::default();
    commands.publish("stale".to_owned());
    let mut late_phone = commands.subscribe();

    assert!(commands.commands_after(&mut late_phone).is_empty());
    commands.publish("fresh".to_owned());
    assert_eq!(
        commands.commands_after(&mut late_phone),
        vec![XiaomiClipboardCommand::Text("fresh".to_owned())]
    );
}

#[test]
fn connection_tracker_stays_connected_until_the_last_route_closes() {
    let tracker = Arc::new(ServiceConnectionTracker::default());
    let first = tracker.register_device("1234ABCD");
    let second = tracker.register_device("87654321");
    assert_eq!(tracker.active_routes(), 2);
    assert_eq!(tracker.active_devices(), 2);

    drop(first);
    assert_eq!(tracker.active_routes(), 1);
    drop(second);
    assert_eq!(tracker.active_routes(), 0);
}

#[test]
fn session_worker_limit_is_shared_and_released_on_drop() {
    let active = Arc::new(AtomicUsize::new(0));
    let guards = (0..MAX_CONCURRENT_SESSIONS)
        .map(|_| reserve_session_worker(&active).expect("slot should be available"))
        .collect::<Vec<_>>();
    assert!(reserve_session_worker(&active).is_none());
    assert_eq!(active.load(Ordering::Acquire), MAX_CONCURRENT_SESSIONS);

    drop(guards);
    assert_eq!(active.load(Ordering::Acquire), 0);
    assert!(reserve_session_worker(&active).is_some());
}

#[test]
fn peer_display_uses_the_physical_device_name_and_type() {
    let physical = DeviceInfo {
        device_name: "  Living Room Phone  ".to_owned(),
        device_type: 1,
        ..Default::default()
    };
    let display = PeerDisplayInfo::from_physical(&physical);
    assert_eq!(display.device_name.as_deref(), Some("Living Room Phone"));
    assert_eq!(display.device_type, Some(1));
    assert_eq!(xiaomi_source_device_type(1), "phone");
}

#[test]
fn trusted_real_device_name_overrides_generic_physical_name() {
    let physical = DeviceInfo {
        device_name: "Xiaomi Device".to_owned(),
        device_type: 1,
        ..Default::default()
    };
    let mut display = PeerDisplayInfo::from_physical(&physical);
    display.update_from_trusted(&TrustedDeviceInfoFrame {
        bond_ble_mac: String::new(),
        device_name: "Owner's Phone".to_owned(),
        market_name: "Market Model".to_owned(),
        device_type: 1,
        ..Default::default()
    });
    assert_eq!(display.device_name.as_deref(), Some("Owner's Phone"));
}

#[test]
fn device_name_metadata_is_bounded_and_single_line() {
    let value = format!("{}\nignored", "a".repeat(160));
    let sanitized = sanitize_device_name(&value).unwrap();
    assert_eq!(sanitized.chars().count(), 128);
    assert!(!sanitized.chars().any(char::is_control));
}
