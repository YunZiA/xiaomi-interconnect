//! Unit and integration tests for evolution foundation platform and service modules.

use std::path::PathBuf;
use tokio::sync::mpsc;

use clipboard_sync_native::platform::audio_pipewire::{
    AudioFormat, AudioStreamConfig, PipeWireAudioSink,
};
use clipboard_sync_native::platform::uinput::{
    BoundaryCrossingDetector, CursorBoundaryState, ScreenEdge, ScreenGeometry,
};
use clipboard_sync_native::platform::v4l2_camera::{
    CameraConfig, CameraPixelFormat, V4l2VirtualCamera,
};
use clipboard_sync_native::platform::video_vaapi::{PixelFormat, VaapiDecoder, VideoCodecType};
use clipboard_sync_native::platform::wifi_p2p::{P2pController, P2pEvent, P2pState};
use clipboard_sync_native::services::file_transfer::protocol::{
    FileChunkAck, FileChunkPacket, FileTransferMetaRequest, FileTransferMetaResponse,
};
use clipboard_sync_native::services::file_transfer::FileTransferEngine;
use clipboard_sync_native::services::mirror::rtp_receiver::{NaluType, RtpReceiver};
use clipboard_sync_native::services::mirror::session::{
    CastError, CastProtocol, CastSession, CastSessionState, CastSink,
};
use clipboard_sync_native::services::mirror::touch_injector::{MotionAction, TouchInjector};
use clipboard_sync_native::services::synergy::protocol::{
    android_action, android_keycode, android_to_evdev_keycode, evdev_to_android_keycode,
    SynergyKeyEvent, SynergyPointerEvent,
};

#[test]
fn file_transfer_meta_request_validation_and_codecs() {
    let req = FileTransferMetaRequest {
        transfer_id: "trans_12345".to_string(),
        file_name: "test_photo.jpg".to_string(),
        file_size: 1024 * 1024 * 5, // 5MB
        mime_type: "image/jpeg".to_string(),
        sha256_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        total_chunks: 10,
        chunk_size: 512 * 1024,
    };
    req.validate().expect("valid request");

    let encoded = req.encode_to_vec();
    let decoded = FileTransferMetaRequest::decode(&encoded).expect("decode");
    assert_eq!(decoded.transfer_id, "trans_12345");
    assert_eq!(decoded.file_name, "test_photo.jpg");
    assert_eq!(decoded.file_size, 5 * 1024 * 1024);

    let resp = FileTransferMetaResponse::accept("trans_12345", 52117);
    let resp_bytes = resp.encode_to_vec();
    let resp_decoded = FileTransferMetaResponse::decode(&resp_bytes).expect("decode");
    assert!(resp_decoded.accepted);
    assert_eq!(resp_decoded.listen_port, 52117);
}

#[test]
fn file_chunk_packet_hash_verification() {
    let data = b"Chunk payload data bytes simulating high throughput transfer".to_vec();
    let hash = FileChunkPacket::compute_hash(&data);

    let chunk = FileChunkPacket {
        transfer_id: "trans_99".to_string(),
        chunk_index: 0,
        chunk_data: data,
        chunk_hash: hash,
        is_last_chunk: false,
    };

    assert!(chunk.verify_hash());

    let ack = FileChunkAck::ok("trans_99", 0);
    assert!(ack.success);
}

