use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct EchoHandler {
    ready_sent: bool,
    finished: Arc<AtomicBool>,
}

impl SocketRpcHandler for EchoHandler {
    fn poll(&mut self) -> Option<SocketPoll> {
        if self.finished.load(Ordering::Acquire) {
            return None;
        }
        let outbound = if self.ready_sent {
            Vec::new()
        } else {
            self.ready_sent = true;
            vec![b"fixture-ready".to_vec()]
        };
        Some(SocketPoll {
            outbound,
            deliveries: Vec::new(),
            receive_timeout: Duration::from_millis(50),
        })
    }

    fn handle_request(&mut self, bytes: &[u8]) -> anyhow::Result<Vec<ChannelResponse>> {
        self.finished.store(true, Ordering::Release);
        Ok(vec![ChannelResponse::Bytes(bytes.to_vec())])
    }
}

/// 本测试覆盖数据通道真实 KCP 协商、加密数据与主动发送。身份认证属于上游逻辑路由，
/// 此处只使用测试生成的协商数据，不替换或绕过生产认证门禁。
#[test]
fn negotiated_kcp_channel_delivers_active_message_and_rpc_reply() {
    let client = ChannelRpcClient::new();
    let private = client.connection_private_data("fixture.rpc", 1, 2);
    let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
    let open = server.open_response().unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let signal = finished.clone();
    let worker = server
        .start_socket_worker(Arc::new(move |job| {
            serve_rpc_socket(
                job.accept()?,
                EchoHandler {
                    ready_sent: false,
                    finished: signal.clone(),
                },
            )
        }))
        .unwrap()
        .unwrap();

    let mut connection = client
        .connect_socket("127.0.0.1".parse().unwrap(), &open)
        .unwrap();
    let key = connection.transport_key;
    let ready =
        receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3))
            .unwrap();
    assert_eq!(unwrap_packet_bytes(&ready).unwrap(), b"fixture-ready");
    send_encrypted_packet(
        &mut connection.session,
        &key,
        &wrap_packet_bytes(b"fixture-rpc").unwrap(),
    )
    .unwrap();
    let reply =
        receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3))
            .unwrap();
    assert_eq!(unwrap_packet_bytes(&reply).unwrap(), b"fixture-rpc");
    worker.join().unwrap();
    assert!(finished.load(Ordering::Acquire));
    assert!(server.take_socket_job().is_none());
}

#[test]
fn default_client_does_not_share_channel_keys_with_another_instance() {
    let first = ChannelRpcClient::new();
    let second = ChannelRpcClient::new();
    assert_ne!(first.transport_key(), second.transport_key());
    let private = first.connection_private_data("fixture.rpc", 1, 2);
    let server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
    let open = server.open_response().unwrap();
    assert!(first
        .parse_open_response("127.0.0.1".parse().unwrap(), &open)
        .is_ok());
    assert!(second
        .parse_open_response("127.0.0.1".parse().unwrap(), &open)
        .is_err());
}

#[test]
fn concurrently_negotiated_sockets_have_independent_data_ports() {
    let first = ChannelRpcClient::new();
    let second = ChannelRpcClient::new();
    let first_server = ChannelRpcServer::from_connection_private_data(
        &first.connection_private_data("fixture.rpc", 1, 2),
    ).unwrap();
    let second_server = ChannelRpcServer::from_connection_private_data(
        &second.connection_private_data("fixture.rpc", 1, 2),
    ).unwrap();
    let first_open = first_server.open_response().unwrap();
    let second_open = second_server.open_response().unwrap();
    let ip = "127.0.0.1".parse().unwrap();
    assert_ne!(
        first.parse_open_response(ip, &first_open).unwrap().address.port(),
        second.parse_open_response(ip, &second_open).unwrap().address.port(),
    );
}

