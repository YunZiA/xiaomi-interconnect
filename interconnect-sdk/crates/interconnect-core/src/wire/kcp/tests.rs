use super::*;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct CaptureOutput(Arc<Mutex<Vec<Vec<u8>>>>);

impl Write for CaptureOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().push(data.to_vec());
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn default_configuration_matches_recovered_xiaomi_values() {
    assert_eq!(
        XiaomiKcpConfig::default(),
        XiaomiKcpConfig {
            mtu: 1400,
            send_window: 4096,
            receive_window: 4096,
            nodelay: true,
            update_interval_ms: 10,
            fast_resend: 10,
            disable_congestion_control: true,
            min_rto_ms: 190,
        }
    );
}

#[test]
fn first_wire_packet_is_standard_kcp_push_with_xiaomi_conv_and_sn_zero() {
    let capture = CaptureOutput::default();
    let observed = capture.0.clone();
    let mut kcp = Kcp::new(XIAOMI_KCP_CONV, capture);
    configure_kcp(&mut kcp, XiaomiKcpConfig::default()).unwrap();

    let payload = b"physical-handshake";
    assert_eq!(kcp.send(payload).unwrap(), payload.len());
    kcp.update(0).unwrap();

    let datagrams = observed.lock().unwrap();
    assert_eq!(datagrams.len(), 1);
    let packet = &datagrams[0];
    assert_eq!(get_conv(packet), XIAOMI_KCP_CONV);
    assert_eq!(get_sn(packet), 0);
    assert_eq!(packet[4], 81, "first KCP segment must be PUSH");
    assert_eq!(packet[5], 0, "single-segment KCP message has frg=0");
    assert_eq!(u16::from_le_bytes([packet[6], packet[7]]), 4096);
    assert_eq!(
        u32::from_le_bytes(packet[20..24].try_into().unwrap()) as usize,
        payload.len()
    );
    assert_eq!(&packet[KCP_OVERHEAD..], payload);
}

#[test]
fn first_wire_packet_matches_native_xiaomi_reference_vector() {
    // 通过本地协议对照程序取得 HyperOS 原生 ikcp_* 的输出向量，确认
    // 小米选项仅影响本地调度，UDP 载荷仍是 24 字节 KCP 头和 MiConnect 正文。
    let capture = CaptureOutput::default();
    let observed = capture.0.clone();
    let mut kcp = Kcp::new(XIAOMI_KCP_CONV, capture);
    configure_kcp(&mut kcp, XiaomiKcpConfig::default()).unwrap();

    assert_eq!(kcp.send(&[1, 2, 3, 4]).unwrap(), 4);
    kcp.update(1010).unwrap();

    let datagrams = observed.lock().unwrap();
    assert_eq!(datagrams.len(), 1);
    assert_eq!(
        hex::encode(&datagrams[0]),
        "7856341251000010f203000000000000000000000400000001020304"
    );
}

#[test]
fn datagram_validation_is_strict() {
    assert!(validate_kcp_datagram(&[0; KCP_OVERHEAD - 1]).is_err());

    let mut wrong_conv = vec![0; KCP_OVERHEAD];
    wrong_conv[..4].copy_from_slice(&0x0102_0304_u32.to_le_bytes());
    assert!(validate_kcp_datagram(&wrong_conv).is_err());

    let mut valid = vec![0; KCP_OVERHEAD];
    valid[..4].copy_from_slice(&XIAOMI_KCP_CONV.to_le_bytes());
    assert!(validate_kcp_datagram(&valid).is_ok());
    assert!(validate_first_kcp_datagram(&valid).is_err());

    valid[4] = 81;
    assert!(validate_first_kcp_datagram(&valid).is_ok());
    valid[12..16].copy_from_slice(&1_u32.to_le_bytes());
    assert!(validate_first_kcp_datagram(&valid).is_err());
}

#[test]
fn nonblocking_udp_send_retries_transient_errors() {
    let mut attempts = 0;
    let sent = retry_nonblocking_udp_send(|| {
        attempts += 1;
        match attempts {
            1 => Err(io::Error::from(io::ErrorKind::Interrupted)),
            2 | 3 => Err(io::Error::from(io::ErrorKind::WouldBlock)),
            _ => Ok(1379),
        }
    })
    .unwrap();

    assert_eq!(sent, 1379);
    assert_eq!(attempts, 4);
}

