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
}
