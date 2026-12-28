use super::super::*;
use crate::wire::logical_channel::{encode_connected_payload_v2, encode_protocol_miconnect_frame};
use crate::{
    channel_rpc::{
        receive_encrypted_business_packet_with_fallback, send_encrypted_packet, unwrap_packet_bytes,
        wrap_packet_bytes,
    },
    identity::{
        bootstrap::BootstrapPaths,
        cert_enrol::{local_test_identity::TestAuthority, DeviceIdentity},
    },
    netbus::session_registry::{PluginRoutes, RoutePolicy},
    sdk::{
        ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceSpec, TrustPolicy,
    },
    session::{
        identity::IdentityStores,
        wlan_auth::{accept_authenticated, connect_authenticated},
    },
    transport::p2p::P2pPolicy,
    wire::{
        kcp::XiaomiKcpListener,
        sync_frame::{
            build_same_account_certificate_credential, TrustedGroupInfoFrame,
            SAME_ACCOUNT_TRUSTED_TYPE,
        },
    },
};
use std::{sync::mpsc, thread};

const REAP_SERVICE: &str = "fixture.pkg:fixture-reap-rpc";

struct NoopHandler;
impl RpcChannelHandler for NoopHandler {
    fn on_message(&self, _: &ChannelContext, _: &[u8]) -> Result<Vec<Vec<u8>>> {
        unreachable!("逻辑协商不得直接调用业务处理器");
    }
}

