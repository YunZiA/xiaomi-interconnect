//! 两端使用独立的加密回环通道，模拟手机批量发送时复用包编号并省略文件长度。

use super::{inbound_stream_complete, serve_mishare_stream, FileTransferEngine};
use crate::services::file_transfer::protocol::*;
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        protocol::channel_rpc::{
            unwrap_packet_bytes, wrap_packet_bytes, wrap_packet_file_metadata_with_tag,
            ChannelRpcClient, ChannelRpcServer, ChannelSocketConnection,
        },
        EncryptedChannelStream,
    },
};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    net::Ipv4Addr,
    sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc},
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(4);

#[test]
fn interrupted_stream_is_not_complete() {
    assert!(inbound_stream_complete(4096, 4096));
    assert!(inbound_stream_complete(4096, 5000));
    assert!(inbound_stream_complete(0, 0));
    assert!(!inbound_stream_complete(4096, 1024));
    assert!(!inbound_stream_complete(701_939_162, 25_165_824));
}

fn exchange(
    stream: &mut EncryptedChannelStream<'_>,
    request: MiShareFileSendProtocol,
) -> MiShareFileSendProtocol {
    stream.send_control_packet(&wrap_packet_bytes(&request.encode_to_vec()).unwrap()).unwrap();
    let response = stream.receive_packet(WAIT).unwrap();
    MiShareFileSendProtocol::decode(unwrap_packet_bytes(&response).unwrap()).unwrap()
}

fn connect(engine: &Arc<FileTransferEngine>) -> (ChannelSocketConnection, StopToken, std::thread::JoinHandle<()>) {
    channel_pair(engine, false)
}

mod negotiated;

fn channel_pair(engine: &Arc<FileTransferEngine>, negotiated: bool) -> (ChannelSocketConnection, StopToken, std::thread::JoinHandle<()>) {
    let client = ChannelRpcClient::new();
    let mut server = ChannelRpcServer::from_connection_private_data(
        &client.connection_private_data("fixture.transfer", 2, 2),
    ).unwrap();
    let response = server.open_response().unwrap();
    let job = server.take_socket_job().unwrap();
    let stop = StopToken::default();
    let server_stop = stop.clone();
    let receiver = engine.clone();
    let worker = std::thread::spawn(move || {
        let mut socket = job.accept().unwrap();
        let stream = EncryptedChannelStream::new(&mut socket.session, socket.transport_key)
            .with_transport_liveness(server_stop, Arc::new(AtomicBool::new(true)));
        let _ = serve_mishare_stream(stream, socket.server_channel_id, receiver, None, negotiated);
    });
    let socket = client.connect_socket(Ipv4Addr::LOCALHOST.into(), &response).unwrap();
    (socket, stop, worker)
}