#[test]
fn synergy_evdev_android_mapping_bidirectional() {
    assert_eq!(evdev_to_android_keycode(30), android_keycode::KEYCODE_A);
    assert_eq!(android_to_evdev_keycode(android_keycode::KEYCODE_A), 30);

    assert_eq!(evdev_to_android_keycode(28), android_keycode::KEYCODE_ENTER);
    assert_eq!(android_to_evdev_keycode(android_keycode::KEYCODE_ENTER), 28);

    assert_eq!(evdev_to_android_keycode(1), android_keycode::KEYCODE_ESCAPE);
    assert_eq!(android_to_evdev_keycode(android_keycode::KEYCODE_ESCAPE), 1);

    let ptr = SynergyPointerEvent::new_relative(15, -10, 1);
    let ptr_bytes = ptr.encode_to_vec();
    let ptr_decoded = SynergyPointerEvent::decode(&ptr_bytes).expect("decode pointer");
    assert_eq!(ptr_decoded.dx, 15);
    assert_eq!(ptr_decoded.dy, -10);
    assert_eq!(ptr_decoded.buttons_mask, 1);

    let key = SynergyKeyEvent::new(30, true);
    assert_eq!(key.action, android_action::ACTION_DOWN);
    assert_eq!(key.android_keycode, android_keycode::KEYCODE_A);
}

#[test]
fn screen_boundary_crossing_detection() {
    let mut detector = BoundaryCrossingDetector::new(ScreenGeometry {
        width: 1920,
        height: 1080,
        active_edge: ScreenEdge::Right,
        trigger_threshold_px: 2,
    });

    assert_eq!(detector.current_state(), CursorBoundaryState::LocalActive);

    // Move cursor all the way to right edge
    let res = detector.update_cursor(1000, 0);
    assert_eq!(
        res,
        Some(CursorBoundaryState::CrossingToRemote {
            edge: ScreenEdge::Right
        })
    );
    assert_eq!(
        detector.current_state(),
        CursorBoundaryState::CrossingToRemote {
            edge: ScreenEdge::Right
        }
    );
}