fn test_local_info(identity: &DeviceIdentity) -> TrustedDeviceInfoFrame {
    TrustedDeviceInfoFrame {
        trusted_group: Some(TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential: build_same_account_certificate_credential(identity).unwrap(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn test_registry() -> ServiceRegistry {
    let registry = ServiceRegistry::default();
    registry
        .register_rpc(
            ServiceSpec {
                canonical_name: REAP_SERVICE.into(),
                aliases: vec![],
                capability_mask: 0,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::SameAccount,
                    medium_policy: MediumPolicy::WlanOnly,
                    idle_timeout: Duration::from_secs(30),
                },
                mdns_extensions: vec![],
            },
            Arc::new(NoopHandler),
        )
        .unwrap();
    registry
}

#[test]
fn closing_sender_in_awaiting_reciprocal_reaps_route_immediately_and_allows_clean_reopen() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!(
        "sdk-rpc-reap-local-close-{}",
        uuid::Uuid::new_v4()
    ));
    let server_dir = root.join("server");
    let client_dir = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let (release_server_tx, release_server_rx) = mpsc::channel();
    let (server_ready_tx, server_ready_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_dir),
            &server_identity,
            server_stop.clone(),
        )
        .unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket,
            &server_identity,
            &server_profile,
            "测试服务端",
            &mut stores,
            &P2pPolicy::default(),
            &server_stop,
            Duration::from_secs(5),
        )
        .unwrap();
        // 故意延迟消费首个出站子路由，验证客户端本地关闭租约后能在下一轮 poll 立即回收。
        release_server_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        thread::sleep(Duration::from_millis(20));
        let _ = auth.poll_messages();
        server_ready_tx.send(()).unwrap();

        let mut session = WlanRpcSession::new(&auth);
        let info = test_local_info(&server_identity);
        let reg = test_registry();
        let deadline = Instant::now() + Duration::from_secs(5);
        let job = loop {
            let jobs = session
                .poll(
                    &mut auth,
                    &server_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &server_stop,
                )
                .unwrap();
            if let Some(job) = jobs.into_iter().next() {
                break job;
            }
            assert!(Instant::now() < deadline, "服务端等待新子路由协商超时");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(job.service_name, REAP_SERVICE);
        let mut data = job.job.complete(&server_stop).unwrap();
        let message = receive_encrypted_business_packet_with_fallback(
            &mut data.session,
            &data.transport_key,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(unwrap_packet_bytes(&message).unwrap(), b"fixture-reopened");
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_dir),
        &client_identity,
        client_stop.clone(),
    )
    .unwrap();
    let mut auth = connect_authenticated(
        endpoint,
        &client_identity,
        &client_profile,
        "测试客户端",
        &mut stores,
        &P2pPolicy::default(),
        &client_stop,
        Duration::from_secs(5),
    )
    .unwrap();
    let peer = auth.peer_identity().unwrap();
    let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
    let info = test_local_info(&client_identity);
    let reg = test_registry();
    let mut session = WlanRpcSession::new(&auth);

    // 发起第一条出站子路由并确认停留在 AwaitingReciprocal。
    let first_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
    let first_sender = first_guard.sender();
    let jobs = session
        .poll(
            &mut auth,
            &client_identity.uid,
            &info,
            &reg,
            vec![PendingPluginChannel {
                service_name: REAP_SERVICE.into(),
                sender: first_guard,
                wire_trust: None,
            }],
            &client_stop,
        )
        .unwrap();
    assert!(jobs.is_empty());
    assert_eq!(session.routes.len(), 1);
    assert!(matches!(
        session.routes.values().next().unwrap().stage,
        RouteStage::Handshaking(AuthPhase::AwaitingReciprocal(_))
    ));

    // 本地关闭未应答租约后，下一次 poll 必须立即移除该路由，不得悬空等待 30 秒 OPEN_TIMEOUT。
    first_sender.close();
    let jobs = session
        .poll(
            &mut auth,
            &client_identity.uid,
            &info,
            &reg,
            Vec::new(),
            &client_stop,
        )
        .unwrap();
    assert!(jobs.is_empty());
    assert!(
        session.routes.is_empty(),
        "本地关闭的未应答出站子路由应立即回收"
    );
    assert!(
        session.take_route_events().is_empty(),
        "本地主动关闭未应答子路由不应产生误报失败事件"
    );

    // 回收后立即重新发起新的出站子路由，应能正常完成握手并收发业务数据。
    release_server_tx.send(()).unwrap();
    server_ready_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap();

    let second_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
    let mut pending = vec![PendingPluginChannel {
        service_name: REAP_SERVICE.into(),
        sender: second_guard,
        wire_trust: None,
    }];
    let deadline = Instant::now() + Duration::from_secs(5);
    let job = loop {
        let jobs = session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                std::mem::take(&mut pending),
                &client_stop,
            )
            .unwrap();
        if let Some(job) = jobs.into_iter().next() {
            break job;
        }
        assert!(Instant::now() < deadline, "重开出站子路由协商超时");
        thread::sleep(Duration::from_millis(5));
    };
    let mut data = job.job.complete(&client_stop).unwrap();
    send_encrypted_packet(
        &mut data.session,
        &data.transport_key,
        &wrap_packet_bytes(b"fixture-reopened").unwrap(),
    )
    .unwrap();
    data.session
        .wait_send_drained(Duration::from_secs(2))
        .unwrap();

    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn socket_disconnect_status_zero_closes_lease_without_failure_while_handshake_disconnect_fails() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!(
        "sdk-rpc-disconnect-stage-{}",
        uuid::Uuid::new_v4()
    ));
    let server_dir = root.join("server");
    let client_dir = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let (part1_done_tx, part1_done_rx) = mpsc::channel();
    let (send_socket_disc_tx, send_socket_disc_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_dir),
            &server_identity,
            server_stop.clone(),
        )
        .unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket,
            &server_identity,
            &server_profile,
            "测试服务端",
            &mut stores,
            &P2pPolicy::default(),
            &server_stop,
            Duration::from_secs(5),
        )
        .unwrap();

        // 阶段 1：收到首个出站 SyncInfo 后，直接回复 Disconnect(status=0) 模拟握手阶段断开。
        let first_logical = loop {
            let msg = auth
                .transport()
                .receive_message(Duration::from_secs(5))
                .unwrap();
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                let mut frames = decode_miconnect_frame(pkt.payload)
                    .unwrap()
                    .frame_v0
                    .unwrap()
                    .logi_conn_frames;
                if let Some(frame) = frames.pop() {
                    break frame;
                }
            }
        };
        let client_local_id = u8::try_from(first_logical.local_id).unwrap();
        let server_local_id = if auth.route_ids().0 == 10 { 11 } else { 10 };
        let disc = crate::wire::netbus_frame::disconnect_inner_frame(Default::default());
        let disc_outer = encode_protocol_miconnect_frame(
            server_local_id,
            client_local_id,
            first_logical.logi_conn_id,
            &disc,
            Some(auth.keys()),
        )
        .unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &disc_outer).unwrap();
        part1_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // 阶段 2：正常完成第二条出站子路由握手，进入 Socket 阶段后再发送 Disconnect(status=0)。
        let mut session = WlanRpcSession::new(&auth);
        let info = test_local_info(&server_identity);
        let reg = test_registry();
        let deadline = Instant::now() + Duration::from_secs(5);
        let _job = loop {
            let jobs = session
                .poll(
                    &mut auth,
                    &server_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &server_stop,
                )
                .unwrap();
            if let Some(job) = jobs.into_iter().next() {
                break job;
            }
            assert!(Instant::now() < deadline, "服务端等待第二条子路由握手超时");
            thread::sleep(Duration::from_millis(5));
        };
        let (&conn_id, route) = session.routes.iter().next().unwrap();
        let (s_local_id, c_peer_id) = (route.local_id, route.peer_id.unwrap());
        send_socket_disc_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let socket_disc = encode_protocol_miconnect_frame(
            s_local_id,
            c_peer_id,
            conn_id,
            &crate::wire::netbus_frame::disconnect_inner_frame(Default::default()),
            Some(auth.keys()),
        )
        .unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &socket_disc).unwrap();
        auth.transport()
            .wait_send_drained(Duration::from_secs(2))
            .unwrap();
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_dir),
        &client_identity,
        client_stop.clone(),
    )
    .unwrap();
    let mut auth = connect_authenticated(
        endpoint,
        &client_identity,
        &client_profile,
        "测试客户端",
        &mut stores,
        &P2pPolicy::default(),
        &client_stop,
        Duration::from_secs(5),
    )
    .unwrap();
    let peer = auth.peer_identity().unwrap();
    let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
    let info = test_local_info(&client_identity);
    let reg = test_registry();
    let mut session = WlanRpcSession::new(&auth);

    // 阶段 1：握手阶段收到 Disconnect 必须发出 LogicalChannelFailed。
    let first_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
    let first_sender = first_guard.sender();
    session
        .poll(
            &mut auth,
            &client_identity.uid,
            &info,
            &reg,
            vec![PendingPluginChannel {
                service_name: REAP_SERVICE.into(),
                sender: first_guard,
                wire_trust: None,
            }],
            &client_stop,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session.routes.is_empty() {
        session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                Vec::new(),
                &client_stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待握手阶段 Disconnect 超时");
        thread::sleep(Duration::from_millis(5));
    }
    let handshake_events = session.take_route_events();
    assert!(
        handshake_events.iter().any(|event| matches!(
            event,
            EngineEvent::LogicalChannelFailed { service_name, .. }
                if service_name == REAP_SERVICE
        )),
        "握手阶段收到 Disconnect 应触发 LogicalChannelFailed"
    );
    assert!(!first_sender.is_open());
    part1_done_tx.send(()).unwrap();

    // 阶段 2：Socket 阶段收到 Disconnect(status=0) 仅关闭租约（PeerClosed），不得触发 LogicalChannelFailed。
    let second_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
    let second_sender = second_guard.sender();
    let mut pending = vec![PendingPluginChannel {
        service_name: REAP_SERVICE.into(),
        sender: second_guard,
        wire_trust: None,
    }];
    let deadline = Instant::now() + Duration::from_secs(5);
    let _socket_job = loop {
        let jobs = session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                std::mem::take(&mut pending),
                &client_stop,
            )
            .unwrap();
        if let Some(job) = jobs.into_iter().next() {
            break job;
        }
        assert!(Instant::now() < deadline, "等待第二条子路由进入 Socket 阶段超时");
        thread::sleep(Duration::from_millis(5));
    };
    assert!(matches!(
        session.routes.values().next().map(|route| &route.stage),
        Some(RouteStage::AwaitingSocket)
    ));
    let _ = session.take_route_events();
    send_socket_disc_tx.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !session.routes.is_empty() {
        session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                Vec::new(),
                &client_stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待 Socket 阶段 Disconnect 超时");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        second_sender.snapshot().close_reason,
        Some(CloseReason::PeerClosed),
        "Socket 阶段收到正常 Disconnect 应以 PeerClosed 关闭租约"
    );
    let socket_events = session.take_route_events();
    assert!(
        !socket_events
            .iter()
            .any(|event| matches!(event, EngineEvent::LogicalChannelFailed { .. })),
        "Socket 阶段正常 Disconnect(status=0) 不得触发 LogicalChannelFailed"
    );

    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn inbound_deferred_proxy_channel_exchanges_multifragment_rpc_and_rejects_stream_proxy() {
    use crate::{
        channel_rpc::{
            decode_channel_protocol, encode_channel_protocol,
            encode_proxy_channel_business_packets, RequestOfCreateProxyChannel,
            ResponseOfCreateProxyChannel, CHANNEL_PROTOCOL_EXTERNAL_DATA,
            CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL,
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
        },
        sdk::{EncryptedChannelStream, StreamChannelHandler, StreamContext},
    };

    struct NoopStream;
    impl StreamChannelHandler for NoopStream {
        fn on_stream(&self, _: StreamContext, _: EncryptedChannelStream<'_>) -> Result<()> {
            Ok(())
        }
    }

    const STREAM_SVC: &str = "fixture.pkg:fixture-stream-no-proxy";
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-rpc-proxy-{}", uuid::Uuid::new_v4()));
    let server_dir = root.join("server");
    let client_dir = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();

    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_dir),
            &server_identity,
            server_stop.clone(),
        )
        .unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket,
            &server_identity,
            &server_profile,
            "测试服务端",
            &mut stores,
            &P2pPolicy::default(),
            &server_stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let reg = test_registry();
        reg.register_stream(
            ServiceSpec {
                canonical_name: STREAM_SVC.into(),
                aliases: vec![],
                capability_mask: 0,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::SameAccount,
                    medium_policy: MediumPolicy::WlanOnly,
                    idle_timeout: Duration::from_secs(30),
                },
                mdns_extensions: vec![],
            },
            Arc::new(NoopStream),
        )
        .unwrap();
        let info = test_local_info(&server_identity);
        let mut session = WlanRpcSession::new(&auth);
        let deadline = Instant::now() + Duration::from_secs(5);
        let proxy_job = loop {
            let jobs = session
                .poll(
                    &mut auth,
                    &server_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &server_stop,
                )
                .unwrap();
            if let Some(job) = jobs.into_iter().next() {
                break job;
            }
            assert!(Instant::now() < deadline, "等待延迟代理通道协商超时");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(proxy_job.service_name, REAP_SERVICE);
        let RpcTransportJob::Proxy(proxy) = proxy_job.job.into_transport() else {
            panic!("预期返回 Proxy 通道端点");
        };

        let received = loop {
            session
                .poll(
                    &mut auth,
                    &server_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &server_stop,
                )
                .unwrap();
            if let Ok(msg) = proxy.inbound_rx.try_recv() {
                break msg;
            }
            assert!(Instant::now() < deadline, "等待代理多分片业务载荷超时");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(received.len(), 2048);
        assert!(received.iter().all(|&b| b == 0x5A));
        proxy.outbound_tx.send(b"proxy-reply-ok".to_vec()).unwrap();

        let flush_until = Instant::now() + Duration::from_millis(250);
        while Instant::now() < flush_until {
            let jobs = session
                .poll(
                    &mut auth,
                    &server_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &server_stop,
                )
                .unwrap();
            assert!(jobs.is_empty(), "Stream 服务延迟代理请求不得产生数据任务");
            thread::sleep(Duration::from_millis(5));
        }
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_dir),
        &client_identity,
        client_stop.clone(),
    )
    .unwrap();
    let mut auth = connect_authenticated(
        endpoint,
        &client_identity,
        &client_profile,
        "测试客户端",
        &mut stores,
        &P2pPolicy::default(),
        &client_stop,
        Duration::from_secs(5),
    )
    .unwrap();
    let info = test_local_info(&client_identity);
    let keys = auth.keys().clone();

    // 1. 客户端以空 private_data 打开 RPC 子路由（延迟协商）。
    let [client_local_id, stream_local_id] = super::test_subroute_local_ids(&auth);
    let [conn_id, stream_conn_id] = super::test_subroute_conn_ids(&auth, 4242);
    let req = LogiConnRequestFrame {
        further_confirm: false,
        service_name: REAP_SERVICE.into(),
        private_data: Vec::new(),
        trust_level: 0x10,
        timeout: 10_000,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    };
    let open = encode_client_subroute_open(
        client_local_id,
        conn_id,
        auth.key_indices().1,
        &client_identity.uid,
        &info,
        req,
        &keys,
    )
    .unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut server_local_id = None;
    let mut accepted = false;
    while !accepted {
        for msg in auth.poll_messages().unwrap() {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                continue;
            }
            for frame in decode_miconnect_frame(pkt.payload)
                .unwrap()
                .frame_v0
                .unwrap()
                .logi_conn_frames
            {
                if frame.logi_conn_id != conn_id {
                    continue;
                }
                let inner = decode_protocol_logical_frame(&frame, Some(&keys)).unwrap();
                match inner.frame {
                    Some(Frame::SyncInfo(_)) => server_local_id = Some(frame.local_id as u8),
                    Some(Frame::Response(r)) => {
                        assert_eq!(r.status, 0);
                        accepted = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(Instant::now() < deadline, "等待延迟协商 Response(0) 超时");
        thread::sleep(Duration::from_millis(5));
    }
    let server_local_id = server_local_id.unwrap();

    // 2. 在 LOGICAL_PAYLOAD_V2 上发送延迟 ChannelProtocol(5) 代理通道请求。
    let proxy_req = RequestOfCreateProxyChannel {
        client_channel_id: 77,
        user_security_key: vec![0x33; 32],
        ..Default::default()
    };
    let proto_req = encode_channel_protocol(
        CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL,
        0,
        &proxy_req.encode_to_vec(),
    )
    .unwrap();
    let req_v2 = encode_connected_payload_v2(server_local_id, &proto_req, &keys).unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &req_v2).unwrap();

    let proxy_resp = 'wait_resp: loop {
        for msg in auth.poll_messages().unwrap() {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                let (dest, enc, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                if dest == client_local_id {
                    let clear = if enc {
                        keys.open_inbound(body).unwrap()
                    } else {
                        body.to_vec()
                    };
                    let proto = decode_channel_protocol(&clear).unwrap();
                    assert_eq!(
                        proto.protocol_type,
                        CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL
                    );
                    break 'wait_resp ResponseOfCreateProxyChannel::decode(proto.payload).unwrap();
                }
            }
        }
        assert!(Instant::now() < deadline, "等待 ResponseOfCreateProxyChannel 超时");
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(proxy_resp.client_channel_id, 77);
    assert_eq!(proxy_resp.status, 0);
    assert_ne!(proxy_resp.server_channel_id, 0);

    // 3. 发送 2048 字节多分片 EXTERNAL_DATA，验证服务端重组并收到回复。
    let big_payload = vec![0x5Au8; 2048];
    let packets = encode_proxy_channel_business_packets(
        proxy_resp.server_channel_id,
        &[0; 32],
        &big_payload,
    )
    .unwrap();
    assert!(
        packets.len() >= 3,
        "2048 字节载荷应拆分为多个 EXTERNAL_DATA 分片"
    );
    for pkt in packets {
        let v2 = encode_connected_payload_v2(server_local_id, &pkt, &keys).unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &v2).unwrap();
    }

    let got_reply = 'wait_reply: loop {
        for msg in auth.poll_messages().unwrap() {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                let (dest, enc, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                if dest == client_local_id {
                    let clear = if enc {
                        keys.open_inbound(body).unwrap()
                    } else {
                        body.to_vec()
                    };
                    let proto = decode_channel_protocol(&clear).unwrap();
                    if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA {
                        let decoded = crate::channel_rpc::decode_proxy_channel_business_packet(
                            &proto.payload[4..],
                            &[0; 32],
                        )
                        .unwrap();
                        break 'wait_reply decoded;
                    }
                }
            }
        }
        assert!(Instant::now() < deadline, "等待代理通道业务回包超时");
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(got_reply, b"proxy-reply-ok");

    // 4. Stream 服务尝试走延迟 ChannelProtocol(5) 代理通道必须被服务端拒绝。
    let stream_req = LogiConnRequestFrame {
        further_confirm: false,
        service_name: STREAM_SVC.into(),
        private_data: Vec::new(),
        trust_level: 0x10,
        timeout: 10_000,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    };
    let stream_open = encode_client_subroute_open(
        stream_local_id,
        stream_conn_id,
        auth.key_indices().1,
        &client_identity.uid,
        &info,
        stream_req,
        &keys,
    )
    .unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &stream_open).unwrap();
    let mut stream_server_local = None;
    let mut stream_accepted = false;
    while !stream_accepted {
        for msg in auth.poll_messages().unwrap() {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                continue;
            }
            for frame in decode_miconnect_frame(pkt.payload)
                .unwrap()
                .frame_v0
                .unwrap()
                .logi_conn_frames
            {
                if frame.logi_conn_id != stream_conn_id {
                    continue;
                }
                let inner = decode_protocol_logical_frame(&frame, Some(&keys)).unwrap();
                match inner.frame {
                    Some(Frame::SyncInfo(_)) => stream_server_local = Some(frame.local_id as u8),
                    Some(Frame::Response(r)) if r.status == 0 => stream_accepted = true,
                    _ => {}
                }
            }
        }
        assert!(Instant::now() < deadline, "等待 Stream 延迟协商 Response(0) 超时");
        thread::sleep(Duration::from_millis(5));
    }
    let bad_v2 =
        encode_connected_payload_v2(stream_server_local.unwrap(), &proto_req, &keys).unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &bad_v2).unwrap();

    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
