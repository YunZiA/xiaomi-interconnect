//! 在真实认证流上互拉剪贴板数据。历史和消费端均在内存中，不接触系统粘贴板。

use super::*;
use crate::continuity::channel_rpc::{
    ClipboardFetchTarget, ClipboardFileOffer, ClipboardTopicAction, HTML_MIME_CODE, TEXT_MIME_CODE,
};
use crate::host::device_profile::{Business, IdentityPlan};
use crate::services::clipboard::{
    channel_adapter::ClipboardFetchResult, history::OutboundClipboardHistory, topic_payload::MimeCode,
};
use std::{io::Cursor, sync::mpsc, time::Instant};

fn fetch(
    engine: &InterconnectEngine,
    adapter: &ClipboardChannelAdapter,
    source: ShortDeviceId,
    request: ClipboardFetchTarget,
) -> ClipboardFetchResult {
    let routes = engine.routing_handle().unwrap();
    let peer = routes.resolve_peer(&source.to_string()).unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let _lease = adapter.request_fetch(
        &routes,
        &peer,
        request,
        Box::new(move |result| tx.send(result).unwrap()),
    ).unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap()
}

pub(super) fn verify_contents(
    receiver: &InterconnectEngine,
    adapter: &ClipboardChannelAdapter,
    source: ShortDeviceId,
    history: &OutboundClipboardHistory,
) {
    for (mime, text) in [
        (TEXT_MIME_CODE, "跨端复制 📝".to_owned()),
        (TEXT_MIME_CODE, "示例长文本".repeat(3000)),
        (HTML_MIME_CODE, "<strong>带格式的示例</strong>".to_owned()),
    ] {
        let (sequence_id, _, _) = history.prepare_text_for_command(0, &text);
        let target = ClipboardFetchTarget::Text { sequence_id, item_id: 0, mime_code: mime as u8 };
        let ClipboardFetchResult::Text(got) = fetch(receiver, adapter, source, target) else {
            panic!("文本请求返回文件");
        };
        assert_eq!(got, text);
    }
    let mut data = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(16, 16).write_to(&mut data, image::ImageFormat::Png).unwrap();
    let bytes = data.into_inner();
    let (sequence_id, _, _) = history.prepare_file_for_command(
        0, MimeCode::Png, "image/png", "sample.png", bytes.clone(), Vec::new(),
    ).unwrap();
    let target = ClipboardFetchTarget::File(ClipboardFileOffer {
        sequence_id,
        file_name: "sample.png".into(),
        mime_type: "image/png".into(),
    });
    let ClipboardFetchResult::Files(files) = fetch(receiver, adapter, source, target) else {
        panic!("图片请求返回文本");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].mime_type, "image/png");
    assert_eq!(files[0].data, bytes);
}

#[test]
fn authenticated_clipboard_streams_text_html_and_png_both_ways_across_restart() {
    verify_both_directions(DeviceMode::MacBook);
}

#[test]
fn other_pc_clipboard_streams_text_html_and_png_both_ways_across_restart() {
    verify_both_directions(DeviceMode::OtherPc);
}

#[test]
fn other_pc_clipboard_publishes_inline_text_and_resolves_long_text_from_topic() {
    verify_clipboard_topics(false);
}

#[test]
fn secondary_other_pc_owns_clipboard_topics_and_streams_without_primary_ble() {
    verify_clipboard_topics(true);
}

