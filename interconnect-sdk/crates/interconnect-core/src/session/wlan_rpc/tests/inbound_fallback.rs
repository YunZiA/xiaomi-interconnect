//! 手机在快速连接应答后要求重新认证。通过本机 KCP 交换真实握手和端口帧。

use super::*;
use crate::{
    auth::{chain::SameAccountClientHandshake, trusted_auth::TrustedPeerCredential},
    wire::netbus_frame::{auth_handshake_inner_frame, AuthHandshakeFrame, LogiConnInnerFrame},
};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
enum Case {
    AuthThenRequest,
    PairThenAck,
    AuthAndPair,
    NewPeerId,
    WrongAckId,
    EarlyAck,
    ChangedRequest,
}

#[test]
fn trusted_auth_replays_the_admitted_request_before_opening_data_socket() {
    roundtrip(Case::AuthThenRequest);
}

#[test]
fn account_pair_accepts_only_the_new_encrypted_confirmation() {
    roundtrip(Case::PairThenAck);
}

#[test]
fn trusted_auth_allows_account_pair_to_continue_before_request() {
    roundtrip(Case::AuthAndPair);
}

#[test]
fn fallback_handshake_cannot_change_a_peer_id() {
    roundtrip(Case::NewPeerId);
}

#[test]
fn confirmation_alone_cannot_change_a_peer_id() {
    roundtrip(Case::WrongAckId);
}

#[test]
fn original_ack_cannot_finish_a_pending_handshake() {
    roundtrip(Case::EarlyAck);
}

#[test]
fn fallback_cannot_change_the_admitted_request() {
    roundtrip(Case::ChangedRequest);
}

fn receive_logical(wlan: &mut AuthenticatedWlan) -> LogiConnFrame {
    let message = wlan.transport().receive_message(TIMEOUT).unwrap();
    let packet = decode_trans_packet(&message).unwrap();
    assert_eq!(packet.data_type, TRANS_DATA_TYPE_LOGICAL_PROTOCOL);
    decode_miconnect_frame(packet.payload)
        .unwrap()
        .frame_v0
        .unwrap()
        .logi_conn_frames
        .pop()
        .unwrap()
}

