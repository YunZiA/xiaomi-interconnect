use super::account::credentials_match;
use super::clipboard::local_clipboard_record_uses_file_transport;
use super::helper_events::parse_xiaomi_service_message;
use super::helper_events::register_xiaomi_clipboard_event;
use super::history::pending_event_batch;
use super::history::trim_pending_events;
use super::sync::filter_visible_discovered_devices;
use super::sync::should_start_realtime_after_identity_bootstrap;
use super::PendingClipboardEvent;
use super::Runtime;
use super::XiaomiServiceMessage;
use super::XIAOMI_EVENT_DEDUP_WINDOW;
use super::XIAOMI_SERVICE_DIAGNOSTIC_PREFIX;
use super::XIAOMI_SERVICE_EVENT_PREFIX;
use super::XIAOMI_SERVICE_ROUTE_PREFIX;
use super::XIAOMI_SERVICE_STATE_PREFIX;
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::VERSION as SERVICE_API_VERSION;
use crate::host::storage::ClipboardRecord;
use crate::continuity::identity::account::ServiceToken;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::Digest;
use sha2::Sha256;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

fn test_credential(service_token: &str) -> ServiceToken {
    ServiceToken {
        sid: XIAOMI_ACCOUNT_SID.to_owned(),
        service_token: service_token.to_owned(),
        user_id: "10001".to_owned(),
        c_user_id: "encrypted-user".to_owned(),
        ssecurity: "base64-security".to_owned(),
        pass_token: Some("pass-token".to_owned()),
        user_name: Some("fixture".to_owned()),
    }
}