fn verify_clipboard_topics(secondary: bool) {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let profile = fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let desktop_id = ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    if secondary {
        // 让两个 SDK 的代次号错开，副身份发布不能借用主身份的代次号。
        runtime.start_unified_service().unwrap();
        runtime.stop_unified_service();
        let mut plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::OtherPc);
        plan.assign(Business::Clipboard, DeviceMode::OtherPc);
        runtime.set_identity_plan(
            runtime.account_session_generation(), DeviceMode::XiaomiPc, Some(plan),
        ).unwrap();
    } else {
        runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    }
    let (phone, _, phone_id, adapter) = phone(&fixture);
    let (tx, rx) = mpsc::channel();
    crate::services::clipboard::topic_handler::register_native(&phone, true, Arc::new(move |route, action| {
        ensure!(route.peer.short_id == desktop_id && route.medium == MediumKind::Wlan);
        tx.send(action)?;
        Ok(())
    })).unwrap();
    runtime.start_unified_service().unwrap();
    phone.start().unwrap();
    let history = Arc::new(OutboundClipboardHistory::new());
    adapter.install_generation(history.clone(), phone.stop_token().unwrap());
    let engine = runtime.business_engine(Business::Clipboard).unwrap();
    let key = interconnect_core::sdk::TopicKey::Static(u32::from(
        crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID,
    ));
    assert!(engine.registry().is_enabled("universalClipboard"));
    assert!(engine.topics().is_enabled(&key));
    if secondary {
        assert!(!Arc::ptr_eq(&engine, &runtime.engine));
        assert!(!runtime.engine.registry().is_enabled("universalClipboard"));
        assert!(!runtime.engine.topics().is_enabled(&key));
        assert!(!runtime.ble_clipboard_enabled());
    }
    connect(&engine, &phone, phone_id);
    let wait = Duration::from_secs(10);
    let short = "内联示例";
    runtime.send_xiaomi_text(short).unwrap();
    assert!(matches!(rx.recv_timeout(wait).unwrap(),
        ClipboardTopicAction::InlineText { text, .. } if text == short));
    let long = "示例段落".repeat(3000);
    runtime.send_xiaomi_text(&long).unwrap();
    let ClipboardTopicAction::Fetch(request) = rx.recv_timeout(wait).unwrap() else {
        panic!("长文本应通过主题请求反向拉取");
    };
    assert!(matches!(fetch(&phone, &adapter, desktop_id, request),
        ClipboardFetchResult::Text(text) if text == long));
    if secondary {
        // 只让业务线程把收到的文本放入内存，测试期间不解锁，不写系统粘贴板。
        runtime.set_screen_locked(true);
        for (index, text) in [short, long.as_str()].into_iter().enumerate() {
            let topic = crate::services::clipboard::publication::prepare_text(history.as_ref(), text).unwrap();
            phone.publish_topic(desktop_id, topic.key, topic.base_data, topic.extend_data).unwrap();
            let deadline = Instant::now() + wait;
            while runtime.clipboard.pending_screen_lock_events.lock().len() != index + 1 {
                assert!(Instant::now() < deadline, "副身份未接收或反拉手机文本");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        runtime.set_clipboard_sync_enabled(false).unwrap();
        assert!(runtime.clipboard.pending_screen_lock_events.lock().is_empty());
        assert!(!engine.registry().is_enabled("universalClipboard"));
        assert!(!engine.topics().is_enabled(&key));
        runtime.set_clipboard_sync_enabled(true).unwrap();
        assert!(engine.registry().is_enabled("universalClipboard"));
        assert!(engine.topics().is_enabled(&key));
        assert!(!runtime.engine.registry().is_enabled("universalClipboard"));
        assert!(!runtime.engine.topics().is_enabled(&key));
    }
    adapter.clear_generation();
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

fn verify_both_directions(mode: DeviceMode) {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let profile = fixture.prepare(mode, ACCOUNT, mode.certificate_type());
    let runtime = fixture.open();
    runtime.set_device_mode(mode).unwrap();
    let desktop_id = ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap();
    let (phone, _, phone_id, adapter) = phone(&fixture);
    for phone_initiates in [false, true] {
        runtime.start_unified_service().unwrap();
        phone.start().unwrap();
        let phone_history = Arc::new(OutboundClipboardHistory::new());
        adapter.install_generation(phone_history.clone(), phone.stop_token().unwrap());
        let desktop_history = Arc::new(OutboundClipboardHistory::new());
        let desktop_adapter = &runtime.plugin_host.clipboard_stream;
        desktop_adapter.install_generation(desktop_history.clone(), runtime.engine.stop_token().unwrap());
        if phone_initiates {
            connect(&phone, &runtime.engine, desktop_id);
        } else {
            connect(&runtime.engine, &phone, phone_id);
        }
        if mode == DeviceMode::OtherPc {
            // 拨号方就绪和另一端同步可信元数据由不同的工作线程完成。
            let deadline = Instant::now() + Duration::from_secs(10);
            let meta = loop {
                if let Some(entry) = phone.snapshot().peer_metadata.into_iter()
                    .find(|entry| entry.peer.short_id == desktop_id && entry.medium == MediumKind::Wlan)
                {
                    break entry.metadata;
                }
                assert!(Instant::now() < deadline, "手机未收到类型 21 的可信元数据");
                std::thread::sleep(Duration::from_millis(20));
            };
            assert_eq!(meta.device_type, 21);
            assert!(meta.business_services.iter().any(|s|
                s.package_name == "com.milink.service" && s.service_name == "universalClipboard"));
        }
        verify_contents(&runtime.engine, desktop_adapter, phone_id, &phone_history);
        verify_contents(&phone, &adapter, desktop_id, &desktop_history);
        adapter.clear_generation();
        phone.stop().unwrap();
        runtime.stop_unified_service();
    }
    runtime.shutdown_daemon_runtime();
}