fn roundtrip(case: Case) {
    let authority = TestAuthority::new();
    let (pc_profile, pc) = authority.identity("fixture-account");
    let (phone_profile, phone) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-inbound-auth-{}", uuid::Uuid::new_v4()));
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = listener.local_addr().unwrap();
    let stop = StopToken::default();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let paths = BootstrapPaths::for_data_dir(&root.join("server"));
            let mut stores =
                IdentityStores::load_for_generation(paths.clone(), &pc, stop.clone()).unwrap();
            let mut wlan = accept_authenticated(
                listener.accept(TIMEOUT).unwrap(),
                &pc,
                &pc_profile,
                "测试电脑",
                &mut stores,
                &P2pPolicy::default(),
                &stop,
                TIMEOUT,
            )
            .unwrap();
            let mut router = WlanRpcSession::with_auth_context(&wlan, pc.clone(), paths);
            let registry = roundtrip_registry(0x30, true, true);
            let info = local_info(&pc);
            loop {
                let frame = receive_logical(&mut wlan);
                let id = frame.logi_conn_id;
                let result =
                    router.handle_logical(&mut wlan, &pc.uid, &info, &registry, frame, &stop);
                match result {
                    Ok(None) => continue,
                    Ok(Some(job)) => {
                        assert!(matches!(
                            case,
                            Case::AuthThenRequest
                                | Case::PairThenAck
                                | Case::AuthAndPair
                        ));
                        assert_eq!(job.service_name, SERVICE);
                        assert_eq!(job.direction, ChannelDirection::Inbound);
                        let mut socket = job.job.complete(&stop).unwrap();
                        let message = receive_encrypted_business_packet_with_fallback(
                            &mut socket.session,
                            &socket.transport_key,
                            None,
                            TIMEOUT,
                        )
                        .unwrap();
                        let marker = unwrap_packet_bytes(&message).unwrap();
                        assert_eq!(wlan.keys().open_inbound(&marker).unwrap(), b"fixture relay");
                    }
                    Err(error) => {
                        if matches!(case, Case::WrongAckId | Case::NewPeerId) {
                            let detail = error.to_string();
                            assert!(
                                detail.contains("逻辑线路对端 ID 不匹配")
                                    && detail.contains(SERVICE)
                            );
                            assert!(matches!(
                                router.routes[&id].stage,
                                RouteStage::Handshaking(AuthPhase::AwaitingAck(_))
                            ));
                            return;
                        }
                        let expected = match case {
                            Case::EarlyAck => "入站设备认证未完成",
                            Case::ChangedRequest => "入站回退认证后请求发生变化",
                            _ => panic!("入站协商失败 {error:#}"),
                        };
                        assert!(error.to_string().contains(expected), "{error:#}");
                        assert!(!router.routes.contains_key(&id));
                    }
                }
                return;
            }
        });
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root.join("client")),
            &phone,
            stop.clone(),
        )
        .unwrap();
        let mut wlan = connect_authenticated(
            address,
            &phone,
            &phone_profile,
            "测试手机",
            &mut stores,
            &P2pPolicy::default(),
            &stop,
            TIMEOUT,
        )
        .unwrap();
        let client = ChannelRpcClient::new();
        let mut request = LogiConnRequestFrame {
            further_confirm: true,
            service_name: SERVICE.into(),
            private_data: client.connection_private_data("fixture.pkg", 1, 2),
            trust_level: 0x30,
            timeout: 10_000,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        let local = if wlan.route_ids().0 == 1 { 2 } else { 1 };
        let id = if wlan.route_ids().2 == 1 { 2 } else { 1 };
        let open = encode_client_subroute_open(
            local,
            id,
            wlan.key_indices().1,
            &phone.uid,
            &local_info(&phone),
            request.clone(),
            wlan.keys(),
        )
        .unwrap();
        send_packet(&mut wlan, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();
        let sync = receive_logical(&mut wlan);
        let remote = u8::try_from(sync.local_id).unwrap();
        let initial = receive_logical(&mut wlan);
        assert!(
            matches!(decode_protocol_logical_frame(&initial, Some(wlan.keys())).unwrap().frame,
            Some(Frame::Response(r)) if r.status == 0)
        );

        let local = if matches!(case, Case::NewPeerId | Case::WrongAckId) {
            (1..=u8::MAX)
                .find(|id| *id != local && *id != wlan.route_ids().0)
                .unwrap()
        } else {
            local
        };
        let send = |conn: &mut AuthenticatedWlan, frame: LogiConnInnerFrame, keys| {
            let bytes = encode_protocol_miconnect_frame(local, remote, id, &frame, keys).unwrap();
            send_packet(conn, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &bytes).unwrap();
        };
        let ack = || response_ack_inner_frame(LogiConnResponseAckFrame::default());
        if case == Case::WrongAckId {
            let old = wlan.keys().clone();
            send(&mut wlan, ack(), Some(&old));
            server.join().unwrap();
            return;
        }
        let trusted =
            (case != Case::PairThenAck).then(|| TrustedPeerCredential::from_verified(wlan.peer()));
        let mut client_auth =
            SameAccountClientHandshake::new(phone.clone(), vec![], trusted).unwrap();
        let mut data = client_auth.start().unwrap();
        let flights = if case == Case::AuthAndPair { 4 } else { 2 };
        for step in 0..flights {
            let key_index = if step < 2 { 33 } else { 34 };
            send(
                &mut wlan,
                auth_handshake_inner_frame(AuthHandshakeFrame { key_index, data }),
                None,
            );
            if case == Case::NewPeerId {
                server.join().unwrap();
                return;
            }
            let response = receive_logical(&mut wlan);
            assert_eq!(response.remote_id, u32::from(local));
            let Some(Frame::AuthHandshake(frame)) = decode_protocol_logical_frame(&response, None)
                .unwrap()
                .frame
            else {
                panic!("应先收到认证应答");
            };
            if case == Case::EarlyAck {
                let old = wlan.keys().clone();
                send(&mut wlan, ack(), Some(&old));
                server.join().unwrap();
                return;
            }
            let next = client_auth.handle_server_payload(&frame.data).unwrap();
            if step + 1 == flights {
                break;
            }
            data = next.unwrap();
        }
        if matches!(case, Case::AuthThenRequest | Case::ChangedRequest) {
            client_auth.complete_after_auth().unwrap();
        }
        let keys = DirectionalD2dKeys::from_shared_session_key(*client_auth.session_key().unwrap());
        if case != Case::PairThenAck {
            if case == Case::ChangedRequest {
                request.trust_level = 0x10;
            }
            send(&mut wlan, request_inner_frame(request), Some(&keys));
            if case == Case::ChangedRequest {
                server.join().unwrap();
                return;
            }
            let response = receive_logical(&mut wlan);
            assert!(
                matches!(decode_protocol_logical_frame(&response, Some(&keys)).unwrap().frame,
                Some(Frame::Response(r)) if r.status == 0)
            );
        }
        send(&mut wlan, ack(), Some(&keys));
        let message = wlan.transport().receive_message(TIMEOUT).unwrap();
        let packet = decode_trans_packet(&message).unwrap();
        assert_eq!(packet.data_type, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2);
        let (destination, encrypted, body) = decode_phys_reuse_payload_v2(packet.payload).unwrap();
        assert!(encrypted && destination == local);
        assert!(wlan.keys().open_inbound(body).is_err());
        let port = keys.open_inbound(body).unwrap();
        let (mut socket, _) = client
            .connect_compatible_socket(address.ip(), &port, || true)
            .unwrap();
        // 子路由换钥后两端的物理会话仍应能用原密钥互通。
        let marker = wlan.keys().seal_outbound(b"fixture relay").unwrap();
        send_encrypted_packet(
            &mut socket.session,
            &socket.transport_key,
            &wrap_packet_bytes(&marker).unwrap(),
        )
        .unwrap();
        server.join().unwrap();
    });
    std::fs::remove_dir_all(root).unwrap();
}