#[test]
fn owned_runtimes_keep_history_accounts_errors_and_tray_events_isolated() {
    let first = Runtime::for_test();
    let second = Runtime::for_test();
    first
        .enqueue_record(ClipboardRecord {
            id: 0,
            content: "isolated fixture".into(),
            mime_type: "text/plain".into(),
            is_across_devices: false,
            source_device_id: None,
            source_device_name: None,
            source_device_type: None,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            is_favorite: false,
        })
        .unwrap();
    *first.account.credential.lock().unwrap() = Some(test_credential("fixture-token"));
    first.set_last_error("first runtime only");
    first.queue_tray_file(std::path::PathBuf::from("/tmp/isolated-fixture"));

    assert_eq!(first.history.db.get_history(10).unwrap().len(), 1);
    assert!(second.history.db.get_history(10).unwrap().is_empty());
    assert_eq!(first.history.pending_events.lock().unwrap().len(), 1);
    assert!(second.history.pending_events.lock().unwrap().is_empty());
    assert_eq!(first.is_logged_in(), 1);
    assert_eq!(second.is_logged_in(), 0);
    assert!(second.last_error.lock().unwrap().is_none());
    assert!(second.take_tray_file().is_none());
    assert_eq!(
        first.take_tray_file().unwrap(),
        std::path::PathBuf::from("/tmp/isolated-fixture")
    );

    first.shutdown_daemon_runtime();
    assert!(first.is_closed());
    assert!(!second.is_closed());
    assert!(
        second
            .dispatch_service_api(r#"{"version":1,"method":"service.snapshot"}"#)
            .ok
    );
}

#[test]
fn shutdown_is_idempotent_and_rejects_startup_and_stale_bootstrap_callbacks() {
    let runtime = Runtime::for_test();
    let generation = runtime
        .account
        .bootstrap_generation
        .load(std::sync::atomic::Ordering::Acquire);
    runtime.shutdown_daemon_runtime();
    let closed_generation = runtime
        .account
        .bootstrap_generation
        .load(std::sync::atomic::Ordering::Acquire);
    runtime.shutdown_daemon_runtime();
    assert_eq!(closed_generation, generation + 1);
    assert_eq!(
        runtime
            .account
            .bootstrap_generation
            .load(std::sync::atomic::Ordering::Acquire),
        closed_generation
    );
    runtime.finish_identity_bootstrap(generation, Err(anyhow::anyhow!("stale callback")));
    assert!(runtime.last_error.lock().unwrap().is_none());
    assert!(runtime.start().is_err());
    assert!(runtime.start_unified_service().is_err());
    assert!(runtime.ensure_realtime_service().is_err());
    assert!(runtime.start_mdns_service().is_err());
    assert!(runtime.start_xiaomi_inbound_process().is_err());
    assert!(!runtime
        .transport
        .service_requested
        .load(std::sync::atomic::Ordering::Acquire));
    assert!(!runtime
        .clipboard
        .clipboard_monitor_running
        .load(std::sync::atomic::Ordering::Acquire));
    let response = runtime.dispatch_daemon_request(r#"{"version":1,"method":"clipboard.events"}"#);
    assert_eq!(response.error.unwrap().code, "runtime_closed");
    assert!(
        runtime
            .dispatch_daemon_request(r#"{"version":1,"method":"runtime.shutdown"}"#)
            .ok
    );
}

#[test]
fn tray_file_queue_is_bounded_and_fifo() {
    let runtime = Runtime::for_test();
    for index in 0..34 {
        runtime.queue_tray_file(std::path::PathBuf::from(format!("/tmp/fixture-{index}")));
    }
    for index in 2..34 {
        assert_eq!(
            runtime.take_tray_file().unwrap(),
            std::path::PathBuf::from(format!("/tmp/fixture-{index}"))
        );
    }
    assert!(runtime.take_tray_file().is_none());
}

#[test]
fn tray_text_queue_is_bounded_and_fifo() {
    let runtime = Runtime::for_test();
    for index in 0..34 {
        runtime.queue_tray_text(format!("text-{index}"));
    }
    for index in 2..34 {
        assert_eq!(runtime.take_tray_text().unwrap(), format!("text-{index}"));
    }
    assert!(runtime.take_tray_text().is_none());
}

#[test]
fn tray_flash_is_consumed_once_triggered() {
    let runtime = Runtime::for_test();
    assert!(!runtime.take_tray_flash());
    runtime.trigger_tray_flash();
    assert!(runtime.take_tray_flash());
    assert!(!runtime.take_tray_flash());
}

#[test]
fn repeated_credential_load_is_recognized_as_idempotent() {
    let credential = test_credential("service-token");
    assert!(credentials_match(&credential, &credential.clone()));

    let replacement = test_credential("replacement-token");
    assert!(!credentials_match(&credential, &replacement));
}

#[test]
fn unified_service_api_rejects_malformed_or_unknown_versions() {
    let runtime = Runtime::for_test();
    let malformed = runtime.dispatch_service_api("not-json");
    assert!(!malformed.ok);
    assert_eq!(malformed.error.unwrap().code, "invalid_request");

    let unsupported =
        runtime.dispatch_service_api(r#"{"version":2,"method":"service.snapshot","params":{}}"#);
    assert!(!unsupported.ok);
    assert_eq!(unsupported.error.unwrap().code, "unsupported_version");
}

#[test]
fn desktop_client_initialization_contract_remains_supported() {
    let runtime = Runtime::for_test();
    *runtime.account.credential.lock().unwrap() = Some(test_credential("service-token"));
    let requests = [
        r#"{"version":1,"method":"runtime.info","params":{}}"#,
        r#"{"version":1,"method":"clipboard.history_persistence.get","params":{}}"#,
        r#"{"version":1,"method":"clipboard.history_ttl.get","params":{}}"#,
        r#"{"version":1,"method":"account.load","params":{}}"#,
        r#"{"version":1,"method":"service.snapshot","params":{}}"#,
        r#"{"version":1,"method":"clipboard.events.cursor","params":{}}"#,
        r#"{"version":1,"method":"clipboard.history","params":{}}"#,
        r#"{"version":1,"method":"clipboard.set_polling_suspended","params":{"suspended":false}}"#,
        r#"{"version":1,"method":"clipboard.events","params":{"after":0,"limit":64}}"#,
    ];

    for request in requests {
        let response = runtime.dispatch_daemon_request(request);
        assert!(
            response.ok,
            "desktop initialization request failed: {request}"
        );
    }
}

#[test]
fn notification_and_tray_flash_settings_roundtrip() {
    let runtime = Runtime::for_test();
    let notif_get = runtime.dispatch_daemon_request(
        r#"{"version":1,"method":"config.notifications.get","params":{}}"#,
    );
    assert!(notif_get.ok);
    assert_eq!(notif_get.result.unwrap()["enabled"], true);

    let notif_set = runtime.dispatch_daemon_request(
        r#"{"version":1,"method":"config.notifications.set","params":{"enabled":false}}"#,
    );
    assert!(notif_set.ok);
    assert_eq!(notif_set.result.unwrap()["enabled"], false);
    assert!(!runtime.notifications_enabled());

    let flash_get = runtime
        .dispatch_daemon_request(r#"{"version":1,"method":"config.tray_flash.get","params":{}}"#);
    assert!(flash_get.ok);
    assert_eq!(flash_get.result.unwrap()["enabled"], true);

    let flash_set = runtime.dispatch_daemon_request(
        r#"{"version":1,"method":"config.tray_flash.set","params":{"enabled":false}}"#,
    );
    assert!(flash_set.ok);
    assert_eq!(flash_set.result.unwrap()["enabled"], false);
    assert!(!runtime.tray_flash_enabled());
}

#[test]
fn history_persistence_contract_uses_the_public_method_name() {
    let runtime = Runtime::for_test();
    let set = runtime.dispatch_daemon_request(
        r#"{"version":1,"method":"clipboard.history_persistence.set","params":{"enabled":true}}"#,
    );
    assert!(set.ok);
    assert!(runtime.history_persistence_enabled());

    let legacy_typo = runtime.dispatch_daemon_request(
        r#"{"version":1,"method":"clipboard.history.history_persistence.get","params":{}}"#,
    );
    assert_eq!(legacy_typo.error.unwrap().code, "unsupported_method");
}


#[test]
fn realtime_start_waits_for_both_user_intent_and_identity_bootstrap() {
    assert!(!should_start_realtime_after_identity_bootstrap(
        false, false
    ));
    assert!(!should_start_realtime_after_identity_bootstrap(true, false));
    assert!(!should_start_realtime_after_identity_bootstrap(false, true));
    assert!(should_start_realtime_after_identity_bootstrap(true, true));
}

#[test]
fn unified_service_api_request_has_stable_versioned_shape() {
    let request: ServiceApiRequest = serde_json::from_str(
        r#"{"version":1,"method":"clipboard.send_text","params":{"text":"hello"}}"#,
    )
    .unwrap();
    assert_eq!(request.version, SERVICE_API_VERSION);
    assert_eq!(request.method, "clipboard.send_text");
    assert_eq!(request.params["text"], "hello");

    let encoded = serde_json::to_value(service_api_success(serde_json::json!({
        "accepted": true
    })))
    .unwrap();
    assert_eq!(encoded["version"], SERVICE_API_VERSION);
    assert_eq!(encoded["ok"], true);
    assert_eq!(encoded["result"]["accepted"], true);
    assert!(encoded.get("error").is_none());
}

#[test]
fn parses_helper_state_messages() {
    let line = format!("{XIAOMI_SERVICE_STATE_PREFIX}connected");
    let message = parse_xiaomi_service_message(&line).unwrap().unwrap();
    match message {
        XiaomiServiceMessage::State(state) => assert_eq!(state, "connected"),
        XiaomiServiceMessage::Diagnostic(_)
        | XiaomiServiceMessage::Route(_)
        | XiaomiServiceMessage::Clipboard(_) => {
            panic!("expected a helper state")
        }
    }
}

#[test]
fn parses_each_clipboard_event_without_collapsing_payloads() {
    let payload = serde_json::json!({
        "text": "private parser fixture",
        "source_device_id": "fixture-device",
        "source_device_name": "Fixture Phone",
        "source_device_type": "phone",
        "created_at_ms": 1_725_000_000_123_i64,
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let line = format!("{XIAOMI_SERVICE_EVENT_PREFIX}{encoded}");
    let message = parse_xiaomi_service_message(&line).unwrap().unwrap();
    match message {
        XiaomiServiceMessage::Clipboard(event) => {
            assert_eq!(event.text, "private parser fixture");
            assert_eq!(event.source_device_id, "fixture-device");
            assert_eq!(event.source_device_name, "Fixture Phone");
            assert_eq!(event.source_device_type, "phone");
            assert_eq!(event.created_at_ms, 1_725_000_000_123_i64);
        }
        XiaomiServiceMessage::State(_)
        | XiaomiServiceMessage::Diagnostic(_)
        | XiaomiServiceMessage::Route(_) => {
            panic!("expected a clipboard event")
        }
    }
}

#[test]
fn parses_file_start_events_with_sequence_and_media_metadata() {
    let payload = serde_json::json!({
        "kind": "file_start",
        "sequence_id": 37,
        "file_name": "photo.heic",
        "mime_type": "image/heic",
        "source_device_id": "fixture-device",
        "source_device_name": "Fixture Phone",
        "source_device_type": "phone",
        "created_at_ms": 1_725_000_000_123_i64,
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let line = format!("{XIAOMI_SERVICE_EVENT_PREFIX}{encoded}");
    let message = parse_xiaomi_service_message(&line).unwrap().unwrap();
    match message {
        XiaomiServiceMessage::Clipboard(event) => {
            assert_eq!(event.kind, "file_start");
            assert_eq!(event.sequence_id, 37);
            assert_eq!(event.file_name, "photo.heic");
            assert_eq!(event.mime_type, "image/heic");
        }
        XiaomiServiceMessage::State(_)
        | XiaomiServiceMessage::Diagnostic(_)
        | XiaomiServiceMessage::Route(_) => {
            panic!("expected a file-start clipboard event")
        }
    }
}

#[test]
fn parses_data_free_helper_diagnostic() {
    let line = format!("{XIAOMI_SERVICE_DIAGNOSTIC_PREFIX}physical_sync_timeout");
    let message = parse_xiaomi_service_message(&line).unwrap().unwrap();
    match message {
        XiaomiServiceMessage::Diagnostic(code) => assert_eq!(code, "physical_sync_timeout"),
        XiaomiServiceMessage::State(_)
        | XiaomiServiceMessage::Route(_)
        | XiaomiServiceMessage::Clipboard(_) => {
            panic!("expected a helper diagnostic")
        }
    }
}

#[test]
fn parses_authenticated_device_route_events() {
    let payload = serde_json::json!({
        "device_id": "1a2b3c4d",
        "connected": true,
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let line = format!("{XIAOMI_SERVICE_ROUTE_PREFIX}{encoded}");
    let message = parse_xiaomi_service_message(&line).unwrap().unwrap();
    match message {
        XiaomiServiceMessage::Route(event) => {
            assert_eq!(event.device_id, "1A2B3C4D");
            assert!(event.connected);
        }
        _ => panic!("expected a route event"),
    }
}

#[test]
fn rejects_helper_diagnostic_with_untrusted_text() {
    let line = format!("{XIAOMI_SERVICE_DIAGNOSTIC_PREFIX}contains space");
    assert!(parse_xiaomi_service_message(&line).is_err());
}

#[test]
fn deduplicates_the_same_realtime_publication_across_routes() {
    let now = Instant::now();
    let mut recent = VecDeque::new();
    assert!(register_xiaomi_clipboard_event(
        &mut recent,
        "phone-a",
        Sha256::digest(b"same clipboard").into(),
        now,
    ));
    assert!(!register_xiaomi_clipboard_event(
        &mut recent,
        "phone-a",
        Sha256::digest(b"same clipboard").into(),
        now + Duration::from_millis(200),
    ));
    assert!(register_xiaomi_clipboard_event(
        &mut recent,
        "phone-b",
        Sha256::digest(b"same clipboard").into(),
        now + Duration::from_millis(300),
    ));
    assert!(register_xiaomi_clipboard_event(
        &mut recent,
        "phone-a",
        Sha256::digest(b"same clipboard").into(),
        now + XIAOMI_EVENT_DEDUP_WINDOW + Duration::from_millis(1),
    ));
}

#[test]
fn pending_event_budget_drops_oldest_large_records() {
    let record = |content: String| ClipboardRecord {
        id: 0,
        content,
        mime_type: "text/plain".to_owned(),
        is_across_devices: false,
        source_device_id: None,
        source_device_name: None,
        source_device_type: None,
        created_at_ms: 0,
        is_favorite: false,
    };
    let mut events = VecDeque::from([
        PendingClipboardEvent {
            sequence: 1,
            record: record("a".repeat(5 * 1024 * 1024)),
        },
        PendingClipboardEvent {
            sequence: 2,
            record: record("b".repeat(2 * 1024 * 1024)),
        },
    ]);

    trim_pending_events(&mut events, 2 * 1024 * 1024);

    assert_eq!(events.len(), 1);
    assert_eq!(
        events
            .front()
            .map(|event| event.record.content.as_bytes()[0]),
        Some(b'b')
    );
}

#[test]
fn cursor_batch_is_replayable_and_reports_retention_gaps() {
    let event = |sequence: u64, content: &str| PendingClipboardEvent {
        sequence,
        record: ClipboardRecord {
            id: sequence as i64,
            content: content.to_owned(),
            mime_type: "text/plain".to_owned(),
            is_across_devices: false,
            source_device_id: None,
            source_device_name: None,
            source_device_type: None,
            created_at_ms: 0,
            is_favorite: false,
        },
    };
    let events = VecDeque::from([event(4, "four"), event(5, "five"), event(6, "six")]);

    let (first, cursor, gap) = pending_event_batch(&events, 4, 1);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].sequence, 5);
    assert_eq!(cursor, 5);
    assert!(!gap);

    let (replayed, replay_cursor, replay_gap) = pending_event_batch(&events, 4, 1);
    assert_eq!(replayed[0].sequence, 5);
    assert_eq!(replay_cursor, 5);
    assert!(!replay_gap);

    let (after_gap, _, gap) = pending_event_batch(&events, 1, 64);
    assert_eq!(after_gap.len(), 3);
    assert!(gap);
}

#[test]
fn local_clipboard_transport_uses_text_only_for_text_mime_types() {
    let record = |mime_type: &str| ClipboardRecord {
        id: 0,
        content: "/tmp/clipboard-content".to_owned(),
        mime_type: mime_type.to_owned(),
        is_across_devices: false,
        source_device_id: None,
        source_device_name: None,
        source_device_type: None,
        created_at_ms: 0,
        is_favorite: false,
    };

    assert!(!local_clipboard_record_uses_file_transport(&record(
        "text/plain"
    )));
    assert!(!local_clipboard_record_uses_file_transport(&record(
        "TEXT/HTML"
    )));
    assert!(local_clipboard_record_uses_file_transport(&record(
        "image/png"
    )));
    assert!(local_clipboard_record_uses_file_transport(&record(
        "application/pdf"
    )));
}

#[test]
fn rejects_untrusted_helper_state_syntax() {
    let line = format!("{XIAOMI_SERVICE_STATE_PREFIX}Connected;unexpected");
    assert!(parse_xiaomi_service_message(&line).is_err());
}

fn discovery_fixture(
    id: &str,
    name: &str,
    device_type: &str,
    ip: &str,
    observed_at_ms: i64,
) -> crate::continuity::discovery::mdns::DiscoveredXiaomiDevice {
    use crate::continuity::discovery::mdns::{
        ConnectionState, DiscoveredXiaomiDevice, DiscoveryProtocol, TrustState, LYRA_SERVICE,
    };
    DiscoveredXiaomiDevice {
        device_id: id.to_owned(),
        account_hash: Some([0x05, 0x06]),
        device_name: name.to_owned(),
        name_source: "app_data_tlv".to_owned(),
        device_type: device_type.to_owned(),
        model_name: String::new(),
        market_name: String::new(),
        ip_addresses: vec![ip.to_owned()],
        hostname: format!("{id}.local"),
        discovery_port: 5353,
        kcp_port: Some(49_321),
        kcp_endpoint_source: Some("app_data_wifi_lan1".to_owned()),
        service_type: LYRA_SERVICE.to_owned(),
        service_fullname: format!("{id}.{LYRA_SERVICE}"),
        protocol: DiscoveryProtocol::XiaomiLyraMdns,
        transport: "udp_mdns".to_owned(),
        medium_type: Some(256),
        wifi_channel: None,
        advertised_at_ms: None,
        observed_at_ms,
        app_data_len: None,
        app_data_sha256: None,
        trust_state: TrustState::Unknown,
        connection_state: ConnectionState::NotConnected,
        sync_capable: false,
    }
}

#[test]
fn discovery_hides_local_advertisements_and_deduplicates_remote_ids() {
    let devices = vec![
        discovery_fixture("LOCAL123", "Workstation", "xiaomi_pc", "192.0.2.1", 1),
        discovery_fixture("ALIAS999", "Workstation", "xiaomi_pc", "192.0.2.1", 2),
        discovery_fixture("PHONE01", "Phone", "xiaomi_phone", "192.0.2.2", 3),
        discovery_fixture("phone01", "Phone", "xiaomi_phone", "192.0.2.3", 4),
    ];
    let visible = filter_visible_discovered_devices(
        devices,
        Some("LOCAL123"),
        "Workstation",
        Some([0x05, 0x06]),
    );
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].device_id.to_ascii_uppercase(), "PHONE01");
    assert_eq!(
        visible[0].ip_addresses,
        vec!["192.0.2.2".to_owned(), "192.0.2.3".to_owned()]
    );
}

#[test]
fn discovery_hides_devices_without_a_matching_account_hash() {
    let mut same_account = discovery_fixture("PHONE01", "Phone", "xiaomi_phone", "192.0.2.2", 1);
    let mut other_account = discovery_fixture("PHONE02", "Other", "xiaomi_phone", "192.0.2.3", 2);
    other_account.account_hash = Some([0xDE, 0xAD]);
    same_account.account_hash = Some([0x05, 0x06]);

    let visible = filter_visible_discovered_devices(
        vec![same_account, other_account],
        Some("LOCAL123"),
        "Workstation",
        Some([0x05, 0x06]),
    );

    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].device_id, "PHONE01");
}