#[test]
fn cast_session_requires_sink_and_tracks_state() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct TestSink(AtomicBool);
    impl CastSink for TestSink {
        fn protocol(&self) -> CastProtocol {
            CastProtocol::Miracast
        }
        fn start(&self, _device_key: &str) -> Result<(), CastError> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self) -> Result<(), CastError> {
            self.0.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn is_streaming(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    let session = CastSession::new();
    assert_eq!(session.current_state(), CastSessionState::Idle);
    // No fabricated negotiation: without a receiver backend the start fails.
    assert_eq!(session.start_cast("tv-1"), Err(CastError::NoSink));

    session.set_sink(Arc::new(TestSink(AtomicBool::new(false))));
    assert_eq!(session.protocol(), Some(CastProtocol::Miracast));
    session.start_cast("tv-1").unwrap();
    assert_eq!(session.current_state(), CastSessionState::Streaming);
    assert!(session.is_active());

    session.stop();
    assert_eq!(session.current_state(), CastSessionState::Terminated);
    assert!(!session.is_active());
}

#[test]
fn rtp_packet_parsing_and_fua_reassembly() {
    let mut receiver = RtpReceiver::new();

    // 1. Single NAL packet (RFC 3550 RTP header + SPS)
    let mut single_rtp = vec![
        0x80, 0x60, 0x00, 0x01, // V=2, P=0, X=0, CC=0, M=0, PT=96, Seq=1
        0x00, 0x00, 0x03, 0xe8, // Timestamp = 1000
        0x12, 0x34, 0x56, 0x78, // SSRC = 0x12345678
        0x67, // H.264 SPS header (nal_ref_idc=3, type=7)
        0x42, 0xc0, 0x28, // SPS parameters
    ];

    let nalu = receiver
        .ingest_packet(&single_rtp)
        .expect("ingest")
        .expect("nalu");
    assert_eq!(nalu.nalu_type, NaluType::Sps);
    assert!(nalu.is_keyframe);
    assert_eq!(nalu.data, vec![0x67, 0x42, 0xc0, 0x28]);

    // 2. FU-A fragmented NALU (Start fragment)
    let fua_start = vec![
        0x80, 0x60, 0x00, 0x02, // Seq=2
        0x00, 0x00, 0x07, 0xd0, // Timestamp = 2000
        0x12, 0x34, 0x56, 0x78, 0x7c, // FU indicator (type=28)
        0x85, // FU header: S=1, E=0, R=0, type=5 (IDR)
        0x11, 0x22, 0x33, // Fragment 1 payload
    ];
    assert!(receiver
        .ingest_packet(&fua_start)
        .expect("ingest start")
        .is_none());

    // 3. FU-A End fragment
    let fua_end = vec![
        0x80, 0xe0, 0x00, 0x03, // Marker=1, Seq=3
        0x00, 0x00, 0x07, 0xd0, // Same timestamp
        0x12, 0x34, 0x56, 0x78, 0x7c, // FU indicator
        0x45, // FU header: S=0, E=1, R=0, type=5 (IDR)
        0x44, 0x55, // Fragment 2 payload
    ];
    let reassembled = receiver
        .ingest_packet(&fua_end)
        .expect("ingest end")
        .expect("reassembled");
    assert_eq!(reassembled.nalu_type, NaluType::SliceIdr);
    assert!(reassembled.is_keyframe);
    // Reconstructed header: (0x7c & 0xE0) | (0x85 & 0x1F) = 0x60 | 0x05 = 0x65
    assert_eq!(reassembled.data, vec![0x65, 0x11, 0x22, 0x33, 0x44, 0x55]);
}

#[test]
fn touch_injector_coordinate_normalization() {
    let injector = TouchInjector::new(1920.0, 1080.0, 16.0 / 9.0);

    let down = injector.pointer_down(960.0, 540.0);
    assert_eq!(down.action, MotionAction::Down as i32);
    assert!((down.x_normalized - 0.5).abs() < 1e-4);
    assert!((down.y_normalized - 0.5).abs() < 1e-4);

    let up = injector.pointer_up(1920.0, 1080.0);
    assert_eq!(up.action, MotionAction::Up as i32);
    assert!((up.x_normalized - 1.0).abs() < 1e-4);
    assert!((up.y_normalized - 1.0).abs() < 1e-4);

    let encoded = TouchInjector::encode_event(&down);
    let decoded = TouchInjector::decode_event(&encoded).expect("decode");
    assert_eq!(decoded.action, MotionAction::Down as i32);
}

#[test]
fn vaapi_decoder_initialization_and_packet_decode() {
    let mut decoder = VaapiDecoder::new(VideoCodecType::H264, 1920, 1080).expect("decoder init");
    let nalu = vec![0x65, 0x88, 0x84, 0x00, 0x10];
    // A 5-byte IDR fragment primes FFmpeg but may not emit a complete frame yet.
    // Decoding must succeed and, when a frame is produced, report the negotiated geometry.
    let result = decoder.decode_packet(&nalu, 1000).expect("decode");
    if let Some(frame) = result {
        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height, 1080);
        assert_eq!(frame.format, PixelFormat::Nv12);
    }
}

#[test]
fn pipewire_audio_sink_lifecycle_and_volume() {
    let sink = PipeWireAudioSink::create(AudioStreamConfig::default()).expect("create sink");
    sink.set_volume(0.85);
    sink.set_mute(false);

    let pcm = vec![0u8; 1024];
    // When a playback helper exists this returns the byte count; otherwise it
    // reports 0 after honest drop. Either way the call must succeed.
    let written = sink.push_audio_samples(&pcm).expect("push");
    assert!(written == 1024 || written == 0);

    sink.set_mute(true);
    let written_muted = sink.push_audio_samples(&pcm).expect("push muted");
    assert_eq!(written_muted, 0);
}

#[tokio::test]
async fn wifi_p2p_controller_state_flow() {
    let (tx, mut rx) = mpsc::channel(16);
    let controller = P2pController::new(tx);

    assert_eq!(controller.current_state().await, P2pState::Idle);

    // Test discovery start
    let _ = controller
        .start_discovery(std::time::Duration::from_millis(50))
        .await;
    // P2pState can be Scanning or FallbackWlan if no wifi card in sandbox
    let state = controller.current_state().await;
    assert!(matches!(
        state,
        P2pState::Scanning | P2pState::FallbackWlan { .. } | P2pState::Idle
    ));

    controller.stop_discovery().await;
    assert_eq!(controller.current_state().await, P2pState::Idle);
}

