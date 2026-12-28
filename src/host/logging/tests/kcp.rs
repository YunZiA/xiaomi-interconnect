//! 用真实 KCP 回环穿过 SDK 调用点、宿主白名单和诊断包校验，两个线程各用局部订阅器。

use super::*;
use interconnect_core::sdk::{
    protocol::{
        channel_rpc::{
            receive_file_stream_with_progress, wrap_file_stream_state, ChannelRpcClient,
            ChannelRpcServer, ChannelSocketConnection, CHANNEL_FILE_DATA_CHUNK_LEN,
        },
        kcp::XIAOMI_KCP_RECEIVE_WINDOW,
    },
    ChannelStreamCancelled, EncryptedChannelStream, TransferRateCoordinator,
};
use std::net::Ipv4Addr;

const WAIT: Duration = Duration::from_secs(3);

/// 由 SDK 完成端口和密钥协商。停顿测试保留另一端的连接，但不继续处理数据。
fn channel_pair() -> (ChannelSocketConnection, ChannelSocketConnection) {
    let client = ChannelRpcClient::new();
    let mut server = ChannelRpcServer::from_connection_private_data(
        &client.connection_private_data("fixture.logging", 2, 2),
    ).unwrap();
    let response = server.open_response().unwrap();
    let job = server.take_socket_job().unwrap();
    let peer = std::thread::spawn(move || job.accept().unwrap());
    let socket = client.connect_socket(Ipv4Addr::LOCALHOST.into(), &response).unwrap();
    (socket, peer.join().unwrap())
}

fn event<'a>(rows: &'a [Record], message: &str) -> &'a Record {
    let mut matches = rows.iter().filter(|row| row.message == message);
    let row = matches.next().unwrap_or_else(|| panic!("缺少事件 {message}: {rows:?}"));
    assert!(matches.next().is_none(), "同一条流重复上报 {message}");
    row
}

