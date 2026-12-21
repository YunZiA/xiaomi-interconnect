use super::*;
use crate::{
    auth::chain::SameAccountClientPhase,
    identity::{bootstrap::BootstrapPaths, cert_enrol::{local_test_identity::TestAuthority, DeviceIdentity},
        profile::LinuxDeviceProfile, x509::verify_xiaomi_leaf_at},
    driver_api::StopToken,
    session::{client_auth::ClientAuthSession, constants::MESSAGE_CENTER_SYNC_SERVICE,
        identity::IdentityStores, shared_routes::encode_client_subroute_open},
    transport::p2p::P2pPolicy,
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_connected_module_payload_v2,
            encode_protocol_miconnect_frame, encode_typed_module_payload},
        netbus_frame::{auth_handshake_inner_frame, decode_miconnect_frame, encode_phys_reuse_payload_v2,
            logi_conn_inner_frame::Frame, response_ack_inner_frame, AuthHandshakeFrame, LogiConnInnerFrame,
            LogiConnResponseAckFrame, TRANS_DATA_TYPE_LOGICAL_PROTOCOL},
        sync_frame::{build_same_account_certificate_credential, TrustedDeviceInfoFrame, TrustedGroupInfoFrame,
            SAME_ACCOUNT_TRUSTED_TYPE},
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use std::collections::VecDeque;

/// 测试专用对端，使用真实生产证书状态机以及原生 BLE 路线封装。
pub(crate) struct GattTestPeer {
    identity: DeviceIdentity,
    auth: ClientAuthSession,
    further_confirm: bool,
    connected: bool,
}

impl GattTestPeer {
    pub(crate) fn new(identity: DeviceIdentity, further_confirm: bool) -> Self {
        let auth = ClientAuthSession::new(&identity, None).unwrap();
        Self { identity, auth, further_confirm, connected: false }
    }

    pub(crate) fn initial_packet(&mut self) -> Vec<u8> {
        let initial = self.auth.initial_private_data(&self.identity.uid).unwrap();
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &initial).unwrap()
    }

    pub(crate) fn keys(&self) -> Option<&DirectionalD2dKeys> { self.auth.keys.as_ref() }
    pub(crate) fn server_route_id(&self) -> Option<u8> { self.auth.peer_id }
    pub(crate) fn conn_id(&self) -> u32 { self.auth.logi_conn_id }
    pub(crate) fn connected(&self) -> bool { self.connected }
    pub(crate) fn server_key_index(&self) -> Option<u32> { self.auth.peer_key_index }

    fn send_logical(&self, inner: &LogiConnInnerFrame, keys: Option<&DirectionalD2dKeys>) -> Vec<u8> {
        let outer = encode_protocol_miconnect_frame(
            self.auth.local_id, self.auth.peer_id.unwrap(), self.auth.logi_conn_id, inner, keys,
        ).unwrap();
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer).unwrap()
    }

    pub(crate) fn consume_notification(&mut self, packet: &[u8]) -> Vec<Vec<u8>> {
        let tp = decode_trans_packet(packet).unwrap();
        if tp.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL { return Vec::new(); }
        let mut responses = Vec::new();
        for logical in decode_miconnect_frame(tp.payload).unwrap().frame_v0.unwrap().logi_conn_frames {
            let peer_id = u8::try_from(logical.local_id).unwrap();
            assert_ne!(peer_id, 0);
            assert_eq!(logical.remote_id, u32::from(self.auth.local_id));
            assert_eq!(logical.logi_conn_id, self.auth.logi_conn_id);
            if let Some(expected) = self.auth.peer_id { assert_eq!(peer_id, expected); }
            self.auth.peer_id = Some(peer_id);
            let inner = decode_protocol_logical_frame(&logical, self.auth.keys.as_ref()).unwrap();
            match inner.frame.unwrap() {
                Frame::SyncInfo(sync) => {
                    assert!(sync.uid_feature.unwrap().matches_account_uid(&self.identity.uid));
                }
                Frame::AuthHandshake(auth) => {
                    self.auth.peer_key_index = Some(auth.key_index);
                    if let Some(reply) = self.auth.handshake.handle_server_payload(&auth.data).unwrap() {
                        let frame = auth_handshake_inner_frame(AuthHandshakeFrame {
                            key_index: self.auth.local_key_index, data: reply,
                        });
                        responses.push(self.send_logical(&frame, None));
                    }
                    if self.auth.handshake.phase() == SameAccountClientPhase::Complete {
                        self.auth.keys = Some(DirectionalD2dKeys::from_shared_session_key(
                            self.auth.handshake.session_key().unwrap(),
                        ));
                        responses.push(self.send_logical(
                            &crate::session::ble_business::message_center_request(self.further_confirm), self.keys(),
                        ));
                    }
                }
                Frame::Response(response) => {
                    assert!(logical.encrypt);
                    assert_eq!(response.status, 0);
                    if self.further_confirm {
                        let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                            status: 0, private_data: Vec::new(), first_sequence: 0, options: None,
                        });
                        responses.push(self.send_logical(&ack, self.keys()));
                    }
                    self.connected = true;
                }
                _ => panic!("测试对端收到未知逻辑阶段"),
            }
        }
        responses
    }
}