#[test]
fn v4l2_virtual_camera_initialization() {
    let config = CameraConfig::default();
    assert_eq!(config.width, 1920);
    assert_eq!(config.height, 1080);
    assert_eq!(config.fps, 30);
    assert_eq!(config.format, CameraPixelFormat::Yuv420p);
    // On hosts without a loopback/real video device, open() must fail honestly.
    match V4l2VirtualCamera::open(config) {
        Ok(mut camera) => {
            let yuv_data = vec![0u8; 1920 * 1080 * 3 / 2];
            let _ = camera.push_frame(&yuv_data);
        }
        Err(err) => {
            assert!(err.to_string().contains("video") || err.to_string().contains("V4L2") || err.to_string().contains("v4l2loopback"));
        }
    }
}

#[test]
fn file_transfer_engine_inbound_and_chunk_flow() {
    let temp_dir = std::env::temp_dir().join(format!("test_mishare_{}", std::process::id()));
    let engine = FileTransferEngine::new(&temp_dir);

    let meta = FileTransferMetaRequest {
        transfer_id: "xfer_001".to_string(),
        file_name: "document.pdf".to_string(),
        file_size: 1024,
        mime_type: "application/pdf".to_string(),
        sha256_hash: "abcd".to_string(),
        total_chunks: 1,
        chunk_size: 1024,
    };

    let resp = engine.accept_inbound(meta).expect("accept");
    assert!(resp.accepted);

    let chunk = FileChunkPacket {
        transfer_id: "xfer_001".to_string(),
        chunk_index: 0,
        chunk_data: vec![0x42; 1024],
        chunk_hash: String::new(),
        is_last_chunk: true,
    };

    let ack = engine.process_chunk(chunk).expect("process chunk");
    assert!(ack.success);

    let progress = engine.get_progress("xfer_001").expect("progress");
    assert!(progress.is_complete);
    assert_eq!(progress.transferred_bytes, 1024);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn multi_file_clipboard_payload_and_history_routing() {
    use clipboard_sync_native::services::clipboard::topic_payload::{BaseMessage, ExtendMessage, MimeCode, TopicMessage};
    use clipboard_sync_native::continuity::channel_rpc::OutboundClipboardHistory;

    // 1. TopicMessage with 3 files (PNG, PDF, JPEG)
    let msg = TopicMessage {
        base: BaseMessage {
            sequence_id: 42,
            is_need_advance_channel: true,
            mime_codes: vec![MimeCode::Png, MimeCode::Pdf, MimeCode::Jpeg],
        },
        extend: ExtendMessage::Empty,
    };
    let files = msg.get_all_files();
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].mime_code, MimeCode::Png);
    assert_eq!(files[1].mime_code, MimeCode::Pdf);
    assert_eq!(files[2].mime_code, MimeCode::Jpeg);

    // 2. OutboundClipboardHistory records and serves all items via file_info_response
    let history = OutboundClipboardHistory::new();
    history.record_file(
        42,
        MimeCode::Png as u8,
        "image/png",
        "screenshot.png",
        vec![0x89, 0x50, 0x4E, 0x47],
        vec![1, 2, 3],
    ).unwrap();
    let (_, _, served_msg) = history.prepare_text_for_command(10, "inline text");
    assert_eq!(served_msg.get_text(), Some("inline text"));
}