#[test]
fn batch_uses_approved_sizes_for_out_of_order_streams_and_keeps_distinct_history() {
    let root = std::env::temp_dir().join(format!("fixture-batch-{}", uuid::Uuid::new_v4()));
    let engine = Arc::new(FileTransferEngine::new(root.join("files"), &root));
    engine.set_inbound_enabled(true);
    engine.set_express_enabled(false);
    let prompts = Arc::new(AtomicUsize::new(0));
    let count = prompts.clone();
    engine.install_confirmation_handler(Arc::new(move |request| {
        assert!(!request.network_switch);
        count.fetch_add(1, Ordering::SeqCst);
        assert!(request.reply.unwrap().decide(true));
    }));
    let (mut socket, stop, worker) = connect(&engine);
    let mut stream = EncryptedChannelStream::new(&mut socket.session, socket.transport_key);
    let files = [("a.bin", "a", vec![0x11; 321]), ("b.bin", "b", vec![0x22; 90001])];
    let request = MiShareFileSendRequest {
        job_id: "fixture-batch".into(),
        request_id: 1,
        file_info: files.iter().map(|(name, tag, bytes)| MiShareFileInfo {
            id: (*tag).into(),
            name: (*name).into(),
            size: bytes.len() as i64,
            hash: hex::encode(Sha256::digest(bytes)),
            ..Default::default()
        }).collect(),
        ..Default::default()
    };
    let response = exchange(&mut stream, MiShareFileSendProtocol {
        tag: MISHARE_TAG_FILE_SEND_REQUEST, version: 1, body: request.encode_to_vec(),
    });
    assert_eq!(response.tag, MISHARE_TAG_FILE_SEND_RESPONSE);
    assert_eq!(MiShareFileSendRequestResponse::decode(response.body.as_slice()).unwrap().reject_reason, 0);
    for (name, tag, bytes) in files.iter().rev() {
        // SDK 的发送端只构建正长度。用明确的占位值定位长度字段，模拟两种未知长度哨兵。
        let marker = 0x12345678u64;
        let mut packet = wrap_packet_file_metadata_with_tag(marker as usize, "", name, tag).unwrap();
        let size = packet.windows(8).position(|window| window == marker.to_be_bytes()).unwrap();
        packet[size..size + 8].copy_from_slice(&if *tag == "a" { u64::MAX } else { 0 }.to_be_bytes());
        stream.send_control_packet(&packet).unwrap();
        let allow = stream.receive_packet(WAIT).unwrap();
        let sent = stream.send_from_reader(&mut bytes.as_slice(), bytes.len(), &allow, WAIT, |_, _| true).unwrap();
        assert_eq!(sent, bytes.len());
    }
    let complete = MiShareFileSendComplete { request_id: 1, job_id: request.job_id };
    let response = exchange(&mut stream, MiShareFileSendProtocol {
        tag: MISHARE_TAG_FILE_SEND_COMPLETE, version: 1, body: complete.encode_to_vec(),
    });
    assert_eq!(response.tag, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE);
    stop.request_stop();
    worker.join().unwrap();
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    let history = engine.list_transfers();
    assert_eq!(history.len(), files.len());
    for (name, _, bytes) in files {
        assert_eq!(std::fs::read(engine.download_dir().join(name)).unwrap(), bytes);
        let entry = history.iter().find(|entry| entry.file_name == name).unwrap();
        assert!(entry.is_complete && !entry.failed);
        assert_eq!(entry.transferred_bytes, bytes.len() as i64);
        assert_eq!(std::path::Path::new(&entry.local_path), engine.download_dir().join(name));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn native_retry_with_same_wire_id_survives_cancellation_and_a_bad_digest() {
    use crate::services::file_transfer::engine::TransferPhase;
    enum Attempt { LocalCancel, RemoteCancel, BadDigest, Success }
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(FileTransferEngine::new(root.path().join("files"), root.path()));
    engine.set_inbound_enabled(true);
    engine.set_express_enabled(false);
    engine.install_confirmation_handler(Arc::new(|request| {
        assert!(request.reply.unwrap().decide(true));
    }));
    let name = "retry.bin";
    let request = MiShareFileSendRequest {
        job_id: "fixture-retry".into(),
        request_id: 1,
        file_info: vec![MiShareFileInfo {
            id: "1".into(), name: name.into(), size: 3,
            hash: hex::encode(Sha256::digest(b"abc")), ..Default::default()
        }],
        ..Default::default()
    };
    let mut keys = std::collections::HashSet::new();
    for attempt in [Attempt::LocalCancel, Attempt::RemoteCancel, Attempt::BadDigest, Attempt::Success] {
        let (mut socket, stop, worker) = connect(&engine);
        let mut stream = EncryptedChannelStream::new(&mut socket.session, socket.transport_key);
        let response = exchange(&mut stream, MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST, version: 1, body: request.encode_to_vec(),
        });
        let accepted = MiShareFileSendRequestResponse::decode(response.body.as_slice()).unwrap();
        assert_eq!(accepted.task_id, request.job_id);
        assert_eq!(accepted.reject_reason, 0);
        let mut entries = engine.list_transfers().into_iter().filter(|entry| !entry.is_complete && !entry.failed);
        let id = entries.next().unwrap().transfer_id;
        assert!(entries.next().is_none() && keys.insert(id.clone()));
        let phase = match attempt {
            Attempt::LocalCancel => {
                engine.request_cancel(&id);
                let data = stream.receive_packet(WAIT).unwrap();
                let reply = MiShareFileSendProtocol::decode(unwrap_packet_bytes(&data).unwrap()).unwrap();
                assert_eq!(reply.tag, MISHARE_TAG_FILE_SEND_CANCEL);
                let cancel = MiShareFileSendCancel::decode(reply.body.as_slice()).unwrap();
                assert_eq!(cancel.task_id, request.job_id);
                TransferPhase::Cancelled
            }
            Attempt::RemoteCancel => {
                let cancel = MiShareFileSendProtocol::decode(encode_mishare_cancel_frame(&request.job_id).as_slice()).unwrap();
                let response = exchange(&mut stream, cancel);
                assert_eq!(response.tag, MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE);
                TransferPhase::Failed
            }
            Attempt::BadDigest | Attempt::Success => {
                let packet = wrap_packet_file_metadata_with_tag(3, "", name, "1").unwrap();
                stream.send_control_packet(&packet).unwrap();
                let allow = stream.receive_packet(WAIT).unwrap();
                let bad = matches!(attempt, Attempt::BadDigest);
                let bytes = if bad { b"abd" } else { b"abc" };
                let sent = stream.send_from_reader(&mut bytes.as_slice(), 3, &allow, WAIT, |_, _| true);
                if bad {
                    let err = sent.unwrap_err();
                    assert!(err.to_string().contains("state=4"), "{err:#}");
                    TransferPhase::Failed
                } else {
                    assert_eq!(sent.unwrap(), 3);
                    let complete = MiShareFileSendComplete { request_id: 1, job_id: request.job_id.clone() };
                    let response = exchange(&mut stream, MiShareFileSendProtocol {
                        tag: MISHARE_TAG_FILE_SEND_COMPLETE, version: 1, body: complete.encode_to_vec(),
                    });
                    assert_eq!(response.tag, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE);
                    TransferPhase::Completed
                }
            }
        };
        stop.request_stop();
        worker.join().unwrap();
        assert_eq!(engine.get_progress(&id).unwrap().phase, phase);
        let files = std::fs::read_dir(engine.download_dir()).unwrap().count();
        assert_eq!(files, usize::from(phase == TransferPhase::Completed));
    }
    assert_eq!(engine.list_transfers().len(), 4);
    assert_eq!(std::fs::read(engine.download_dir().join(name)).unwrap(), b"abc");
}

#[test]
fn serve_mishare_stream_attaches_engine_rate_coordinator_automatically() {
    let dir = std::env::temp_dir().join(format!("mishare-kcp-rate-coord-{}", uuid::Uuid::new_v4()));
    let engine = Arc::new(FileTransferEngine::new(&dir, &dir));
    let coordinator = Arc::new(interconnect_core::sdk::TransferRateCoordinator::default());
    coordinator.set_mirror_streaming(true);
    engine.set_rate_coordinator(coordinator);

    let client = ChannelRpcClient::new();
    let private = client.connection_private_data("fixture.mishare", 1, 2);
    let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
    let open = server.open_response().unwrap();
    let job = server.take_socket_job().unwrap();
    let stop = StopToken::default();

    let server_engine = engine.clone();
    let server_stop = stop.clone();
    let worker = std::thread::spawn(move || {
        let mut conn = job.accept().unwrap();
        let stream = EncryptedChannelStream::new(&mut conn.session, conn.transport_key)
            .with_transport_liveness(server_stop, Arc::new(AtomicBool::new(true)));
        assert!(stream.rate_coordinator().is_none());
        // 触发 serve_mishare_stream 入口自动绑定速率协调器；随后立即停止以免阻塞等待对端帧。
        server_engine.set_inbound_enabled(true);
        let _ = serve_mishare_stream(stream, conn.server_channel_id, server_engine, None, false);
    });

    let _client_conn = client.connect_socket("127.0.0.1".parse().unwrap(), &open).unwrap();
    assert!(engine.rate_coordinator().is_some());
    stop.request_stop();
    worker.join().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