#[test]
fn legacy_socket_preserves_optional_key_compatibility_and_checks_liveness() {
    let client = ChannelRpcClient::new();
    let mut server = ChannelRpcServer::from_connection_private_data(
        &client.connection_private_data("fixture.rpc", 1, 2),
    ).unwrap();
    let open = server.open_response().unwrap();
    let frame = decode_channel_protocol(&open).unwrap();
    let mut response = ResponseOfPeerPort::decode(frame.payload).unwrap();
    response.user_security_key.clear();
    let compatible = encode_channel_protocol(CHANNEL_PROTOCOL_RESPONSE_PEER_PORT, 0, &response.encode_to_vec()).unwrap();
    let ip = "127.0.0.1".parse().unwrap();
    assert!(client.parse_open_response(ip, &compatible).is_err());
    assert!(client.connect_compatible_socket(ip, &compatible, || false).is_err());
    let job = server.take_socket_job().unwrap();
    let worker = std::thread::spawn(move || job.accept().unwrap());
    let (connection, fallback) = client.connect_compatible_socket(ip, &compatible, || true).unwrap();
    assert!(fallback.is_none());
    let remote = worker.join().unwrap();
    assert_eq!(connection.server_channel_id, remote.server_channel_id);
    assert_eq!(connection.transport_key, remote.transport_key);
    assert_eq!(
        connection.max_fragment_plaintext_len,
        CHANNEL_FRAGMENT_PLAINTEXT_LEN
    );
}

fn build_channel_frame(choice: u16, children: &[u8]) -> Vec<u8> {
    let node_len = u32::try_from(children.len()).unwrap();
    let root_len = u32::try_from(10 + children.len()).unwrap();
    let mut frame = Vec::with_capacity(18 + children.len());
    frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    frame.extend_from_slice(&root_len.to_be_bytes());
    frame.extend_from_slice(&choice.to_be_bytes());
    frame.extend_from_slice(&0x0100_u16.to_be_bytes());
    frame.extend_from_slice(&choice.to_be_bytes());
    frame.extend_from_slice(&node_len.to_be_bytes());
    frame.extend_from_slice(children);
    frame
}

#[test]
fn negotiation_response_accepts_non_default_mtu_extra_tags_reordered_and_legacy_echo() {
    let channel_id = 0x1234_5678_u32;

    // 1. choice=4，较小非默认 MTU（16384）
    let smaller = build_negotiation_response_with_mtu(channel_id, 16_384);
    let parsed = parse_negotiation_response_info(&smaller, channel_id).unwrap();
    assert_eq!(parsed.response_choice, 4);
    assert_eq!(parsed.mtu, 16_384);
    assert_eq!(parsed.max_fragment_plaintext_len(), 16_384 - CHANNEL_ENCRYPTED_OVERHEAD);

    // 2. choice=4，大于 0xff00 的 MTU（如 0x10000）应钳位至 DEFAULT_CHANNEL_MTU
    let mut oversized_mtu_children = Vec::new();
    append_tlv_u32(&mut oversized_mtu_children, 0, channel_id);
    append_tlv_u32(&mut oversized_mtu_children, 1, 0x1_0000);
    let oversized_frame = build_channel_frame(4, &oversized_mtu_children);
    let parsed = parse_negotiation_response_info(&oversized_frame, channel_id).unwrap();
    assert_eq!(parsed.mtu, DEFAULT_CHANNEL_MTU);

    // 3. choice=4，省略 tag 1 或 tag 1 = 0 均回退 DEFAULT_CHANNEL_MTU
    let mut omitted_mtu_children = Vec::new();
    append_tlv_u32(&mut omitted_mtu_children, 0, channel_id);
    let omitted_frame = build_channel_frame(4, &omitted_mtu_children);
    assert_eq!(
        parse_negotiation_response_info(&omitted_frame, channel_id).unwrap().mtu,
        DEFAULT_CHANNEL_MTU
    );

    let zero_mtu = build_negotiation_response_with_mtu(channel_id, 0);
    assert_eq!(
        parse_negotiation_response_info(&zero_mtu, channel_id).unwrap().mtu,
        DEFAULT_CHANNEL_MTU
    );

    // 4. choice=4，字段乱序（tag 1 在 tag 0 之前）且携带未知扩展 tag 2
    let mut extended_children = Vec::new();
    append_tlv_u32(&mut extended_children, 1, 4096);
    append_tlv_bytes(&mut extended_children, 2, b"ext-cap").unwrap();
    append_tlv_u32(&mut extended_children, 0, channel_id);
    let extended_frame = build_channel_frame(4, &extended_children);
    let parsed = parse_negotiation_response_info(&extended_frame, channel_id).unwrap();
    assert_eq!(parsed.response_choice, 4);
    assert_eq!(parsed.mtu, 4096);

    // 5. choice=0（旧版 ClientInfoFrame 回显），含 tag 0/1/2 及扩展 tag 3
    let mut legacy_echo_children = Vec::new();
    append_tlv_u32(&mut legacy_echo_children, 0, channel_id);
    append_tlv_u32(&mut legacy_echo_children, 1, 1);
    append_tlv_u32(&mut legacy_echo_children, 2, 8192);
    append_tlv_u32(&mut legacy_echo_children, 3, 99);
    let legacy_echo = build_channel_frame(0, &legacy_echo_children);
    let parsed = parse_negotiation_response_info(&legacy_echo, channel_id).unwrap();
    assert_eq!(parsed.response_choice, 0);
    assert_eq!(parsed.mtu, 8192);
}