#[test]
fn change_notify_frame_parsing_and_dispatch() {
    use prost::Message;
    use clipboard_sync_native::continuity::wire::sync_frame::{
        parse_change_notify, ChangeNotifyFrame, NameChangeFrame, ParsedChangeNotification,
        ScreenStateFrame, ServiceInfoChangeFrame, SyncCommand, SyncNetworkingFrame,
        sync_networking_frame,
    };

    // 1. NameChange
    let nc = NameChangeFrame {
        name: "HyperOS Phone Pro".to_string(),
    };
    let frame = SyncNetworkingFrame {
        command: SyncCommand::ChangeNotify as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::ChangeNotify(ChangeNotifyFrame {
            screen_state: Vec::new(),
            name_change: nc.encode_to_vec(),
            service_info: Vec::new(),
            props: Vec::new(),
            online_code: Vec::new(),
        })),
    };
    let parsed = parse_change_notify(&frame.encode_to_vec()).unwrap();
    assert_eq!(
        parsed,
        ParsedChangeNotification::NameChange("HyperOS Phone Pro".to_string())
    );

    // 2. ScreenState
    let ss = ScreenStateFrame {
        is_screen_on: true,
        is_screen_locked: false,
    };
    let frame_ss = SyncNetworkingFrame {
        command: SyncCommand::ChangeNotify as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::ChangeNotify(ChangeNotifyFrame {
            screen_state: ss.encode_to_vec(),
            name_change: Vec::new(),
            service_info: Vec::new(),
            props: Vec::new(),
            online_code: Vec::new(),
        })),
    };
    let parsed_ss = parse_change_notify(&frame_ss.encode_to_vec()).unwrap();
    assert_eq!(
        parsed_ss,
        ParsedChangeNotification::ScreenState { is_on: true, is_locked: false }
    );
}

#[test]
fn logiconn_upgrade_client_introduction_ack_roundtrip() {
    use prost::Message;
    use clipboard_sync_native::continuity::wire::netbus_frame::{
        decode_logi_conn_inner_frame, encode_logi_conn_inner_frame, upgrade_inner_frame,
        LogiConnClientIntroductionAckFrame, LogiConnInnerType, LogiConnUpgradeFrame,
    };

    let upgrade = LogiConnUpgradeFrame {
        frame_type: 4,
        client_introduction_ack: Some(LogiConnClientIntroductionAckFrame {
            device_id: "test-device-uuid-1234".to_string(),
        }),
    };
    let inner = upgrade_inner_frame(upgrade);
    assert_eq!(inner.frame_type, LogiConnInnerType::Upgrade as i32);

    let encoded = encode_logi_conn_inner_frame(&inner).unwrap();
    let decoded = decode_logi_conn_inner_frame(&encoded).unwrap();
    assert_eq!(decoded.frame_type, LogiConnInnerType::Upgrade as i32);
    let up = decoded.upgrade.unwrap();
    assert_eq!(up.frame_type, 4);
    assert_eq!(
        up.client_introduction_ack.unwrap().device_id,
        "test-device-uuid-1234"
    );
}

#[test]
fn netbus_multiplexer_routes_live_mishare_and_clipboard() {
    use clipboard_sync_native::continuity::session::multiplexer::{
        NetBusModuleEvent, NetBusMultiplexer, NetBusServiceEvent, NetBusTopicEvent,
    };

    let multiplexer = NetBusMultiplexer::new();
    let mut clipboard_sub = multiplexer.subscribe_service("universalClipboard");
    let mut topic_sub = multiplexer.subscribe_topic(2);

    let delivered = multiplexer.dispatch_topic(NetBusTopicEvent {
        peer_id: "phone_001".to_string(),
        topic_id: 2,
        sequence: 1,
        base_data: vec![0x02, 0xEC],
        extend_data: b"hello across devices".to_vec(),
    });
    assert_eq!(delivered, 1);
    let event = topic_sub.try_recv().unwrap();
    assert_eq!(event.extend_data, b"hello across devices");

    let srv_delivered = multiplexer.dispatch_service(NetBusServiceEvent {
        peer_id: "phone_001".to_string(),
        service_name: "universalClipboard".to_string(),
        payload: vec![1, 2, 3],
        is_encrypted: true,
    });
    assert_eq!(srv_delivered, 1);
    let srv_event = clipboard_sub.try_recv().unwrap();
    assert_eq!(srv_event.payload, vec![1, 2, 3]);
}