#[test]
fn nonblocking_udp_send_preserves_terminal_errors() {
    let error = retry_nonblocking_udp_send(|| {
        Err(io::Error::new(
            io::ErrorKind::NetworkUnreachable,
            "test network failure",
        ))
    })
    .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
}

#[test]
fn one_shot_listener_accepts_and_seeds_phone_initiated_session() {
    let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener_addr = listener.local_addr().unwrap();
    let mut client = XiaomiKcpSession::connect(listener_addr).unwrap();
    client
        .send_message(b"phone-initiated-physical-sync")
        .unwrap();

    let mut accepted = listener.accept(Duration::from_secs(1)).unwrap();
    assert_eq!(accepted.received_datagrams, 1);
    assert_eq!(
        accepted.receive_message(Duration::from_secs(1)).unwrap(),
        b"phone-initiated-physical-sync"
    );
    let accepted_after_request = accepted.transport_stats();
    assert_eq!(accepted_after_request.received_datagrams, 1);
    assert_eq!(accepted_after_request.sent_ack_segments, 1);
    assert_eq!(accepted_after_request.sent_push_segments, 0);
    assert_eq!(accepted_after_request.send_errors, 0);

    accepted.send_message(b"linux-physical-response").unwrap();
    let accepted_after_response = accepted.transport_stats();
    assert_eq!(accepted_after_response.sent_ack_segments, 1);
    assert_eq!(accepted_after_response.sent_push_segments, 1);
    assert_eq!(accepted_after_response.sent_datagrams, 2);
    assert!(accepted_after_response.sent_udp_bytes > KCP_OVERHEAD as u64);
    assert_eq!(
        client.receive_message(Duration::from_secs(1)).unwrap(),
        b"linux-physical-response"
    );
}

#[test]
fn listener_accept_next_handles_two_concurrent_sessions_on_loopback() {
    let mut listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener_addr = listener.local_addr().unwrap();

    let mut client_a = XiaomiKcpSession::connect(listener_addr).unwrap();
    client_a.send_message(b"loopback-a-init").unwrap();
    let mut accepted_a = listener.accept_next(Duration::from_secs(1)).unwrap();
    assert_eq!(
        accepted_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"loopback-a-init"
    );

    let mut client_b = XiaomiKcpSession::connect(listener_addr).unwrap();
    client_b.send_message(b"loopback-b-init").unwrap();
    let mut accepted_b = listener.accept_next(Duration::from_secs(1)).unwrap();
    assert_eq!(
        accepted_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"loopback-b-init"
    );

    // 同时保留两个逐会话套接字，验证 macOS/BSD 等平台端口复用不会 EADDRINUSE 且双向收发互不串包。
    accepted_a.send_message(b"loopback-a-reply").unwrap();
    accepted_b.send_message(b"loopback-b-reply").unwrap();
    assert_eq!(
        client_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"loopback-a-reply"
    );
    assert_eq!(
        client_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"loopback-b-reply"
    );

    client_a.send_message(b"loopback-a-follow").unwrap();
    client_b.send_message(b"loopback-b-follow").unwrap();
    assert_eq!(
        accepted_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"loopback-a-follow"
    );
    assert_eq!(
        accepted_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"loopback-b-follow"
    );
}