#[test]
fn negotiation_response_rejects_malformed_mismatched_and_tiny_mtu_with_diagnostics() {
    let channel_id = 0x2233_4455_u32;

    // 通道 ID 不匹配
    let wrong_id = build_negotiation_response(channel_id + 1);
    let err = parse_negotiation_response_info(&wrong_id, channel_id).unwrap_err();
    assert!(err.to_string().contains("mismatch"));

    // 缺少 tag 0
    let mut no_id_children = Vec::new();
    append_tlv_u32(&mut no_id_children, 1, 4096);
    let no_id = build_channel_frame(4, &no_id_children);
    assert!(parse_negotiation_response_info(&no_id, channel_id).is_err());

    // 重复 tag 0 / tag 1
    let mut dup_id_children = Vec::new();
    append_tlv_u32(&mut dup_id_children, 0, channel_id);
    append_tlv_u32(&mut dup_id_children, 0, channel_id);
    assert!(parse_negotiation_response_info(&build_channel_frame(4, &dup_id_children), channel_id).is_err());

    let mut dup_mtu_children = Vec::new();
    append_tlv_u32(&mut dup_mtu_children, 0, channel_id);
    append_tlv_u32(&mut dup_mtu_children, 1, 4096);
    append_tlv_u32(&mut dup_mtu_children, 1, 8192);
    assert!(parse_negotiation_response_info(&build_channel_frame(4, &dup_mtu_children), channel_id).is_err());

    // 错误 choice（如 choice=1）必须携带 choice 与 hex 诊断信息
    let mut wrong_choice_children = Vec::new();
    append_tlv_u32(&mut wrong_choice_children, 0, channel_id);
    let wrong_choice = build_channel_frame(1, &wrong_choice_children);
    let err = parse_negotiation_response_info(&wrong_choice, channel_id).unwrap_err().to_string();
    assert!(err.contains("choice=1"), "unexpected error: {err}");
    assert!(err.contains("hex="), "unexpected error: {err}");

    // 截断与多余尾字节
    let mut truncated = build_negotiation_response(channel_id);
    truncated.pop();
    assert!(parse_negotiation_response_info(&truncated, channel_id).is_err());

    let mut trailing = build_negotiation_response(channel_id);
    trailing.push(0xaa);
    assert!(parse_negotiation_response_info(&trailing, channel_id).is_err());

    // 已知 tag 类型错误（tag 0 使用 bytes 而非 INT32）
    let mut wrong_type_children = Vec::new();
    append_tlv_bytes(&mut wrong_type_children, 0, &channel_id.to_be_bytes()).unwrap();
    assert!(parse_negotiation_response_info(&build_channel_frame(4, &wrong_type_children), channel_id).is_err());

    // 0 < mtu <= 36 非法微小 MTU
    let tiny_mtu = build_negotiation_response_with_mtu(channel_id, 36);
    assert!(parse_negotiation_response_info(&tiny_mtu, channel_id).is_err());
}

