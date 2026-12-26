//! 在真实认证流上互拉剪贴板数据。历史和消费端均在内存中，不接触系统粘贴板。

use super::*;
use crate::continuity::channel_rpc::{
    ClipboardFetchTarget, ClipboardFileOffer, HTML_MIME_CODE, TEXT_MIME_CODE,
};
use crate::services::clipboard::{
    channel_adapter::ClipboardFetchResult, history::OutboundClipboardHistory, topic_payload::MimeCode,
};
use std::{io::Cursor, sync::mpsc};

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
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let profile = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    let mac_id = ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap();
    let (phone, _, phone_id, adapter) = phone(&fixture);
    for phone_initiates in [false, true] {
        runtime.start_unified_service().unwrap();
        phone.start().unwrap();
        let phone_history = Arc::new(OutboundClipboardHistory::new());
        adapter.install_generation(phone_history.clone(), phone.stop_token().unwrap());
        let mac_history = Arc::new(OutboundClipboardHistory::new());
        let mac_adapter = &runtime.plugin_host.clipboard_stream;
        mac_adapter.install_generation(mac_history.clone(), runtime.engine.stop_token().unwrap());
        if phone_initiates {
            connect(&phone, &runtime.engine, mac_id);
        } else {
            connect(&runtime.engine, &phone, phone_id);
        }
        verify_contents(&runtime.engine, mac_adapter, phone_id, &phone_history);
        verify_contents(&phone, &adapter, mac_id, &mac_history);
        adapter.clear_generation();
        phone.stop().unwrap();
        runtime.stop_unified_service();
    }
    runtime.shutdown_daemon_runtime();
}