#[test]
fn encrypted_file_metrics_exclude_handshake_and_survive_diagnostic_export() {
    let (client, server) = channel_pair();
    let mut sender = client.session;
    let payload = vec![0x5a; CHANNEL_FILE_DATA_CHUNK_LEN + 321];
    let len = payload.len();
    let worker = std::thread::spawn(move || {
        let mut receiver = server.session;
        let mut stream = EncryptedChannelStream::new(&mut receiver, server.transport_key);
        assert_eq!(stream.receive_packet(WAIT).unwrap(), b"fixture-private");
        stream.send_control_packet(&wrap_file_stream_state(0, 2, 0xffff)).unwrap();
        let before = receiver.transport_stats();
        let coordinator = Arc::new(TransferRateCoordinator::default());
        coordinator.set_mirror_streaming(true);
        let window = coordinator.recommended_kcp_receive_window();
        let rows = capture(|| {
            let mut data = Vec::new();
            EncryptedChannelStream::new(&mut receiver, server.transport_key)
                .with_rate_coordinator(Some(coordinator.clone()))
                .receive_to_writer(0, len, &mut data, |done, total| {
                    coordinator.set_compatibility_airtime_cap((done > 0 && done < total).then_some(15));
                    true
                })
                .unwrap();
            assert_eq!(data, payload);
            assert_eq!(receiver.receive_window(), XIAOMI_KCP_RECEIVE_WINDOW);
            drop(receiver);
        });
        let session = event(&rows, "KCP 会话传输统计").metrics.kcp.as_ref().unwrap();
        let row = event(&rows, "KCP 文件流接收结束");
        assert_eq!(row.metrics.bytes, Some(len as u64));
        let recv = row.metrics.kcp.as_ref().unwrap();
        assert_eq!(recv.rcv_wnd, Some(u64::from(window)));
        assert_eq!(recv.quota_pct, Some(30));
        assert_eq!(recv.min_quota_pct, Some(15));
        assert_eq!(recv.kcp_session_id, session.kcp_session_id);
        assert!(recv.slot_wait_ms.is_none());
        assert_eq!(recv.received_udp_bytes.unwrap() + before.received_udp_bytes, session.received_udp_bytes.unwrap());
        assert!(recv.sent_ack.unwrap() > 0);
        assert!(recv.srtt_ms.is_none());
        rows
    });
    let mut stream = EncryptedChannelStream::new(&mut sender, client.transport_key);
    stream.send_control_packet(b"fixture-private").unwrap();
    let permit = stream.receive_packet(WAIT).unwrap();
    let before = sender.transport_stats();
    let mut rows = capture(|| {
        let mut data = std::io::repeat(0x5a).take(len as u64);
        EncryptedChannelStream::new(&mut sender, client.transport_key)
            .send_from_reader(&mut data, len, &permit, WAIT, |_, _| true)
            .unwrap();
        drop(sender);
    });
    let received = worker.join().unwrap();
    let session = event(&rows, "KCP 会话传输统计");
    assert_eq!(session.level, Level::Debug);
    let wire = session.metrics.kcp.as_ref().unwrap();
    let row = event(&rows, "KCP 文件流发送结束");
    assert_eq!(row.level, Level::Info);
    assert_eq!(row.metrics.bytes, Some(len as u64));
    assert!(row.metrics.elapsed_ms.is_some());
    assert!(row.metrics.code.is_none());
    let sent = row.metrics.kcp.as_ref().unwrap();
    assert_eq!(sent.sent_udp_bytes.unwrap() + before.sent_udp_bytes, wire.sent_udp_bytes.unwrap());
    assert_eq!(sent.sent_push.unwrap() + before.sent_push_segments, wire.sent_push.unwrap());
    assert!(sent.throughput_mb_s.unwrap() > 0.0);
    assert!(sent.srtt_ms.unwrap() > 0.0);
    assert!(sent.peak_watermark.unwrap() >= sent.watermark.unwrap());
    assert_eq!(sent.pending_send_segments, Some(0));
    assert!(sent.kcp_file_id.is_some());
    assert_eq!(sent.kcp_session_id, wire.kcp_session_id);
    assert!(wire.kcp_file_id.is_none());
    assert_eq!(sent.token_wait_ms, Some(0.0));
    assert!(sent.quota_pct.is_none());
    assert!(sent.effective_watermark.unwrap() <= sent.watermark.unwrap());
    assert_eq!(sent.window_shrinks.unwrap(), sent.burst_loss_shrinks.unwrap()
        + sent.loss_shrinks.unwrap() + sent.queue_shrinks.unwrap());
    let file_id = sent.kcp_file_id.unwrap();
    let sent_push = sent.sent_push.unwrap();
    rows.extend(received);
    let dir = tempfile::tempdir().unwrap();
    storage::append(dir.path(), "app.log", &rows, storage::LIMIT, true).unwrap();
    let path = export(dir.path(), dir.path(), &"fixture").unwrap();
    let json: serde_json::Value = serde_json::from_reader(GzDecoder::new(fs::File::open(path).unwrap())).unwrap();
    assert_eq!(json["totals"]["skipped"], 0);
    let exported = json["events"].as_array().unwrap().iter()
        .find(|record| record["message"] == "KCP 文件流发送结束").unwrap();
    assert_eq!(exported["metrics"]["kcp"]["sent_push"], sent_push);
    assert_eq!(exported["metrics"]["kcp"]["kcp_file_id"], file_id);
    assert!(exported["metrics"]["kcp"]["slot_wait_ms"].is_number());
    assert!(exported["metrics"]["kcp"]["window_shrinks"].is_number());
    assert!(exported["metrics"]["kcp"]["throughput_mb_s"].is_number());
    assert!(!json.to_string().contains("fixture-private"));
}