#[test]
fn negotiation_request_parses_flexible_tlv_and_server_echoes_legacy_v0_client() {
    let channel_id = 0x5566_7788_u32;

    // 灵活解析：version=2、较小 MTU、未知扩展 tag 3
    let mut children = Vec::new();
    append_tlv_u32(&mut children, 0, channel_id);
    append_tlv_u32(&mut children, 1, 2);
    append_tlv_u32(&mut children, 2, 2048);
    append_tlv_bytes(&mut children, 3, b"future").unwrap();
    let parsed = parse_negotiation_request_info(&build_channel_frame(0, &children), channel_id).unwrap();
    assert_eq!(parsed.version, 2);
    assert_eq!(parsed.mtu, 2048);

    // 省略可选 tag 1/2 时默认 version=0, mtu=0xff00
    let mut minimal = Vec::new();
    append_tlv_u32(&mut minimal, 0, channel_id);
    let parsed_min = parse_negotiation_request_info(&build_channel_frame(0, &minimal), channel_id).unwrap();
    assert_eq!(parsed_min.version, 0);
    assert_eq!(parsed_min.mtu, DEFAULT_CHANNEL_MTU);

    // 端到端验证：服务端收到 version=0 客户端请求时回显原 choice=0 帧
    let client = ChannelRpcClient::new();
    let mut server = ChannelRpcServer::from_connection_private_data(
        &client.connection_private_data("fixture.rpc", 1, 2),
    )
    .unwrap();
    let open = server.open_response().unwrap();
    let endpoint = client
        .parse_open_response("127.0.0.1".parse().unwrap(), &open)
        .unwrap();
    let job = server.take_socket_job().unwrap();
    let server_thread = std::thread::spawn(move || job.accept().unwrap());

    let mut legacy_children = Vec::new();
    append_tlv_u32(&mut legacy_children, 0, endpoint.channel_id);
    append_tlv_u32(&mut legacy_children, 2, 4096);
    let legacy_request = build_channel_frame(0, &legacy_children);

    let mut session = crate::wire::kcp::XiaomiKcpSession::connect(endpoint.address).unwrap();
    session.send_message(&legacy_request).unwrap();
    let reply = session.receive_message(Duration::from_secs(3)).unwrap();
    assert_eq!(reply, legacy_request);
    let negotiated = parse_negotiation_response_info(&reply, endpoint.channel_id).unwrap();
    assert_eq!(negotiated.response_choice, 0);
    assert_eq!(negotiated.mtu, 4096);

    let server_conn = server_thread.join().unwrap();
    assert_eq!(
        server_conn.max_fragment_plaintext_len,
        4096 - CHANNEL_ENCRYPTED_OVERHEAD
    );
}

