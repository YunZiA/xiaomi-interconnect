//! Unit and integration tests for GATT long text retrieval and codecs.

use clipboard_sync_native::bluetooth::ble_clipboard_sync::{
    BleClipboardCoordinator, InboundBleClipboard,
};
use clipboard_sync_native::services::clipboard::topic_payload::{
    BaseMessage, ExtendMessage, MessageDataPayload, MimeCode, TopicMessage,
};
use clipboard_sync_native::continuity::channel_rpc::{
    decode_clipboard_response_text, encode_request_text_content, encode_request_thumbnail_info,
    unwrap_channel_packet, wrap_channel_packet, OutboundClipboardHistory,
};

#[test]
fn request_thumbnail_info_encodes_canonical_bytes() {
    let bytes = encode_request_thumbnail_info(123456789);
    assert!(!bytes.is_empty());

    // Wrap in channel packet and unwrap
    let packet = wrap_channel_packet(&bytes).expect("wrap packet");
    let unwrapped = unwrap_channel_packet(&packet).expect("unwrap packet");
    assert_eq!(unwrapped, &bytes);
}

#[test]
fn request_text_content_encodes_canonical_bytes() {
    let bytes = encode_request_text_content(7, 0, 0xEC);
    assert!(!bytes.is_empty());

    let packet = wrap_channel_packet(&bytes).expect("wrap packet");
    let unwrapped = unwrap_channel_packet(&packet).expect("unwrap packet");
    assert_eq!(unwrapped, &bytes);
}

#[test]
fn thumbnail_response_text_decoded_successfully() {
    // Build an outbound clipboard history that returns thumbnail response
    let history = OutboundClipboardHistory::new();
    let text = "This is a long text copied on Xiaomi HyperOS exceeding the short inline broadcast threshold!";
    history.record_text(1, text);

    let req = encode_request_thumbnail_info(0);
    let resp = history
        .handle_request(&req)
        .expect("handle request")
        .expect("some response");

    // Decode text from response
    let decoded = decode_clipboard_response_text(&resp).expect("decode response");
    assert!(decoded.is_some());
    let extracted = decoded.unwrap();
    assert!(extracted.starts_with("This is a long text copied"));
}

#[test]
fn topic_message_requires_thumbnail_fetch_logic() {
    // 1. Short inline text (<40 bytes, no advance channel)
    let inline_msg = TopicMessage {
        base: BaseMessage {
            sequence_id: 1,
            is_need_advance_channel: false,
            mime_codes: vec![MimeCode::Text],
        },
        extend: ExtendMessage::Single("Short text".as_bytes().to_vec()),
    };
    assert!(!inline_msg.requires_thumbnail_fetch());
    assert_eq!(inline_msg.get_text(), Some("Short text"));

    // 2. Long text with empty extendData (as emitted by HyperOS for >40 bytes)
    let long_msg_empty = TopicMessage {
        base: BaseMessage {
            sequence_id: 2,
            is_need_advance_channel: false,
            mime_codes: vec![MimeCode::Text],
        },
        extend: ExtendMessage::Empty,
    };
    assert!(long_msg_empty.requires_thumbnail_fetch());
    assert_eq!(long_msg_empty.get_text(), None);

    // 3. Long text with is_need_advance_channel = true
    let long_msg_adv = TopicMessage {
        base: BaseMessage {
            sequence_id: 3,
            is_need_advance_channel: true,
            mime_codes: vec![MimeCode::Text],
        },
        extend: ExtendMessage::Single("Preview snippet".as_bytes().to_vec()),
    };
    assert!(long_msg_adv.requires_thumbnail_fetch());
}

#[test]
fn coordinator_discriminates_inline_vs_gatt_pull() {
    let _coordinator = BleClipboardCoordinator::new();
    // Verify inline detection logic
    let inline_payload = MessageDataPayload {
        base_data: vec![0x02, 0xEC], // seq 1, no advance, text
        extend_data: b"Quick text".to_vec(),
    };
    let topic = TopicMessage::from_message_data(&inline_payload).expect("parse");
    assert!(!topic.requires_thumbnail_fetch());
    assert_eq!(topic.get_text(), Some("Quick text"));

    // Verify empty extend_data signals GATT pull
    let gatt_payload = MessageDataPayload {
        base_data: vec![0x04, 0xEC], // seq 2, text
        extend_data: vec![],
    };
    let gatt_topic = TopicMessage::from_message_data(&gatt_payload).expect("parse");
    assert!(gatt_topic.requires_thumbnail_fetch());
    assert_eq!(gatt_topic.get_text(), None);
}

#[test]
fn test_decrypt_live_fcc0_packet() {
    let key1: [u8; 32] = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg=",
    )
    .unwrap()
    .try_into()
    .unwrap();
    let key2: [u8; 32] = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=",
    )
    .unwrap()
    .try_into()
    .unwrap();

    let raw_a2 = hex::decode("00002702e5f5387a4d2a5883edbc657e69bc5e7e383d4e718d80c36d4b6470633840e7a34495a19ed1ad35ac").unwrap();
    let enc1 = clipboard_sync_native::continuity::wire::adv_crypto::AdvertisingEncryptor::new(&key1, 1);
    let pt1 = enc1.decrypt_fcc0_payload(&raw_a2);
    println!(
        "\nLive FCC0 Packet Decryption pt1: {:?}",
        pt1.as_ref().map(|b| hex::encode(b))
    );

    let enc2 = clipboard_sync_native::continuity::wire::adv_crypto::AdvertisingEncryptor::new(&key2, 1);
    let pt2 = enc2.decrypt_fcc0_payload(&raw_a2);
    println!(
        "Live FCC0 Packet Decryption pt2: {:?}",
        pt2.as_ref().map(|b| hex::encode(b))
    );

    if let Some(ref pt) = pt1.or(pt2) {
        let wrapped = if pt.first() == Some(&0) {
            pt.clone()
        } else {
            let mut w = Vec::with_capacity(pt.len() + 1);
            w.push(0x00);
            w.extend_from_slice(pt);
            w
        };
        let records =
            clipboard_sync_native::services::clipboard::message_center::decode_static_topic_message(
                &wrapped,
            );
        println!("Decoded topic records: {:?}", records);
        if let Ok(records) = records {
            for r in records {
                let p = clipboard_sync_native::services::clipboard::topic_payload::MessageDataPayload {
                    base_data: r.base_data,
                    extend_data: r.extend_data,
                };
                let t =
                    clipboard_sync_native::services::clipboard::topic_payload::TopicMessage::from_message_data(&p);
                println!("Parsed TopicMessage: {:?}", t);
                if let Ok(t) = t {
                    println!("get_text: {:?}", t.get_text());
                    println!(
                        "requires_thumbnail_fetch: {:?}",
                        t.requires_thumbnail_fetch()
                    );
                }
            }
        }
    }
}