#[test]
fn cancelled_files_report_partial_progress_without_reusing_sender_samples() {
    let (mut socket, _peer) = channel_pair();
    let size = CHANNEL_FILE_DATA_CHUNK_LEN + 1;
    let rows = capture(|| {
        let error = EncryptedChannelStream::new(&mut socket.session, socket.transport_key).send_from_reader(
            &mut std::io::repeat(0x51).take(size as u64), size,
            &wrap_file_stream_state(0, 2, 0xffff), WAIT, |done, _| done == 0,
        ).unwrap_err();
        assert!(error.is::<ChannelStreamCancelled>());
        let error = receive_file_stream_with_progress(&mut socket.session, &socket.transport_key, 0, size, |_, _| false).unwrap_err();
        assert!(error.is::<ChannelStreamCancelled>());
    });
    let sent = event(&rows, "KCP 文件流发送结束");
    assert_eq!(sent.metrics.code, Some(Reason::Cancelled));
    assert_eq!(sent.metrics.bytes, Some(CHANNEL_FILE_DATA_CHUNK_LEN as u64));
    assert_eq!(sent.metrics.kcp.as_ref().unwrap().expected_bytes, Some(size as u64));
    let received = event(&rows, "KCP 文件流接收结束");
    assert_eq!(received.metrics.code, Some(Reason::Cancelled));
    assert_eq!(received.metrics.bytes, Some(0));
    let kcp = received.metrics.kcp.as_ref().unwrap();
    assert_eq!(kcp.throughput_mb_s, Some(0.0));
    assert_eq!(kcp.sent_udp_bytes, Some(0));
    assert!(kcp.retransmits.is_none());
    let previous = sent.metrics.kcp.as_ref().unwrap();
    assert_ne!(kcp.kcp_file_id, previous.kcp_file_id);
    assert_eq!(kcp.kcp_session_id, previous.kcp_session_id);
    assert!(kcp.token_wait_ms.is_none() && kcp.window_shrinks.is_none());
}

/// 对端不应答，直到订阅器收到首个真实采样再取消，不依赖固定睡眠猜测采样时刻。
fn stalled_file(outbound: bool, id: &str) -> Vec<Record> {
    let (mut socket, _peer) = channel_pair();
    let coordinator = Arc::new(TransferRateCoordinator::default());
    coordinator.set_compatibility_airtime_cap(Some(15));
    if outbound {
        // 预先耗尽共享桶，保证首块就需要真实等待。另一条接收流不应继承这段阻塞。
        coordinator.acquire_outbound_budget(64 * 1024 * 1024);
    }
    let (tx, rx) = mpsc::sync_channel(32);
    let layer = LogLayer { role: Role::App, tx, health: Arc::default() };
    let mut rows = Vec::new();
    tracing::subscriber::with_default(Registry::default().with(layer), || {
        tracing::info!(tid = %id, "测试单文件关联");
        with_transfer_link(id, || {
            let deadline = std::time::Instant::now() + WAIT;
            let active = |_, _| {
                rows.extend(rx.try_iter().flatten().map(|row| *row));
                !rows.iter().any(|row| row.message.ends_with("采样"))
                    && std::time::Instant::now() < deadline
            };
            let len = 2 * CHANNEL_FILE_DATA_CHUNK_LEN;
            let mut stream = EncryptedChannelStream::new(&mut socket.session, socket.transport_key)
                .with_rate_coordinator(Some(coordinator));
            let result = if outbound {
                stream.send_from_reader(
                    &mut std::io::repeat(0x5a).take(len as u64), len,
                    &wrap_file_stream_state(0, 2, 0xffff), WAIT, active,
                )
            } else {
                stream.receive_to_writer(0, len, &mut std::io::sink(), active)
            };
            assert!(result.unwrap_err().is::<ChannelStreamCancelled>());
        });
        tracing::debug!(kcp_file_id = 123_u64, "测试离开互传作用域");
    });
    rows.extend(rx.try_iter().flatten().map(|row| *row));
    rows
}