#[test]
fn compatible_socket_negotiates_smaller_mtu_and_fragments_stream_packets_within_limit() {
    let client = ChannelRpcClient::new();
    let listener = crate::wire::kcp::XiaomiKcpListener::bind_channel().unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_channel_id = 0x3344_5566_u32;
    let transport_key = client.transport_key();
    let peer_mtu: u16 = 1024;

    let open = encode_channel_protocol(
        CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
        0,
        &ResponseOfPeerPort {
            client_channel_id: client.client_channel_id(),
            server_channel_id,
            port: u32::from(port),
            field4_unknown: 0,
            sdk_socket: 1,
            status: 0,
            user_security_key: Vec::new(),
        }
        .encode_to_vec(),
    )
    .unwrap();

    let payload: Vec<u8> = (0..4096_u32).map(|v| (v % 251) as u8).collect();
    let expected_payload = payload.clone();

    let server_thread = std::thread::spawn(move || {
        let mut session = listener.accept(Duration::from_secs(3)).unwrap();
        let req = session.receive_message(Duration::from_secs(3)).unwrap();
        parse_negotiation_request(&req, server_channel_id).unwrap();
        // 模拟真实手机返回较小非默认 MTU（1024）且带未知扩展 tag 2。
        let mut resp_children = Vec::new();
        append_tlv_u32(&mut resp_children, 0, server_channel_id);
        append_tlv_u32(&mut resp_children, 1, u32::from(peer_mtu));
        append_tlv_u32(&mut resp_children, 2, 1);
        session
            .send_message(&build_channel_frame(4, &resp_children))
            .unwrap();

        // 逐个原始 KCP 分片检查：每片密文总长度不得超过协商后的 peer_mtu（1024）。
        let cipher = new_channel_cipher(&transport_key);
        let first_raw = session.receive_message(Duration::from_secs(3)).unwrap();
        assert!(first_raw.len() <= usize::from(peer_mtu));
        let first = decode_encrypted_fragment_with_cipher(&first_raw, &cipher).unwrap();
        assert!(first.count > 1, "4096B 载荷在 1024B MTU 下应拆分为多分片");
        let mut parts = vec![None; first.count];
        parts[first.index] = Some(first.plaintext);
        while parts.iter().any(Option::is_none) {
            let raw = session.receive_message(Duration::from_secs(3)).unwrap();
            assert!(
                raw.len() <= usize::from(peer_mtu),
                "分片长度 {} 超出协商 MTU {}",
                raw.len(),
                peer_mtu
            );
            let frag = decode_encrypted_fragment_with_cipher(&raw, &cipher).unwrap();
            assert_eq!(frag.count, parts.len());
            parts[frag.index] = Some(frag.plaintext);
        }
        let mut full = Vec::new();
        for part in parts {
            full.extend_from_slice(&part.unwrap());
        }
        assert_eq!(unwrap_packet_bytes(&full).unwrap(), expected_payload.as_slice());
    });

    let (mut conn, _) = client
        .connect_compatible_socket("127.0.0.1".parse().unwrap(), &open, || true)
        .unwrap();
    assert_eq!(
        conn.max_fragment_plaintext_len,
        usize::from(peer_mtu) - CHANNEL_ENCRYPTED_OVERHEAD
    );
    let mut stream = EncryptedChannelStream::new(&mut conn.session, conn.transport_key)
        .with_max_fragment_plaintext_len(conn.max_fragment_plaintext_len);
    stream
        .send_packet(&wrap_packet_bytes(&payload).unwrap())
        .unwrap();
    server_thread.join().unwrap();
}

/// 规范 §2 的电脑兼容样本：偏移 7 为 TLV 总长 21，偏移 14..=15 为证书类型 4。
#[test]
fn golden_channel_user_info_system_data_wire_layout() {
    let client = ChannelRpcClient::new();
    let encoded = client.connection_private_data("com.milink.service", 1, 2);
    let decoded = ChannelUserInfo::decode(encoded.as_slice()).expect("decode ChannelUserInfo");

    let sys = &decoded.system_data;
    assert_eq!(sys.len(), 29, "SystemData 必须恒为 8 字节头 + 21 字节体 = 29 字节");
    assert_eq!(&sys[0..=1], &[0x01, 0x00], "SystemData header version 必须为 1");
    assert_eq!(&sys[2..=3], &[0xFF, 0xFF], "SystemData magic 必须为 0xFFFF");
    assert_eq!(
        &sys[4..=7],
        &[0x00, 0x00, 0x00, 0x15],
        "偏移 4..=7 必须是 TLV 载荷总长 0x15 (21)，严禁错改成 0x04"
    );
    assert_eq!(&sys[8..=9], &[0x00, 0x03], "TLV Tag 必须为 0x0003 (DeviceType)");
    assert_eq!(&sys[14..=15], &[0x00, 0x04], "偏移 14..=15 必须是 PC 设备类型 0x0004");
    assert_eq!(sys[18], 0xFF, "偏移 18 能力掩码必须为 0xFF");
    assert_eq!(&sys[21..=28], &[0x06, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x01]);
}