pub(crate) fn fixture_local_info(profile: &LinuxDeviceProfile, identity: &DeviceIdentity) -> TrustedDeviceInfoFrame {
    TrustedDeviceInfoFrame {
        device_id: profile.device_id_short_hex(),
        device_id_short: profile.device_id_short_hex(),
        device_name: "测试设备".into(),
        origin_account_id: identity.uid.clone(),
        adv_key: vec![7; 32],
        trusted_group: Some(TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential: build_same_account_certificate_credential(identity).unwrap(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn candidate() -> KeyCandidate {
    let authority = TestAuthority::new();
    let (_, identity) = authority.identity("fixture-account");
    let peer = verify_xiaomi_leaf_at(
        &identity.leaf_certificate_der().unwrap(), &identity.level2_certificate_der().unwrap(),
        crate::util::clock::unix_seconds(),
    ).unwrap();
    (
        DirectionalD2dKeys::from_shared_session_key([7; 32]),
        1,
        AuthenticatedPeer::from_credential(TrustedPeerCredential::from_verified(&peer)).unwrap(),
    )
}

#[test]
fn authenticated_payload_is_scoped_to_platform_connection_and_generation() {
    let candidate = candidate();
    let routes = AuthorizedRoutes::default();
    let body = encode_typed_module_payload(PayloadModule::MessageCenter, &[1, 2, 3]).unwrap();
    let frame = encode_connected_module_payload_v2(3, &body, &candidate.0).unwrap();
    let kind = TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
    assert!(routes.decode("fixture-peer-a", 1, kind, &frame).is_none());
    assert!(routes.bind("fixture-peer-a", 1, 3, 4, 1, &candidate));
    let (authorized, decoded) = routes.decode("fixture-peer-a", 1, kind, &frame).unwrap();
    assert_eq!(decoded, body);
    assert!(routes.decode("fixture-peer-b", 1, kind, &frame).is_none());
    assert!(routes.decode("fixture-peer-a", 2, kind, &frame).is_none());
    let plaintext_business = encode_phys_reuse_payload_v2(3, false, &body).unwrap();
    assert!(routes.decode("fixture-peer-a", 1, kind, &plaintext_business).is_none());
    let control = encode_typed_module_payload(PayloadModule::Networking, &[1, 2, 3]).unwrap();
    let control_frame = encode_connected_module_payload_v2(3, &control, &candidate.0).unwrap();
    assert_eq!(routes.decode("fixture-peer-a", 1, kind, &control_frame).unwrap().1, control);

    // 即使同一元组再次绑定，也必须使上一轮的回调凭据失效。
    assert!(routes.bind("fixture-peer-a", 1, 3, 4, 1, &candidate));
    assert!(!routes.is_current("fixture-peer-a", &authorized, 1));
    routes.revoke("fixture-peer-a", Some(1));
    assert!(routes.decode("fixture-peer-a", 1, kind, &frame).is_none());
}

#[test]
fn gatt_real_certificate_then_quick_reconnect_accepts_only_authentic_message_center() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("ble-auth-fixture-{}", uuid::Uuid::new_v4()));
    let stop = StopToken::default();
    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&root), &server_identity, stop.clone(),
    ).unwrap();
    let local_info = fixture_local_info(&server_profile, &server_identity);
    let p2p = P2pPolicy::default();
    let mut session = GattAuthSession::new(1);
    let mut peer = GattTestPeer::new(client_identity.clone(), true);
    let mut requests = VecDeque::from([peer.initial_packet()]);
    let mut route = None;
    let mut flights = 0;
    while let Some(request) = requests.pop_front() {
        flights += 1;
        assert!(flights < 16);
        let output = session.process("fixture-connection", &request, &server_identity, &local_info, &mut stores, &p2p, &stop).unwrap();
        assert!(output.payload.is_none());
        if let Some(authenticated) = output.authenticated {
            assert!(route.is_none());
            route = Some(authenticated);
        }
        for (notification, _) in output.notifications {
            requests.extend(peer.consume_notification(&notification));
        }
    }
    assert!(peer.connected());
    let route = route.expect("完成证书认证及加密 ResponseAck 才可绑定");
    assert_eq!(route.peer.credential.did, client_identity.did);
    assert_eq!(route.conn_id, peer.conn_id());
    let body = encode_typed_module_payload(PayloadModule::MessageCenter, b"fixture-body").unwrap();
    let payload = encode_connected_module_payload_v2(route.local_id, &body, peer.keys().unwrap()).unwrap();
    let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap();
    let output = session.process("fixture-connection", &packet, &server_identity, &local_info, &mut stores, &p2p, &stop).unwrap();
    assert_eq!(output.payload.unwrap().1, body);
    assert!(session.process("fixture-other", &packet, &server_identity, &local_info, &mut stores, &p2p, &stop).unwrap().payload.is_none());
    session.revoke_connection("fixture-connection");
    assert!(!session.is_current("fixture-connection", &route));
    assert!(session.process("fixture-connection", &packet, &server_identity, &local_info, &mut stores, &p2p, &stop).unwrap().payload.is_none());

    // 快速连接来自刚刚真正认证并持久化的 D2D 记录，既不注入虚构身份也不跳过认证。
    let Frame::Request(request) = crate::session::ble_business::message_center_request(false).frame.unwrap() else { unreachable!() };
    let quick = encode_client_subroute_open(
        5, 901, peer.server_key_index().unwrap(), &client_identity.uid,
        &fixture_local_info(&client_profile, &client_identity), request,
        peer.keys().unwrap(),
    ).unwrap();
    let quick_packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &quick).unwrap();
    let output = session.process("fixture-reconnect", &quick_packet, &server_identity, &local_info, &mut stores, &p2p, &stop).unwrap();
    let quick_route = output.authenticated.expect("已验证快速连接建立根线路");
    assert_eq!(quick_route.peer.credential.did, client_identity.did);
    assert_eq!(quick_route.service_name.as_deref(), Some(MESSAGE_CENTER_SYNC_SERVICE));
    assert_eq!(quick_route.peer_id, 5);
    stop.request_stop();
    assert!(session.process("fixture-reconnect", &packet, &server_identity, &local_info, &mut stores, &p2p, &stop).is_err());
    let _ = std::fs::remove_dir_all(root);
}