#[test]
fn concurrent_stalls_report_actual_waits_and_isolate_file_and_business_links() {
    let sender = std::thread::spawn(|| stalled_file(true, "fixture-private-send"));
    let receiver = stalled_file(false, "fixture-private-receive");
    let sender = sender.join().unwrap();
    let check = |rows: &[Record], sampling: &str, finished: &str| {
        let sample = event(rows, sampling);
        let end = event(rows, finished);
        let link = event(rows, "测试单文件关联").metrics.link.unwrap();
        assert_eq!(sample.level, Level::Debug);
        assert_eq!(sample.business(), "互传");
        assert_eq!(sample.metrics.link, Some(link));
        assert_eq!(end.metrics.link, Some(link));
        assert_eq!(end.metrics.code, Some(Reason::Cancelled));
        assert!(event(rows, "测试离开互传作用域").metrics.link.is_none());
        assert!(!serde_json::to_string(rows).unwrap().contains("fixture-private"));
        let interval = sample.metrics.kcp.as_ref().unwrap();
        let total = end.metrics.kcp.as_ref().unwrap();
        assert_eq!(interval.kcp_file_id, total.kcp_file_id);
        assert_eq!(interval.kcp_session_id, total.kcp_session_id);
        assert_eq!(interval.sample_bytes, sample.metrics.bytes);
        assert!(interval.sample_ms.unwrap() >= 1_000);
        assert_eq!(interval.stream_elapsed_ms, interval.sample_ms);
        assert_eq!(interval.quota_pct, Some(15));
        assert_eq!(total.min_quota_pct, Some(15));
        (link, interval.kcp_file_id.unwrap(), interval.kcp_session_id.unwrap())
    };
    let sent = check(&sender, "KCP 文件流发送采样", "KCP 文件流发送结束");
    let received = check(&receiver, "KCP 文件流接收采样", "KCP 文件流接收结束");
    assert_ne!(sent.0, received.0);
    assert_ne!(sent.1, received.1);
    assert_ne!(sent.2, received.2);
    let sample = event(&sender, "KCP 文件流发送采样").metrics.kcp.as_ref().unwrap();
    assert_eq!(sample.sample_bytes, Some(CHANNEL_FILE_DATA_CHUNK_LEN as u64));
    assert!(sample.throughput_mb_s.unwrap() > 0.0);
    assert!(sample.token_wait_ms.unwrap() > 0.0);
    assert!(sample.slot_wait_ms.unwrap() > 0.0);
    assert_eq!(sample.pacing_wait_ms, Some(0.0));
    let totals = event(&sender, "KCP 文件流发送结束").metrics.kcp.as_ref().unwrap();
    assert!(totals.slot_wait_ms.unwrap() >= sample.slot_wait_ms.unwrap());
    assert_eq!(totals.token_wait_ms, sample.token_wait_ms);
    let idle = event(&receiver, "KCP 文件流接收采样").metrics.kcp.as_ref().unwrap();
    assert_eq!(idle.sample_bytes, Some(0));
    assert_eq!(idle.throughput_mb_s, Some(0.0));
    assert_eq!(idle.rcv_wnd, Some(307));
    assert!(idle.slot_wait_ms.is_none() && idle.token_wait_ms.is_none());
}

#[test]
fn kcp_samples_reject_text_invalid_floats_and_unknown_export_keys() {
    let secret = "fixture-private";
    let rows = capture(|| {
        tracing::info!(
            sent_push = 120_u64, retransmits = 2_u32, srtt_ms = 1.25_f64,
            min_rtt_ms = -1.0, ack_gap_ms = f64::NAN, throughput_mb_s = f64::INFINITY,
            rmt_wnd = %secret, peer = secret, "KCP 指标脱敏测试"
        );
    });
    let mut row = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(row["metrics"]["kcp"], serde_json::json!({"sent_push": 120, "retransmits": 2, "srtt_ms": 1.25}));
    assert!(!row.to_string().contains(secret));
    row["metrics"]["kcp"]["peer"] = secret.into();
    assert!(Record::checked(&serde_json::to_vec(&row).unwrap()).is_none());
    row["metrics"].as_object_mut().unwrap().remove("kcp");
    assert!(Record::checked(&serde_json::to_vec(&row).unwrap()).unwrap().metrics.kcp.is_none());
}