#[test]
fn wildcard_listener_accept_next_handles_two_concurrent_sessions() {
    let mut listener = XiaomiKcpListener::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));

    let mut client_a = XiaomiKcpSession::connect(target).unwrap();
    client_a.send_message(b"wildcard-a-init").unwrap();
    let mut accepted_a = listener.accept_next(Duration::from_secs(1)).unwrap();
    assert_eq!(accepted_a.local_addr().unwrap(), target);
    assert_eq!(
        accepted_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"wildcard-a-init"
    );

    let mut client_b = XiaomiKcpSession::connect(target).unwrap();
    client_b.send_message(b"wildcard-b-init").unwrap();
    let mut accepted_b = listener.accept_next(Duration::from_secs(1)).unwrap();
    assert_eq!(accepted_b.local_addr().unwrap(), target);
    assert_eq!(
        accepted_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"wildcard-b-init"
    );

    accepted_a.send_message(b"wildcard-a-reply").unwrap();
    accepted_b.send_message(b"wildcard-b-reply").unwrap();
    assert_eq!(
        client_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"wildcard-a-reply"
    );
    assert_eq!(
        client_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"wildcard-b-reply"
    );

    client_a.send_message(b"wildcard-a-follow").unwrap();
    client_b.send_message(b"wildcard-b-follow").unwrap();
    assert_eq!(
        accepted_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"wildcard-a-follow"
    );
    assert_eq!(
        accepted_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"wildcard-b-follow"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wildcard_one_shot_listener_replies_from_contacted_ip() {
    let listener = XiaomiKcpListener::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
    // Linux 默认经 127.0.0.1 回复该客户端，而客户端固定联系 127.0.0.2，
    // 模拟手机联系 Wi-Fi 地址但主机优先从以太网地址回复的情况。
    let target = SocketAddr::from((
        Ipv4Addr::new(127, 0, 0, 2),
        listener.local_addr().unwrap().port(),
    ));
    let mut client = XiaomiKcpSession::connect(target).unwrap();
    client.send_message(b"request").unwrap();
    let mut accepted = listener.accept(Duration::from_secs(1)).unwrap();
    assert_eq!(accepted.local_addr().unwrap(), target);
    assert_eq!(
        accepted.receive_message(Duration::from_secs(1)).unwrap(),
        b"request"
    );
    accepted.send_message(b"reply").unwrap();
    assert_eq!(
        client.receive_message(Duration::from_secs(1)).unwrap(),
        b"reply"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wildcard_listener_keeps_each_sessions_contacted_ip_and_port() {
    let mut listener = XiaomiKcpListener::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut sessions = Vec::new();
    for last_octet in [2, 3] {
        let target = SocketAddr::from((Ipv4Addr::new(127, 0, 0, last_octet), port));
        let mut client = XiaomiKcpSession::connect(target).unwrap();
        client.send_message(b"request").unwrap();
        let mut accepted = listener.accept_next(Duration::from_secs(1)).unwrap();
        assert_eq!(accepted.local_addr().unwrap(), target);
        assert_eq!(
            accepted.receive_message(Duration::from_secs(1)).unwrap(),
            b"request"
        );
        sessions.push((client, accepted));
    }
    // 同时保留两个会话，确认后续报文仍会投递到对应的会话套接字。
    for (mut client, mut accepted) in sessions {
        accepted.send_message(b"reply").unwrap();
        assert_eq!(
            client.receive_message(Duration::from_secs(1)).unwrap(),
            b"reply"
        );
        client.send_message(b"follow-up").unwrap();
        assert_eq!(
            accepted.receive_message(Duration::from_secs(1)).unwrap(),
            b"follow-up"
        );
    }
}

#[test]
fn accepted_channel_retains_port_while_other_listeners_fill_the_preferred_range() {
    let listener = XiaomiKcpListener::bind_channel().unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut sender =
        XiaomiKcpSession::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
    sender.send_message(b"fixture-port-lease").unwrap();
    let mut receiver = listener.accept(Duration::from_secs(1)).unwrap();
    assert_eq!(
        receiver.receive_message(Duration::from_secs(1)).unwrap(),
        b"fixture-port-lease"
    );
    let mut ports = std::collections::HashSet::from([port]);
    let mut listeners = Vec::new();
    for _ in 0..channel_ports::PORT_COUNT {
        let next = XiaomiKcpListener::bind_channel().unwrap();
        assert!(ports.insert(next.local_addr().unwrap().port()));
        listeners.push(next);
    }
    assert_eq!(receiver.local_addr().unwrap().port(), port);
    // 其他监听器不得顶替已交付连接，即使优选区间耗尽。
    sender.send_message(b"fixture-retained").unwrap();
    assert_eq!(
        receiver.receive_message(Duration::from_secs(1)).unwrap(),
        b"fixture-retained"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn channel_initial_bind_refuses_another_reusable_listener_port() {
    let other = XiaomiKcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).unwrap();
    let addr = other.local_addr().unwrap();
    // 模拟不受本进程端口表管理的另一个实例。
    assert!(XiaomiKcpListener::bind_with_reuse_timing(addr, true).is_err());
    drop(other);
    assert!(XiaomiKcpListener::bind_with_reuse_timing(addr, true).is_ok());
}

#[test]
fn local_udp_sessions_preserve_kcp_message_boundaries() {
    let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server_addr = server.local_addr().unwrap();
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client_addr = client.local_addr().unwrap();
    server.connect(client_addr).unwrap();
    client.connect(server_addr).unwrap();
    server.set_nonblocking(true).unwrap();
    client.set_nonblocking(true).unwrap();

    let mut sender = XiaomiKcpSession::from_connected_socket(client, None).unwrap();
    let mut receiver = XiaomiKcpSession::from_connected_socket(server, None).unwrap();
    let expected = vec![0x5a; XIAOMI_KCP_MTU * 2];
    // 模拟发送路径已接收并缓存了一条消息；后续纯轮询不得丢失或重排它。
    let previously_received = b"cached-before-poll".to_vec();
    receiver
        .pending_messages
        .push_back(previously_received.clone());
    sender.send_message(&expected).unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut actual = Vec::new();
    while actual.len() < 2 {
        actual.extend(receiver.poll_messages().unwrap());
        assert!(Instant::now() < deadline, "loopback KCP receive timed out");
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(actual, vec![previously_received, expected]);
    assert!(receiver.poll_messages().unwrap().is_empty());
}

#[test]
fn poll_messages_handles_burst_exceeding_legacy_datagram_cap() {
    let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener_addr = listener.local_addr().unwrap();
    let mut sender = XiaomiKcpSession::connect(listener_addr).unwrap();
    sender.send_message(b"handshake").unwrap();
    let mut receiver = listener.accept(Duration::from_secs(1)).unwrap();
    assert_eq!(
        receiver.receive_message(Duration::from_secs(1)).unwrap(),
        b"handshake"
    );

    const BURST_MESSAGES: u32 = 320;
    for seq in 0..BURST_MESSAGES {
        sender.send_message(&seq.to_be_bytes()).unwrap();
    }

    let sender_handle = thread::spawn(move || {
        sender.wait_send_drained(Duration::from_secs(5)).unwrap();
        sender
    });

    for seq in 0..BURST_MESSAGES {
        let msg = receiver.receive_message(Duration::from_secs(5)).unwrap();
        assert_eq!(msg, seq.to_be_bytes());
    }
    let _sender = sender_handle.join().unwrap();
}

#[test]
fn wait_send_below_pipelines_multi_chunk_stream_intact() {
    let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener_addr = listener.local_addr().unwrap();
    let mut sender = XiaomiKcpSession::connect(listener_addr).unwrap();
    sender.send_message(b"stream-init").unwrap();
    let mut receiver = listener.accept(Duration::from_secs(1)).unwrap();
    assert_eq!(
        receiver.receive_message(Duration::from_secs(1)).unwrap(),
        b"stream-init"
    );
    sender.enable_bulk_stream_mode();

    const CHUNK_COUNT: usize = 16;
    const CHUNK_LEN: usize = 64_592;
    let sender_handle = thread::spawn(move || {
        for idx in 0..CHUNK_COUNT {
            let mut chunk = vec![(idx as u8).wrapping_mul(17); CHUNK_LEN];
            chunk[..4].copy_from_slice(&(idx as u32).to_be_bytes());
            sender
                .wait_for_bulk_send_slot(Duration::from_secs(5))
                .unwrap();
            sender.send_message(&chunk).unwrap();
        }
        sender.wait_send_drained(Duration::from_secs(5)).unwrap();
        assert_eq!(sender.pending_send_segments(), 0);
    });

    for idx in 0..CHUNK_COUNT {
        let received = receiver.receive_message(Duration::from_secs(5)).unwrap();
        assert_eq!(received.len(), CHUNK_LEN);
        assert_eq!(
            u32::from_be_bytes(received[..4].try_into().unwrap()) as usize,
            idx
        );
        assert!(received[4..]
            .iter()
            .all(|&b| b == (idx as u8).wrapping_mul(17)));
    }
    sender_handle.join().unwrap();
}

#[test]
fn retry_nonblocking_udp_send_retries_would_block_and_enobufs() {
    let mut attempts = 0usize;
    let sent = retry_nonblocking_udp_send(|| {
        attempts += 1;
        match attempts {
            1 => Err(io::Error::from(io::ErrorKind::WouldBlock)),
            #[cfg(unix)]
            2 => Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
            #[cfg(windows)]
            2 => Err(io::Error::from_raw_os_error(10055)),
            _ => Ok(128),
        }
    })
    .unwrap();
    assert_eq!(sent, 128);
    assert_eq!(attempts, 3);

    let mut fatal_attempts = 0usize;
    let err = retry_nonblocking_udp_send(|| {
        fatal_attempts += 1;
        Err(io::Error::from(io::ErrorKind::ConnectionRefused))
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    assert_eq!(fatal_attempts, 1);
}

#[test]
fn wait_send_below_extends_deadline_while_acks_make_progress() {
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let receiver_addr = listener.local_addr().unwrap();

    // 通过本地 UDP 代理按节拍放行数据报，精确模拟慢速但持续推进 ACK 的链路与彻底停滞的链路。
    let proxy_s2r = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let proxy_addr = proxy_s2r.local_addr().unwrap();
    proxy_s2r.set_nonblocking(true).unwrap();

    let proxy_r2s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    proxy_r2s.connect(receiver_addr).unwrap();
    proxy_r2s.set_nonblocking(true).unwrap();

    let stop_proxy = Arc::new(AtomicBool::new(false));
    let forward_enabled = Arc::new(AtomicBool::new(true));
    let stop_flag = Arc::clone(&stop_proxy);
    let fwd_flag = Arc::clone(&forward_enabled);

    let proxy_thread = thread::spawn(move || {
        let mut sender_peer: Option<SocketAddr> = None;
        let mut to_receiver: VecDeque<Vec<u8>> = VecDeque::new();
        let mut buf = vec![0u8; 65_535];
        let mut last_release = Instant::now();
        while !stop_flag.load(AtomicOrdering::Acquire) {
            while let Ok((n, peer)) = proxy_s2r.recv_from(&mut buf) {
                sender_peer = Some(peer);
                to_receiver.push_back(buf[..n].to_vec());
            }
            while let Ok(n) = proxy_r2s.recv(&mut buf) {
                if fwd_flag.load(AtomicOrdering::Acquire) {
                    if let Some(peer) = sender_peer {
                        let _ = proxy_s2r.send_to(&buf[..n], peer);
                    }
                }
            }
            if fwd_flag.load(AtomicOrdering::Acquire)
                && last_release.elapsed() >= Duration::from_millis(30)
                && !to_receiver.is_empty()
            {
                // 每次仅放行 4 个数据报，使 48 段分 12 批总耗时 >= 360 ms（超过 300 ms 单次空闲超时），
                // 同时相邻 ACK 推进间隔约 30 ms，为 CI 共享虚机线程调度预留充足裕度。
                for _ in 0..4 {
                    if let Some(pkt) = to_receiver.pop_front() {
                        let _ = proxy_r2s.send(&pkt);
                    }
                }
                last_release = Instant::now();
            }
            thread::sleep(Duration::from_millis(2));
        }
    });

    let mut sender = XiaomiKcpSession::connect(proxy_addr).unwrap();
    sender.send_message(b"slow-link-init").unwrap();
    let mut receiver = listener.accept(Duration::from_secs(2)).unwrap();
    assert_eq!(
        receiver.receive_message(Duration::from_secs(2)).unwrap(),
        b"slow-link-init"
    );

    let rx_stop = Arc::clone(&stop_proxy);
    let rx_thread = thread::spawn(move || {
        while !rx_stop.load(AtomicOrdering::Acquire) {
            let _ = receiver.poll_messages();
            thread::sleep(Duration::from_millis(2));
        }
    });

    // 排入约 48 个 KCP 分段，慢速链路下持续推进 ACK 应跨越 300 ms 单次空闲超时窗口并成功排空。
    let idle_timeout = Duration::from_millis(300);
    let payload = vec![0x42u8; 64_000];
    sender.send_message(&payload).unwrap();
    let start = Instant::now();
    sender
        .wait_send_below(0, idle_timeout)
        .expect("ongoing ACK progress must extend idle timeout");
    assert!(
        start.elapsed() >= idle_timeout,
        "test must span longer than a single idle timeout window (elapsed={:?})",
        start.elapsed()
    );

    // 停止转发模拟链路彻底断流，应在约 300 ms 无 ACK 推进后超时失败。
    forward_enabled.store(false, AtomicOrdering::Release);
    sender.send_message(&payload).unwrap();
    let stall_start = Instant::now();
    let err = sender.wait_send_below(0, idle_timeout).unwrap_err();
    assert!(
        err.to_string().contains("without ACK progress"),
        "unexpected stall error: {err}"
    );
    assert!(stall_start.elapsed() >= Duration::from_millis(250));
    assert!(stall_start.elapsed() < Duration::from_secs(3));

    stop_proxy.store(true, AtomicOrdering::Release);
    proxy_thread.join().unwrap();
    rx_thread.join().unwrap();
}

#[test]
fn demux_accept_next_isolates_concurrent_sessions_and_preserves_initial_burst() {
    let mut listener = XiaomiKcpListener::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));

    // 先触发一次超时以启动分用线程，随后让客户端 A 在服务端调用 accept_via_demux 前
    // 连续突发超过 4 KiB 的多段消息（产生 sn=0, 1, 2, 3），验证零竞态保序入队。
    let timed_out = listener
        .accept_via_demux(Duration::from_millis(10))
        .err()
        .expect("idle demux accept must time out");
    assert_eq!(
        timed_out
            .downcast_ref::<io::Error>()
            .map(io::Error::kind),
        Some(io::ErrorKind::TimedOut)
    );

    let mut client_a = XiaomiKcpSession::connect(target).unwrap();
    let burst_a = vec![0xA5u8; 4_500];
    client_a.send_message(&burst_a).unwrap();
    client_a.send_message(b"demux-a-follow").unwrap();

    let mut client_b = XiaomiKcpSession::connect(target).unwrap();
    client_b.send_message(b"demux-b-init").unwrap();

    let first = listener.accept_via_demux(Duration::from_secs(1)).unwrap();
    let second = listener.accept_via_demux(Duration::from_secs(1)).unwrap();
    assert_eq!(first.local_addr().unwrap(), target);
    assert_eq!(second.local_addr().unwrap(), target);

    let (mut accepted_a, mut accepted_b) =
        if first.peer_addr().unwrap() == client_a.local_addr().unwrap() {
            (first, second)
        } else {
            (second, first)
        };

    assert_eq!(
        accepted_a.receive_message(Duration::from_secs(1)).unwrap(),
        burst_a
    );
    assert_eq!(
        accepted_a.receive_message(Duration::from_secs(1)).unwrap(),
        b"demux-a-follow"
    );
    assert_eq!(
        accepted_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"demux-b-init"
    );

    // 客户端 A 先关闭套接字（在 Windows 回环可能触发 WSAECONNRESET），
    // 客户端 B 的双向收发必须不受任何影响。
    drop(client_a);
    let _ = accepted_a.send_message(b"demux-a-after-peer-close");
    drop(accepted_a);

    accepted_b.send_message(b"demux-b-reply").unwrap();
    assert_eq!(
        client_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"demux-b-reply"
    );
    client_b.send_message(b"demux-b-after-a-closed").unwrap();
    assert_eq!(
        accepted_b.receive_message(Duration::from_secs(1)).unwrap(),
        b"demux-b-after-a-closed"
    );
}

#[test]
fn demux_session_survives_listener_drop_and_releases_port_synchronously() {
    let mut listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener_addr = listener.local_addr().unwrap();

    let mut client = XiaomiKcpSession::connect(listener_addr).unwrap();
    client.send_message(b"demux-survive-init").unwrap();

    let mut accepted = listener.accept_via_demux(Duration::from_secs(1)).unwrap();
    assert_eq!(accepted.received_datagrams, 1);
    // 对齐 ChannelRpcServer::accept_with_liveness：接受后立即释放监听器。
    drop(listener);

    assert_eq!(
        accepted.receive_message(Duration::from_secs(1)).unwrap(),
        b"demux-survive-init"
    );
    let payload = vec![0x3Cu8; 8_192];
    accepted.send_message(&payload).unwrap();
    assert_eq!(
        client.receive_message(Duration::from_secs(1)).unwrap(),
        payload
    );
    client.send_message(&payload).unwrap();
    assert_eq!(
        accepted.receive_message(Duration::from_secs(1)).unwrap(),
        payload
    );

    // 释放最后一个活跃会话后，后台分用线程必须同步退出并立即归还 UDP 端口。
    drop(accepted);
    drop(client);
    let rebound = UdpSocket::bind(listener_addr)
        .expect("UDP port must be released synchronously once listener and sessions drop");
    assert_eq!(rebound.local_addr().unwrap(), listener_addr);
}
