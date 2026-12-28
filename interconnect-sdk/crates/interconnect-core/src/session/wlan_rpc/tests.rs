mod inbound_fallback;
mod local_close_reap;
mod p2p_upgrade_tests;

use super::*;
use crate::{
    channel_rpc::ChannelRpcServer,
    service_contract::registry::WlanChannelProfile,
    session::shared_routes::send_subroute_accept_response_with_upgrade,
    transport::p2p::P2P_MEDIUM_TYPE,
    wire::{
        logical_channel::{encode_connected_payload_v2, encode_protocol_miconnect_frame},
        netbus_frame::{
            request_inner_frame, response_ack_inner_frame, upgrade_inner_frame,
            LogiConnResponseAckFrame, LogiConnServerQueryFrame, LogiConnUpgradeFrame,
        },
    },
};

/// 为测试端 `auth` 分配 `N` 个不与本端根线路 `route_ids().0` 冲突的非零子路由 `local_id`。
fn test_subroute_local_ids<const N: usize>(auth: &AuthenticatedWlan) -> [u8; N] {
    let root_local = auth.route_ids().0;
    let mut iter = (1..=u8::MAX).filter(|&id| id != root_local);
    std::array::from_fn(|_| iter.next().expect("测试子路由 local_id 耗尽"))
}

/// 按 `auth` 记录的对端根线路 `route_ids().1` 分配 `N` 个不冲突的模拟对端子路由 `peer_id`。
fn test_peer_subroute_ids<const N: usize>(auth: &AuthenticatedWlan) -> [u8; N] {
    let root_peer = auth.route_ids().1;
    let mut iter = (1..=u8::MAX).filter(|&id| id != root_peer);
    std::array::from_fn(|_| iter.next().expect("测试对端子路由 peer_id 耗尽"))
}

/// 分配 `N` 个从 `base` 起递增且不与根线路 `route_ids().2` 冲突的非零 `logi_conn_id`。
fn test_subroute_conn_ids<const N: usize>(auth: &AuthenticatedWlan, base: u32) -> [u32; N] {
    let root_conn = auth.route_ids().2;
    let mut iter = (base..=u32::MAX).filter(|&id| id != 0 && id != root_conn);
    std::array::from_fn(|_| iter.next().expect("测试子路由 logi_conn_id 耗尽"))
}
use crate::{
    channel_rpc::{receive_encrypted_business_packet_with_fallback, send_encrypted_packet,
        unwrap_packet_bytes, wrap_packet_bytes},
    identity::{bootstrap::BootstrapPaths, cert_enrol::{local_test_identity::TestAuthority, DeviceIdentity}},
    netbus::session_registry::{PluginRoutes, RoutePolicy},
    sdk::{ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceSpec, TrustPolicy},
    session::{identity::IdentityStores, wlan_auth::{accept_authenticated, connect_authenticated}},
    transport::p2p::P2pPolicy,
    wire::{kcp::XiaomiKcpListener, sync_frame::{build_same_account_certificate_credential, TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE}},
};
use std::thread;

const SERVICE: &str = "fixture.pkg:fixture-rpc";

fn local_info(identity: &DeviceIdentity) -> TrustedDeviceInfoFrame {
    TrustedDeviceInfoFrame {
        trusted_group: Some(TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential: build_same_account_certificate_credential(identity).unwrap(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct FixtureHandler;
impl RpcChannelHandler for FixtureHandler {
    fn on_message(&self, _: &ChannelContext, _: &[u8]) -> Result<Vec<Vec<u8>>> {
        unreachable!("逻辑协商不得直接调用业务处理器");
    }
}

fn registry(medium: MediumPolicy) -> ServiceRegistry {
    let registry = ServiceRegistry::default();
    registry.register_rpc(ServiceSpec {
        canonical_name: SERVICE.into(),
        aliases: vec![],
        capability_mask: 0,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::SameAccount,
            medium_policy: medium,
            idle_timeout: Duration::from_secs(30),
        },
        mdns_extensions: vec![],
    }, Arc::new(FixtureHandler)).unwrap();
    registry
}

#[test]
fn outbound_timeout_reserves_fallback_time_without_changing_inbound_or_wire_timeout() {
    let registry = registry(MediumPolicy::WlanOnly);
    assert_eq!(open_timeout(&registry, SERVICE, ChannelDirection::Outbound), Duration::from_secs(30));
    registry.set_wlan_profile(SERVICE, crate::sdk::WlanChannelProfile {
        outbound_open_timeout: Duration::from_secs(10),
        wire_timeout_ms: 20_000,
        ..Default::default()
    }).unwrap();
    assert_eq!(open_timeout(&registry, SERVICE, ChannelDirection::Outbound), Duration::from_secs(10));
    assert_eq!(open_timeout(&registry, SERVICE, ChannelDirection::Inbound), Duration::from_secs(30));
    assert_eq!(registry.wlan_profile(SERVICE).unwrap().wire_timeout_ms, 20_000);
    assert!(registry.set_wlan_profile(SERVICE, crate::sdk::WlanChannelProfile {
        outbound_open_timeout: Duration::ZERO,
        ..Default::default()
    }).is_err());
}

fn poll_job(
    session: &mut WlanRpcSession, auth: &mut AuthenticatedWlan, identity: &DeviceIdentity,
    registry: &ServiceRegistry, mut pending: Vec<PendingPluginChannel>, stop: &StopToken,
) -> NegotiatedRpc {
    let info = local_info(identity);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let jobs = session.poll(auth, &identity.uid, &info, registry, std::mem::take(&mut pending), stop).unwrap();
        if let Some(job) = jobs.into_iter().next() {
            return job;
        }
        assert!(Instant::now() < deadline, "RPC 逻辑路由协商超时");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn real_authenticated_wlan_opens_encrypted_rpc_socket() {
    authenticated_wlan_roundtrip(0x10, false, true);
}

#[test]
fn registered_alternate_wire_trust_preserves_authenticated_socket_and_confirmation() {
    authenticated_wlan_roundtrip(0x28, true, true);
}

#[test]
fn registered_no_further_confirmation_route_opens_data_socket_after_authenticated_response() {
    authenticated_wlan_roundtrip(0x30, true, false);
}

fn roundtrip_registry(trust_level: u32, compatible: bool, further_confirm: bool) -> ServiceRegistry {
    let registry = registry(MediumPolicy::WlanOnly);
    registry.set_wlan_profile(SERVICE, crate::sdk::WlanChannelProfile {
        allowed_wire_trust_levels: vec![0x10, trust_level],
        platform_type: 2,
        compatible_socket_response: compatible,
        further_confirm,
        wire_timeout_ms: if further_confirm { 10_000 } else { 15_000 },
        ..Default::default()
    }).unwrap();
    registry
}

fn authenticated_wlan_roundtrip(trust_level: u32, compatible: bool, further_confirm: bool) {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-rpc-loopback-{}", uuid::Uuid::new_v4()));
    let server_directory = root.join("server");
    let client_directory = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_directory), &server_identity, server_stop.clone(),
        ).unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(socket, &server_identity, &server_profile, "测试服务端",
            &mut stores, &P2pPolicy::default(), &server_stop, Duration::from_secs(5)).unwrap();
        let mut session = WlanRpcSession::new(&auth);
        let job = poll_job(&mut session, &mut auth, &server_identity, &roundtrip_registry(trust_level, compatible, further_confirm),
            Vec::new(), &server_stop);
        assert_eq!(job.service_name, SERVICE);
        assert_eq!(job.direction, ChannelDirection::Inbound);
        assert_eq!(job.trust_level, trust_level);
        assert!(job.sender.is_none());
        let mut data = job.job.complete(&server_stop).unwrap();
        let message = receive_encrypted_business_packet_with_fallback(
            &mut data.session, &data.transport_key, None, Duration::from_secs(5)).unwrap();
        assert_eq!(unwrap_packet_bytes(&message).unwrap(), b"fixture request");
        send_encrypted_packet(&mut data.session, &data.transport_key, &wrap_packet_bytes(b"fixture response").unwrap()).unwrap();
        data.session.wait_send_drained(Duration::from_secs(2)).unwrap();
        let alive = job.alive;
        drop(session);
        assert!(!alive.load(Ordering::Acquire));
    });
    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_directory), &client_identity, client_stop.clone(),
    ).unwrap();
    let mut auth = connect_authenticated(endpoint, &client_identity, &client_profile, "测试客户端",
        &mut stores, &P2pPolicy::default(), &client_stop, Duration::from_secs(5)).unwrap();
    let peer = auth.peer_identity().unwrap();
    let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
    let sender = routes.register(&peer.short_id.to_string(), SERVICE);
    let expected_lease = sender.sender().lease_id();
    sender.sender().send(b"fixture request".to_vec()).unwrap();
    let mut session = WlanRpcSession::new(&auth);
    let job = poll_job(&mut session, &mut auth, &client_identity, &roundtrip_registry(trust_level, compatible, further_confirm),
        vec![PendingPluginChannel { service_name: SERVICE.into(), sender, wire_trust: Some(trust_level) }], &client_stop);
    assert_eq!(job.service_name, SERVICE);
    assert_eq!(job.direction, ChannelDirection::Outbound);
    assert_eq!(job.trust_level, trust_level);
    assert!(matches!(session.take_route_events().as_slice(), [EngineEvent::LogicalChannelConfirmed { service_name, trust_level: value, lease_id, .. }] if service_name == SERVICE && *value == trust_level && *lease_id == expected_lease));
    let pending = job.sender.unwrap().take_pending();
    let (mut data, fallback) = job.job.complete_with_fallback(&client_stop).unwrap();
    assert_eq!(fallback.is_some(), compatible);
    send_encrypted_packet(&mut data.session, &data.transport_key, &wrap_packet_bytes(&pending[0]).unwrap()).unwrap();
    let message = receive_encrypted_business_packet_with_fallback(
        &mut data.session, &data.transport_key, None, Duration::from_secs(5)).unwrap();
    assert_eq!(unwrap_packet_bytes(&message).unwrap(), b"fixture response");
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn wire_profile_override_never_changes_certificate_admission() {
    let registry = registry(MediumPolicy::WlanOnly);
    let mut profile = registry.wlan_profile(SERVICE).unwrap();
    assert!(profile.wire_trust(Some(0x28)).is_err());
    profile.allowed_wire_trust_levels.push(0x28);
    registry.set_wlan_profile(SERVICE, profile.clone()).unwrap();
    assert_eq!(registry.wlan_profile(SERVICE).unwrap().wire_trust(Some(0x28)).unwrap(), 0x28);
    assert!(registry.admitted_spec(SERVICE, AuthenticatedTrust::D2d, MediumKind::Wlan).is_err());
    profile.allowed_wire_trust_levels.push(0);
    assert!(registry.set_wlan_profile(SERVICE, profile).is_err());
}

#[test]
fn wlan_admission_requires_enabled_service_and_compatible_medium() {
    let registry = registry(MediumPolicy::BleOnly);
    assert!(registry.admitted_spec(SERVICE, AuthenticatedTrust::SameAccount, MediumKind::Wlan).is_err());
    assert!(registry.admitted_spec(SERVICE, AuthenticatedTrust::D2d, MediumKind::Ble).is_err());
    assert!(registry.admitted_spec(SERVICE, AuthenticatedTrust::SameAccount, MediumKind::Ble).is_ok());
    registry.set_enabled(SERVICE, false).unwrap();
    assert!(registry.admitted_spec(SERVICE, AuthenticatedTrust::SameAccount, MediumKind::Ble).is_err());
    assert!(registry.admitted_spec("fixture-unknown", AuthenticatedTrust::SameAccount, MediumKind::Ble).is_err());
}

#[test]
fn credential_is_bound_to_already_authenticated_certificate_identity() {
    let authority = TestAuthority::new();
    let (_, identity) = authority.identity("fixture-account");
    let (_, other) = authority.identity("fixture-account");
    let peer = crate::identity::x509::verify_xiaomi_leaf_at(
        &identity.leaf_certificate_der().unwrap(), &identity.level2_certificate_der().unwrap(),
        crate::util::clock::unix_seconds(),
    ).unwrap();
    let credential = local_info(&identity).trusted_group.unwrap().encode_to_vec();
    assert!(crate::session::quick_auth::validate_peer_credential(&credential, &peer, true).is_ok());
    let other_credential = local_info(&other).trusted_group.unwrap().encode_to_vec();
    assert!(crate::session::quick_auth::validate_peer_credential(&other_credential, &peer, true).is_err());

    let malformed_certificate = TrustedGroupInfoFrame {
        trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
        same_account_credential: crate::wire::sync_frame::CredentialFeatureFrame {
            credential_type: crate::wire::sync_frame::CERTIFICATE_CREDENTIAL_TYPE,
            ..Default::default()
        }.encode_to_vec(),
        ..Default::default()
    }.encode_to_vec();
    assert!(crate::session::quick_auth::validate_peer_credential(&malformed_certificate, &peer, false).is_err());
}

#[test]
fn validate_sync_rejects_zero_selector_wrong_account_and_tampered_cred() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let stop = StopToken::default();
    let root = std::env::temp_dir().join(format!("sdk-sync-reject-{}", uuid::Uuid::new_v4()));
    let server_dir = root.join("server");
    let client_dir = root.join("client");
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_dir), &server_identity, stop.clone(),
            ).unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            accept_authenticated(
                socket, &server_identity, &server_profile, "测试服务端",
                &mut stores, &P2pPolicy::default(), &stop, Duration::from_secs(5),
            ).unwrap()
        });
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_dir), &client_identity, stop.clone(),
        ).unwrap();
        let auth = connect_authenticated(
            endpoint, &client_identity, &client_profile, "测试客户端",
            &mut stores, &P2pPolicy::default(), &stop, Duration::from_secs(5),
        ).unwrap();
        let server_auth = server.join().unwrap();

        let valid_psk = TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential: crate::wire::sync_frame::CredentialFeatureFrame {
                credential_type: 1,
                psk_credential: vec![1, 2, 3, 4],
                ..Default::default()
            }.encode_to_vec(),
            ..Default::default()
        }.encode_to_vec();
        let sealed = server_auth.keys().seal_outbound(&valid_psk).unwrap();
        let uid = Some(crate::wire::netbus_frame::UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap());

        let base = LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: auth.key_indices().0,
            service_name: SERVICE.into(),
            uid_feature: uid.clone(),
            encrypted_cred: sealed.clone(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        };
        assert!(subroute_auth::validate_reciprocal_sync(auth.keys(), auth.peer(), &client_identity.uid, &base).is_ok());

        let mut zero_key = base.clone();
        zero_key.device_key = 0;
        assert!(subroute_auth::validate_reciprocal_sync(auth.keys(), auth.peer(), &client_identity.uid, &zero_key).is_err());

        let mut wrong_account = base.clone();
        wrong_account.uid_feature = Some(
            crate::wire::netbus_frame::UidFeatureInfo::for_account_uid("fixture-other-account").unwrap(),
        );
        assert!(subroute_auth::validate_reciprocal_sync(auth.keys(), auth.peer(), &client_identity.uid, &wrong_account).is_err());

        let mut tampered_cred = base;
        tampered_cred.encrypted_cred[0] ^= 0xff;
        assert!(subroute_auth::validate_reciprocal_sync(auth.keys(), auth.peer(), &client_identity.uid, &tampered_cred).is_err());
    });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn hyperos_reciprocal_sync_with_alternate_key_selector_and_trust_level_succeeds() {
    reciprocal_sync_roundtrip(false);
}

#[test]
fn typed_wlan_route_preserves_certificate_kind_and_separate_application_fields() {
    reciprocal_sync_roundtrip(true);
}

fn reciprocal_sync_roundtrip(typed: bool) {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity_with_device_type("fixture-account", if typed { 1 } else { 4 });
    let (client_profile, client_identity) = authority.identity_with_device_type("fixture-account", if typed { 14 } else { 4 });
    let root = std::env::temp_dir().join(format!("sdk-hyperos-sync-{}", uuid::Uuid::new_v4()));
    let server_directory = root.join("server");
    let client_directory = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_directory), &server_identity, server_stop.clone(),
        ).unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket, &server_identity, &server_profile, "测试服务端",
            &mut stores, &P2pPolicy::default(), &server_stop, Duration::from_secs(5),
        ).unwrap();
        let client_selector = auth.key_indices().1;
        let psk_cred = TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential: crate::wire::sync_frame::CredentialFeatureFrame {
                credential_type: 1,
                psk_credential: vec![9, 8, 7, 6],
                ..Default::default()
            }.encode_to_vec(),
            ..Default::default()
        }.encode_to_vec();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut server_opt: Option<(u8, u8, u32, ChannelRpcServer)> = None;
        let mut acked = false;
        while !acked {
            assert!(Instant::now() < deadline, "模拟 HyperOS 服务端等待握手超时");
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    continue;
                }
                for logical in decode_miconnect_frame(pkt.payload).unwrap().frame_v0.unwrap().logi_conn_frames {
                    let inner = decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                    match inner.frame.unwrap() {
                        Frame::SyncInfo(sync) => {
                            let client_local_id = logical.local_id as u8;
                            let conn_id = logical.logi_conn_id;
                            let clear = auth.keys().open_inbound(&sync.field8_unknown).unwrap();
                            let (req, _) = decode_request(&clear).unwrap();
                            if typed {
                                let info = crate::channel_rpc::ChannelUserInfo::decode(req.private_data.as_slice()).unwrap();
                                assert_eq!(sync.service_name, SERVICE);
                                assert_eq!((sync.trust_level, sync.timeout), (48, 15_000));
                                assert_eq!(req.service_name, SERVICE);
                                assert_eq!((req.request_conn_type, req.trust_level, req.timeout), (128, 48, 15_000));
                                assert!(!req.further_confirm);
                                assert_eq!(info.app_id, "fixture.desktop");
                                assert_eq!(info.platform_type, 5);
                                assert_eq!(info.system_data.len(), 29);
                                assert_eq!(&info.system_data[4..8], &21u32.to_be_bytes());
                                assert_eq!(&info.system_data[14..16], &14u16.to_be_bytes());
                            }
                            let rpc_server = ChannelRpcServer::from_connection_private_data(&req.private_data).unwrap();
                            let [server_local_id] = test_subroute_local_ids(&auth);
                            // 模拟真实 HyperOS：remote_id=0、device_key=对端索引、trust_level=0x10、非证书凭据
                            let reciprocal = encode_quick_reciprocal_sync_info(
                                server_local_id,
                                0,
                                conn_id,
                                &server_identity.uid,
                                &sync.service_name,
                                client_selector,
                                &psk_cred,
                                auth.keys(),
                                sync.timeout,
                                0x10,
                            ).unwrap();
                            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal).unwrap();
                            let keys = auth.keys().clone();
                            send_subroute_accept_response_with_upgrade(
                                auth.transport(), server_local_id, client_local_id, conn_id, &keys, None,
                            ).unwrap();
                            server_opt = Some((server_local_id, client_local_id, conn_id, rpc_server));
                        }
                        Frame::ResponseAck(ack) => {
                            assert_eq!(ack.status, 0);
                            acked = true;
                        }
                        _ => {}
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        let (_, client_local_id, _, mut rpc_server) = server_opt.unwrap();
        let response = rpc_server.open_response().unwrap();
        let socket_job = rpc_server.take_socket_job().unwrap();
        let payload = encode_connected_payload_v2(client_local_id, &response, auth.keys()).unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap();
        let mut data = socket_job.accept_until(auth.transport().peer_addr().unwrap().ip(), &server_stop, &AtomicBool::new(true)).unwrap();
        let msg = receive_encrypted_business_packet_with_fallback(
            &mut data.session, &data.transport_key, None, Duration::from_secs(5),
        ).unwrap();
        assert_eq!(unwrap_packet_bytes(&msg).unwrap(), b"fixture ringfind");
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_directory), &client_identity, client_stop.clone(),
    ).unwrap();
    let mut auth = connect_authenticated(
        endpoint, &client_identity, &client_profile, "测试客户端",
        &mut stores, &P2pPolicy::default(), &client_stop, Duration::from_secs(5),
    ).unwrap();
    let peer = auth.peer_identity().unwrap();
    let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
    let sender = routes.register(&peer.short_id.to_string(), SERVICE);
    sender.sender().send(b"fixture ringfind".to_vec()).unwrap();
    let registry = roundtrip_registry(0x30, true, !typed);
    let mut session = if typed {
        let mut profile = registry.wlan_profile(SERVICE).unwrap();
        profile.app_id = Some("fixture.desktop".into());
        profile.platform_type = 5;
        profile.default_wire_trust = 48;
        registry.set_wlan_profile(SERVICE, profile).unwrap();
        WlanRpcSession::with_auth_context(
            &auth, client_identity.clone(), BootstrapPaths::for_data_dir(&client_directory),
        )
    } else {
        WlanRpcSession::new(&auth)
    };
    let job = poll_job(
        &mut session,
        &mut auth,
        &client_identity,
        &registry,
        vec![PendingPluginChannel {
            service_name: SERVICE.into(),
            sender,
            wire_trust: (!typed).then_some(0x30),
        }],
        &client_stop,
    );
    let pending = job.sender.unwrap().take_pending();
    let (mut data, _) = job.job.complete_with_fallback(&client_stop).unwrap();
    send_encrypted_packet(&mut data.session, &data.transport_key, &wrap_packet_bytes(&pending[0]).unwrap()).unwrap();
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn inbound_subroute_accepts_peer_key_selector_and_ignores_late_disconnect() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-inbound-sync-{}", uuid::Uuid::new_v4()));
    let server_directory = root.join("server");
    let client_directory = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_directory), &server_identity, server_stop.clone(),
        ).unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket, &server_identity, &server_profile, "测试服务端",
            &mut stores, &P2pPolicy::default(), &server_stop, Duration::from_secs(5),
        ).unwrap();
        let mut session = WlanRpcSession::new(&auth);
        let job = poll_job(
            &mut session,
            &mut auth,
            &server_identity,
            &roundtrip_registry(0x30, true, false),
            Vec::new(),
            &server_stop,
        );
        assert_eq!(job.service_name, SERVICE);
        assert_eq!(job.direction, ChannelDirection::Inbound);
        assert_eq!(job.trust_level, 0x30);
        let _data = job.job.complete(&server_stop).unwrap();
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_directory), &client_identity, client_stop.clone(),
    ).unwrap();
    let mut auth = connect_authenticated(
        endpoint, &client_identity, &client_profile, "测试客户端",
        &mut stores, &P2pPolicy::default(), &client_stop, Duration::from_secs(5),
    ).unwrap();

    // 先发送一帧针对未知路由且 remote_id != 0 的迟到 Disconnect，确认不会阻断后续建链。
    let [late_local_id, open_local_id] = test_subroute_local_ids(&auth);
    let [late_remote_id] = test_peer_subroute_ids(&auth);
    let [open_conn_id, late_conn_id] = test_subroute_conn_ids(&auth, 88_888);
    let late_disconnect = crate::wire::netbus_frame::disconnect_inner_frame(
        crate::wire::netbus_frame::LogiConnDisconnectFrame {
            status: 0,
            reason: "fixture timeout".into(),
        },
    );
    let late_outer = encode_protocol_miconnect_frame(
        late_local_id,
        late_remote_id,
        late_conn_id,
        &late_disconnect,
        None,
    )
    .unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &late_outer).unwrap();

    // 再以与双方存储键索引都不同的非零选择器发起入站子路由请求。
    let client = ChannelRpcClient::new();
    let request = LogiConnRequestFrame {
        further_confirm: false,
        service_name: SERVICE.into(),
        private_data: client.connection_private_data("fixture.pkg", 2, 2),
        trust_level: 0x30,
        timeout: 10_000,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    };
    let info = local_info(&client_identity);
    let open = encode_client_subroute_open(
        open_local_id,
        open_conn_id,
        777,
        &client_identity.uid,
        &info,
        request,
        auth.keys(),
    ).unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let port_payload = 'wait: loop {
        for msg in auth.poll_messages().unwrap() {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                assert!(encrypted);
                break 'wait auth.keys().open_inbound(body).unwrap();
            }
        }
        assert!(Instant::now() < deadline, "等待服务端端口应答超时");
        thread::sleep(Duration::from_millis(5));
    };
    let (_sock, _) = client.connect_compatible_socket(endpoint.ip(), &port_payload, || true).unwrap();
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rotated_d2d_key_in_store_is_used_for_both_outbound_and_inbound_subroutes() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let (_, other_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-rotated-d2d-{}", uuid::Uuid::new_v4()));
    let server_paths = BootstrapPaths::for_data_dir(&root.join("server"));
    let client_paths = BootstrapPaths::for_data_dir(&root.join("client"));
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();

    let server_paths_thread = server_paths.clone();
    let server_identity_thread = server_identity.clone();
    let client_identity_for_server = client_identity.clone();
    let other_identity_for_server = other_identity.clone();
    let server_stop_thread = server_stop.clone();
    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            server_paths_thread.clone(),
            &server_identity_thread,
            server_stop_thread.clone(),
        )
        .unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket,
            &server_identity_thread,
            &server_profile,
            "测试服务端",
            &mut stores,
            &P2pPolicy::default(),
            &server_stop_thread,
            Duration::from_secs(5),
        )
        .unwrap();

        // 模拟运行期并发 BLE 握手轮换并持久化同一对端的新 D2D 密钥 K2，以及另一台设备的密钥。
        let client_verified = crate::identity::x509::verify_xiaomi_leaf_at(
            &client_identity_for_server.leaf_certificate_der().unwrap(),
            &client_identity_for_server.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap();
        let other_verified = crate::identity::x509::verify_xiaomi_leaf_at(
            &other_identity_for_server.leaf_certificate_der().unwrap(),
            &other_identity_for_server.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap();
        let rotated_key = [0x5a; 32];
        let other_key = [0x6b; 32];
        let mut refreshed = IdentityStores::load_for_generation(
            server_paths_thread.clone(),
            &server_identity_thread,
            server_stop_thread.clone(),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        refreshed
            .record_device_auth(&server_identity_thread, &client_verified, 589, 701, rotated_key)
            .unwrap();
        refreshed
            .record_device_auth(&server_identity_thread, &other_verified, 901, 902, other_key)
            .unwrap();

        // 负例：另一台设备密钥加密的 SyncInfo 绝对不能跨对端匹配解密成功。
        let cross_peer_sync = LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x30,
            device_key: 901,
            service_name: SERVICE.into(),
            uid_feature: Some(
                crate::wire::netbus_frame::UidFeatureInfo::for_account_uid(&server_identity_thread.uid)
                    .unwrap(),
            ),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: DirectionalD2dKeys::from_shared_session_key(other_key)
                .seal_outbound(b"fixture")
                .unwrap(),
        };
        let server_ctx = SubrouteAuthContext {
            identity: server_identity_thread.clone(),
            paths: server_paths_thread.clone(),
        };
        assert!(resolve_inbound_sync(
            &mut auth,
            &server_identity_thread.uid,
            &cross_peer_sync,
            Some(&server_ctx),
            &server_stop_thread,
        )
        .is_err());

        // 虽然物理根会话仍使用旧密钥 K1，WlanRpcSession::with_auth_context 应自动用 K2 解密子路由。
        let mut session = WlanRpcSession::with_auth_context(
            &auth,
            server_identity_thread.clone(),
            server_paths_thread,
        );
        let job = poll_job(
            &mut session,
            &mut auth,
            &server_identity_thread,
            &roundtrip_registry(0x30, true, false),
            Vec::new(),
            &server_stop_thread,
        );
        let mut data = job.job.complete(&server_stop_thread).unwrap();
        let req = receive_encrypted_business_packet_with_fallback(
            &mut data.session,
            &data.transport_key,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(unwrap_packet_bytes(&req).unwrap(), b"fixture rotated req");
        send_encrypted_packet(
            &mut data.session,
            &data.transport_key,
            &wrap_packet_bytes(b"fixture rotated resp").unwrap(),
        )
        .unwrap();
        data.session.wait_send_drained(Duration::from_secs(2)).unwrap();
    });

    let mut stores = IdentityStores::load_for_generation(
        client_paths.clone(),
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
    let server_verified = crate::identity::x509::verify_xiaomi_leaf_at(
        &server_identity.leaf_certificate_der().unwrap(),
        &server_identity.level2_certificate_der().unwrap(),
        crate::util::clock::unix_seconds(),
    )
    .unwrap();
    let rotated_key = [0x5a; 32];
    std::thread::sleep(Duration::from_millis(5));
    stores
        .record_device_auth(&client_identity, &server_verified, 701, 589, rotated_key)
        .unwrap();

    let peer = auth.peer_identity().unwrap();
    let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
    let sender = routes.register(&peer.short_id.to_string(), SERVICE);
    sender.sender().send(b"fixture rotated req".to_vec()).unwrap();

    let mut session =
        WlanRpcSession::with_auth_context(&auth, client_identity.clone(), client_paths);
    let job = poll_job(
        &mut session,
        &mut auth,
        &client_identity,
        &roundtrip_registry(0x30, true, false),
        vec![PendingPluginChannel {
            service_name: SERVICE.into(),
            sender,
            wire_trust: Some(0x30),
        }],
        &client_stop,
    );
    let pending = job.sender.unwrap().take_pending();
    let (mut data, _) = job.job.complete_with_fallback(&client_stop).unwrap();
    send_encrypted_packet(
        &mut data.session,
        &data.transport_key,
        &wrap_packet_bytes(&pending[0]).unwrap(),
    )
    .unwrap();
    let reply = receive_encrypted_business_packet_with_fallback(
        &mut data.session,
        &data.transport_key,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(unwrap_packet_bytes(&reply).unwrap(), b"fixture rotated resp");
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn outbound_subroute_completes_fallback_device_auth_on_zero_key_selector() {
    use crate::auth::chain::{SameAccountServerHandshake, SameAccountServerPhase};
    use crate::wire::netbus_frame::{
        auth_handshake_inner_frame, AuthHandshakeFrame, LogiConnSyncInfoFrame, UidFeatureInfo,
    };

    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let (_, rogue_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-fallback-auth-{}", uuid::Uuid::new_v4()));
    let server_paths = BootstrapPaths::for_data_dir(&root.join("server"));
    let client_paths = BootstrapPaths::for_data_dir(&root.join("client"));
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();

    let server_identity_thread = server_identity.clone();
    let server_stop_thread = server_stop.clone();
    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            server_paths,
            &server_identity_thread,
            server_stop_thread.clone(),
        )
        .unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        let mut auth = accept_authenticated(
            socket,
            &server_identity_thread,
            &server_profile,
            "测试服务端",
            &mut stores,
            &P2pPolicy::default(),
            &server_stop_thread,
            Duration::from_secs(5),
        )
        .unwrap();

        let mut server_hs =
            SameAccountServerHandshake::new(server_identity_thread.clone(), Vec::new(), None)
                .unwrap();
        let [server_local_id] = test_subroute_local_ids(&auth);
        let server_key_index = 999u32;
        let mut client_local_id = 0u8;
        let mut conn_id = 0u32;
        let mut derived_keys: Option<DirectionalD2dKeys> = None;
        let mut rpc_server: Option<ChannelRpcServer> = None;
        let mut saw_ack = false;
        let mut saw_port_req = false;

        let deadline = Instant::now() + Duration::from_secs(6);
        while !(saw_ack && saw_port_req) {
            assert!(Instant::now() < deadline, "模拟手机端回退认证超时");
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                match pkt.data_type {
                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                        for logical in decode_miconnect_frame(pkt.payload)
                            .unwrap()
                            .frame_v0
                            .unwrap()
                            .logi_conn_frames
                        {
                            if logical.logi_conn_id == auth.route_ids().2 {
                                continue;
                            }
                            let decode_key = derived_keys.as_ref().unwrap_or_else(|| auth.keys());
                            let inner = decode_protocol_logical_frame(&logical, Some(decode_key))
                                .unwrap();
                            match inner.frame.unwrap() {
                                Frame::SyncInfo(_) => {
                                    client_local_id = logical.local_id as u8;
                                    conn_id = logical.logi_conn_id;
                                    // 手机不认可旧密钥，回复 device_key == 0 触发回退握手。
                                    let sync = crate::wire::netbus_frame::sync_info_inner_frame(
                                        LogiConnSyncInfoFrame {
                                            timeout: 10_000,
                                            trust_level: 0x30,
                                            device_key: 0,
                                            service_name: String::new(),
                                            uid_feature: Some(
                                                UidFeatureInfo::for_account_uid(
                                                    &server_identity_thread.uid,
                                                )
                                                .unwrap(),
                                            ),
                                            encrypted_cred: Vec::new(),
                                            field7_unknown: 0,
                                            field8_unknown: Vec::new(),
                                        },
                                    );
                                    let outer = encode_protocol_miconnect_frame(
                                        server_local_id,
                                        client_local_id,
                                        conn_id,
                                        &sync,
                                        None,
                                    )
                                    .unwrap();
                                    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                                        .unwrap();
                                }
                                Frame::AuthHandshake(hs_frame) => {
                                    let reply_data =
                                        server_hs.handle_client_payload(&hs_frame.data).unwrap();
                                    let reply = auth_handshake_inner_frame(AuthHandshakeFrame {
                                        key_index: server_key_index,
                                        data: reply_data,
                                    });
                                    let outer = encode_protocol_miconnect_frame(
                                        server_local_id,
                                        client_local_id,
                                        conn_id,
                                        &reply,
                                        None,
                                    )
                                    .unwrap();
                                    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                                        .unwrap();
                                    if server_hs.phase() == SameAccountServerPhase::Complete {
                                        derived_keys = Some(
                                            DirectionalD2dKeys::from_shared_session_key(
                                                server_hs.session_key().unwrap(),
                                            ),
                                        );
                                    }
                                }
                                Frame::Request(req) => {
                                    assert!(logical.encrypt);
                                    rpc_server = Some(
                                        ChannelRpcServer::from_connection_private_data(
                                            &req.private_data,
                                        )
                                        .unwrap(),
                                    );
                                    send_subroute_accept_response_with_upgrade(
                                        auth.transport(),
                                        server_local_id,
                                        client_local_id,
                                        conn_id,
                                        derived_keys.as_ref().unwrap(),
                                        None,
                                    )
                                    .unwrap();
                                }
                                Frame::ResponseAck(ack) => {
                                    assert!(logical.encrypt);
                                    assert_eq!(ack.status, 0);
                                    saw_ack = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                        let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                        assert!(encrypted);
                        let clear = derived_keys.as_ref().unwrap().open_inbound(body).unwrap();
                        let proto = crate::channel_rpc::decode_channel_protocol(&clear).unwrap();
                        assert_eq!(
                            proto.protocol_type,
                            crate::channel_rpc::CHANNEL_PROTOCOL_REQUEST_PEER_PORT
                        );
                        saw_port_req = true;
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        let mut rpc_server = rpc_server.unwrap();
        let response = rpc_server.open_response().unwrap();
        let socket_job = rpc_server.take_socket_job().unwrap();
        let payload = encode_connected_payload_v2(
            client_local_id,
            &response,
            derived_keys.as_ref().unwrap(),
        )
        .unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap();
        let mut data = socket_job
            .accept_until(
                auth.transport().peer_addr().unwrap().ip(),
                &server_stop_thread,
                &AtomicBool::new(true),
            )
            .unwrap();
        let req = receive_encrypted_business_packet_with_fallback(
            &mut data.session,
            &data.transport_key,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(unwrap_packet_bytes(&req).unwrap(), b"fixture fallback ring");
        send_encrypted_packet(
            &mut data.session,
            &data.transport_key,
            &wrap_packet_bytes(b"fixture fallback ok").unwrap(),
        )
        .unwrap();
        data.session.wait_send_drained(Duration::from_secs(2)).unwrap();
    });

    let mut stores = IdentityStores::load_for_generation(
        client_paths.clone(),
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
    let initial_d2d_count = IdentityStores::load_for_generation(
        client_paths.clone(),
        &client_identity,
        client_stop.clone(),
    )
    .unwrap()
    .d2d_keys
    .len();

    // 安全负例：回退握手若由非当前物理会话对端的另一张证书完成，必须拒绝且不得落盘。
    let rogue_ctx = SubrouteAuthContext {
        identity: client_identity.clone(),
        paths: client_paths.clone(),
    };
    let (mut rogue_fallback, client_first) =
        subroute_auth::FallbackAuthState::start(&client_identity, 1, 2, 77).unwrap();
    let client_first_frame =
        decode_miconnect_frame(&client_first).unwrap().frame_v0.unwrap().logi_conn_frames[0]
            .clone();
    let Frame::AuthHandshake(client_notify) =
        crate::wire::netbus_frame::decode_logi_conn_inner_frame(&client_first_frame.data)
            .unwrap()
            .frame
            .unwrap()
    else {
        unreachable!()
    };
    let mut rogue_server = SameAccountServerHandshake::new(rogue_identity, Vec::new(), None).unwrap();
    let s1 = rogue_server.handle_client_payload(&client_notify.data).unwrap();
    let (c2_opt, _) = rogue_fallback
        .advance(
            AuthHandshakeFrame { key_index: 55, data: s1 },
            auth.peer(),
            (1, 2, 77),
            &rogue_ctx,
            &client_stop,
        )
        .unwrap();
    let Frame::AuthHandshake(c2_frame) = crate::wire::netbus_frame::decode_logi_conn_inner_frame(
        &decode_miconnect_frame(&c2_opt.unwrap()).unwrap().frame_v0.unwrap().logi_conn_frames[0]
            .data,
    )
    .unwrap()
    .frame
    .unwrap() else {
        unreachable!()
    };
    let s2 = rogue_server.handle_client_payload(&c2_frame.data).unwrap();
    assert!(rogue_fallback
        .advance(
            AuthHandshakeFrame { key_index: 55, data: s2 },
            auth.peer(),
            (1, 2, 77),
            &rogue_ctx,
            &client_stop,
        )
        .is_err());

    let peer = auth.peer_identity().unwrap();
    let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
    let sender = routes.register(&peer.short_id.to_string(), SERVICE);
    sender.sender().send(b"fixture fallback ring".to_vec()).unwrap();

    let mut session =
        WlanRpcSession::with_auth_context(&auth, client_identity.clone(), client_paths.clone());
    let job = poll_job(
        &mut session,
        &mut auth,
        &client_identity,
        &roundtrip_registry(0x30, true, true),
        vec![PendingPluginChannel {
            service_name: SERVICE.into(),
            sender,
            wire_trust: Some(0x30),
        }],
        &client_stop,
    );
    let pending = job.sender.unwrap().take_pending();
    let (mut data, _) = job.job.complete_with_fallback(&client_stop).unwrap();
    send_encrypted_packet(
        &mut data.session,
        &data.transport_key,
        &wrap_packet_bytes(&pending[0]).unwrap(),
    )
    .unwrap();
    let reply = receive_encrypted_business_packet_with_fallback(
        &mut data.session,
        &data.transport_key,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(unwrap_packet_bytes(&reply).unwrap(), b"fixture fallback ok");
    server.join().unwrap();

    // 回退握手产生的新 D2D 密钥 (server_key_index = 999) 已持久化至当前账号库。
    let refreshed_stores =
        IdentityStores::load_for_generation(client_paths, &client_identity, client_stop).unwrap();
    assert_eq!(refreshed_stores.d2d_keys.len(), initial_d2d_count + 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn hyperos_outbound_empty_reciprocal_service_and_plain_v2_port_response_succeed() {
    use crate::wire::netbus_frame::{
        encode_phys_reuse_payload_v2, sync_info_inner_frame, LogiConnSyncInfoFrame, UidFeatureInfo,
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
    };

    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-hyperos-plain-port-{}", uuid::Uuid::new_v4()));
    let server_directory = root.join("server");
    let client_directory = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let server_uid = server_identity.uid.clone();

    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_directory),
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
        let client_selector = auth.key_indices().1;
        let psk_cred = TrustedGroupInfoFrame {
            trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
            same_account_credential: crate::wire::sync_frame::CredentialFeatureFrame {
                credential_type: 1,
                psk_credential: vec![4, 3, 2, 1],
                ..Default::default()
            }
            .encode_to_vec(),
            ..Default::default()
        }
        .encode_to_vec();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut server_opt: Option<(u8, ChannelRpcServer)> = None;
        let mut acked = false;
        while !acked {
            assert!(Instant::now() < deadline, "模拟 HyperOS 服务端等待握手超时");
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    continue;
                }
                for logical in decode_miconnect_frame(pkt.payload)
                    .unwrap()
                    .frame_v0
                    .unwrap()
                    .logi_conn_frames
                {
                    let inner = decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                    match inner.frame.unwrap() {
                        Frame::SyncInfo(sync) => {
                            let client_local_id = logical.local_id as u8;
                            let conn_id = logical.logi_conn_id;
                            let clear = auth.keys().open_inbound(&sync.field8_unknown).unwrap();
                            let (req, _) = decode_request(&clear).unwrap();
                            let rpc_server =
                                ChannelRpcServer::from_connection_private_data(&req.private_data)
                                    .unwrap();
                            // 根线路编号由握手分配，回环服务端的子线路也必须避开它。
                            let server_local_id = WlanRpcSession::new(&auth).local_id().unwrap();
                            // 模拟真实 HyperOS：快速重连回传 SyncInfo 的 service_name 为空串。
                            let reciprocal = encode_quick_reciprocal_sync_info(
                                server_local_id,
                                client_local_id,
                                conn_id,
                                &server_identity.uid,
                                "",
                                client_selector,
                                &psk_cred,
                                auth.keys(),
                                sync.timeout,
                                0x10,
                            )
                            .unwrap();
                            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)
                                .unwrap();
                            let keys = auth.keys().clone();
                            send_subroute_accept_response_with_upgrade(
                                auth.transport(),
                                server_local_id,
                                client_local_id,
                                conn_id,
                                &keys,
                                None,
                            )
                            .unwrap();
                            server_opt = Some((client_local_id, rpc_server));
                        }
                        Frame::ResponseAck(ack) => {
                            assert_eq!(ack.status, 0);
                            acked = true;
                        }
                        _ => {}
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        let (client_local_id, mut rpc_server) = server_opt.unwrap();
        let response = rpc_server.open_response().unwrap();
        let socket_job = rpc_server.take_socket_job().unwrap();
        // 模拟真实 HyperOS：通过 payload-v2 以 encrypted=false 返回 ResponseOfPeerPort。
        let plain_port_payload =
            encode_phys_reuse_payload_v2(client_local_id, false, &response).unwrap();
        send_packet(
            &mut auth,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            &plain_port_payload,
        )
        .unwrap();
        let mut data = socket_job
            .accept_until(
                auth.transport().peer_addr().unwrap().ip(),
                &server_stop,
                &AtomicBool::new(true),
            )
            .unwrap();
        let msg = receive_encrypted_business_packet_with_fallback(
            &mut data.session,
            &data.transport_key,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(unwrap_packet_bytes(&msg).unwrap(), b"fixture mirror open");
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_directory),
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
    let info = local_info(&client_identity);
    let reg = roundtrip_registry(0x30, true, true);

    // 负例 1：快速回传携带非空不匹配服务名时仍应被拒绝，而不能按空服务名放行。
    let bad_sync_sender = routes.register(&peer.short_id.to_string(), SERVICE);
    let mut bad_session = WlanRpcSession::new(&auth);
    bad_session
        .poll(
            &mut auth,
            &client_identity.uid,
            &info,
            &reg,
            vec![PendingPluginChannel {
                service_name: SERVICE.into(),
                sender: bad_sync_sender,
                wire_trust: Some(0x30),
            }],
            &client_stop,
        )
        .unwrap();
    let (bad_conn_id, bad_local_id) = bad_session
        .routes
        .iter()
        .map(|(&id, route)| (id, route.local_id))
        .next()
        .unwrap();
    let wrong_cred = TrustedGroupInfoFrame {
        trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
        same_account_credential: crate::wire::sync_frame::CredentialFeatureFrame {
            credential_type: 1,
            psk_credential: vec![4, 3, 2, 1],
            ..Default::default()
        }
        .encode_to_vec(),
        ..Default::default()
    }
    .encode_to_vec();
    let peer_side_keys = DirectionalD2dKeys {
        outbound: auth.keys().inbound.clone(),
        inbound: auth.keys().outbound.clone(),
    };
    let wrong_service_sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: 10_000,
        trust_level: 0x10,
        device_key: auth.key_indices().1,
        service_name: "fixture.pkg:other-service".into(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(&server_uid).unwrap()),
        encrypted_cred: peer_side_keys.seal_outbound(&wrong_cred).unwrap(),
        field7_unknown: 0,
        field8_unknown: Vec::new(),
    });
    // 保持线路编号合法，让负例只验证服务名不匹配。
    let peer_id = (1..=u8::MAX).find(|id| bad_session.peer_id_available(*id)).unwrap();
    let wrong_frame = decode_miconnect_frame(
        &encode_protocol_miconnect_frame(peer_id, bad_local_id, bad_conn_id, &wrong_service_sync, None)
            .unwrap(),
    )
    .unwrap()
    .frame_v0
    .unwrap()
    .logi_conn_frames
    .remove(0);
    let wrong_err = bad_session
        .handle_logical(
            &mut auth,
            &client_identity.uid,
            &info,
            &reg,
            wrong_frame,
            &client_stop,
        )
        .err()
        .expect("非空错误服务名必须被拒绝");
    assert!(
        wrong_err.to_string().contains("回传 SyncInfo 服务或方向不匹配"),
        "unexpected error: {wrong_err:#}"
    );

    // 负例 2：AwaitingPort 阶段收到篡改密文或非法明文帧时仍被拒绝。
    let mut tamper_session = WlanRpcSession::new(&auth);
    let dummy_client = ChannelRpcClient::new();
    tamper_session.routes.insert(
        424242,
        Route {
            local_id: 22,
            peer_id: Some(peer_id),
            service: SERVICE.into(),
            wire_service: SERVICE.into(),
            direction: ChannelDirection::Outbound,
            trust_level: 0x30,
            wire_timeout_ms: 10_000,
            compatible_socket_response: true,
            accept_p2p_upgrade_fallback: false,
            keys: auth.keys().clone(),
            request: None,
            used_fallback_auth: false,
            stage: RouteStage::Handshaking(AuthPhase::AwaitingPort(dummy_client)),
            sender: None,
            lease: None,
            alive: Arc::new(AtomicBool::new(true)),
            opened_at: Instant::now(),
        },
    );
    let mut tampered_cipher =
        encode_connected_payload_v2(22, b"tampered", auth.keys()).unwrap();
    let last = tampered_cipher.len() - 1;
    tampered_cipher[last] ^= 0xff;
    assert!(tamper_session
        .handle_payload(&mut auth, &reg, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &tampered_cipher)
        .is_err());
    let mut bad_plain_route = WlanRpcSession::new(&auth);
    bad_plain_route.routes.insert(
        424243,
        Route {
            local_id: 23,
            peer_id: Some(peer_id),
            service: SERVICE.into(),
            wire_service: SERVICE.into(),
            direction: ChannelDirection::Outbound,
            trust_level: 0x30,
            wire_timeout_ms: 10_000,
            compatible_socket_response: true,
            accept_p2p_upgrade_fallback: false,
            keys: auth.keys().clone(),
            request: None,
            used_fallback_auth: false,
            stage: RouteStage::Handshaking(AuthPhase::AwaitingPort(ChannelRpcClient::new())),
            sender: None,
            lease: None,
            alive: Arc::new(AtomicBool::new(true)),
            opened_at: Instant::now(),
        },
    );
    let malformed_plain = encode_phys_reuse_payload_v2(23, false, b"not-channel-proto").unwrap();
    assert!(bad_plain_route
        .handle_payload(&mut auth, &reg, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &malformed_plain)
        .is_err());

    // 正例：真实协商流程通过。
    let sender = routes.register(&peer.short_id.to_string(), SERVICE);
    sender.sender().send(b"fixture mirror open".to_vec()).unwrap();
    let mut session = WlanRpcSession::new(&auth);
    let job = poll_job(
        &mut session,
        &mut auth,
        &client_identity,
        &reg,
        vec![PendingPluginChannel {
            service_name: SERVICE.into(),
            sender,
            wire_trust: Some(0x30),
        }],
        &client_stop,
    );
    let pending = job.sender.unwrap().take_pending();
    let (mut data, _) = job.job.complete_with_fallback(&client_stop).unwrap();
    send_encrypted_packet(
        &mut data.session,
        &data.transport_key,
        &wrap_packet_bytes(&pending[0]).unwrap(),
    )
    .unwrap();
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn inbound_wlan_subroute_ignores_benign_p2p_server_query_only_when_opted_in() {
    use crate::wire::netbus_frame::{
        encode_logi_conn_inner_frame, request_inner_frame, response_ack_inner_frame,
        sync_info_inner_frame, upgrade_inner_frame, LogiConnResponseAckFrame,
        LogiConnServerAvailableFrame, LogiConnServerQueryFrame, LogiConnSyncInfoFrame,
        LogiConnUpgradeFrame, UidFeatureInfo,
    };

    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-p2p-fallback-{}", uuid::Uuid::new_v4()));
    let server_directory = root.join("server");
    let client_directory = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let client_uid = client_identity.uid.clone();

    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_directory),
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
        let info = local_info(&server_identity);

        // 先构造严格模式注册表（accept_p2p_upgrade_fallback = false）验证负例拒绝。
        let [bad_peer_1, bad_peer_2, bad_peer_3] = test_peer_subroute_ids(&auth);
        let [bad_conn_1, bad_conn_2, bad_conn_3] = test_subroute_conn_ids(&auth, 70_001);
        let strict_registry = roundtrip_registry(0x30, true, false);
        let mut strict_session = WlanRpcSession::new(&auth);
        let rpc_client = ChannelRpcClient::new();
        let p2p_request = LogiConnRequestFrame {
            further_confirm: true,
            service_name: SERVICE.into(),
            private_data: rpc_client.connection_private_data("fixture.pkg", 1, 2),
            trust_level: 0x30,
            timeout: 20_000,
            request_conn_type: 32,
            field7_enabled: true,
            options: vec![0x01, 0x02],
        };
        let query_upgrade = LogiConnUpgradeFrame {
            frame_type: 2,
            server_query: Some(LogiConnServerQueryFrame {
                can_be_client: true,
                can_be_server: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut req_inner = request_inner_frame(p2p_request.clone());
        req_inner.upgrade = Some(query_upgrade.clone());
        let strict_sync = LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: auth.key_indices().0,
            service_name: SERVICE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&client_uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: auth
                .keys()
                .seal_outbound(&encode_logi_conn_inner_frame(&req_inner).unwrap())
                .unwrap(),
        };
        assert!(strict_session
            .accept_route(
                &mut auth,
                &server_identity.uid,
                &info,
                &strict_registry,
                bad_peer_1,
                bad_conn_1,
                strict_sync,
                &server_stop,
            )
            .is_err());

        // 再构造启用 accept_p2p_upgrade_fallback = true 的注册表。
        let fallback_registry = registry(MediumPolicy::WlanOnly);
        fallback_registry
            .set_wlan_profile(
                SERVICE,
                crate::sdk::WlanChannelProfile {
                    allowed_wire_trust_levels: vec![0x10, 0x30],
                    default_wire_trust: 0x30,
                    compatible_socket_response: true,
                    accept_p2p_upgrade_fallback: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut fallback_session = WlanRpcSession::new(&auth);

        // 负例：即使开启回退，也拒绝 ServerAvailable 切网凭证及纯 BLE 介质（2）。
        let mut avail_inner = request_inner_frame(p2p_request.clone());
        avail_inner.upgrade = Some(LogiConnUpgradeFrame {
            frame_type: 1,
            server_available: Some(LogiConnServerAvailableFrame::default()),
            ..Default::default()
        });
        let avail_sync = LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: auth.key_indices().0,
            service_name: SERVICE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&client_uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: auth
                .keys()
                .seal_outbound(&encode_logi_conn_inner_frame(&avail_inner).unwrap())
                .unwrap(),
        };
        assert!(fallback_session
            .accept_route(
                &mut auth,
                &server_identity.uid,
                &info,
                &fallback_registry,
                bad_peer_2,
                bad_conn_2,
                avail_sync,
                &server_stop,
            )
            .is_err());

        let mut ble_only_req = p2p_request;
        ble_only_req.request_conn_type = 2;
        let ble_inner = request_inner_frame(ble_only_req);
        let ble_sync = LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: auth.key_indices().0,
            service_name: SERVICE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&client_uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: auth
                .keys()
                .seal_outbound(&encode_logi_conn_inner_frame(&ble_inner).unwrap())
                .unwrap(),
        };
        assert!(fallback_session
            .accept_route(
                &mut auth,
                &server_identity.uid,
                &info,
                &fallback_registry,
                bad_peer_3,
                bad_conn_3,
                ble_sync,
                &server_stop,
            )
            .is_err());

        // 正例：真实 HyperOS 手机发起 com.xiaomi.mirror:cast 风格入站请求，服务端以 WLAN 接受并交付数据 Socket。
        let job = poll_job(
            &mut fallback_session,
            &mut auth,
            &server_identity,
            &fallback_registry,
            Vec::new(),
            &server_stop,
        );
        assert_eq!(job.service_name, SERVICE);
        assert_eq!(job.direction, ChannelDirection::Inbound);
        assert_eq!(job.trust_level, 0x30);
        let _data = job.job.complete(&server_stop).unwrap();
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_directory),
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

    let client = ChannelRpcClient::new();
    let request = LogiConnRequestFrame {
        further_confirm: true,
        service_name: SERVICE.into(),
        private_data: client.connection_private_data("fixture.pkg", 1, 2),
        trust_level: 0x30,
        timeout: 20_000,
        request_conn_type: 32,
        field7_enabled: true,
        options: vec![0x01, 0x02],
    };
    let mut inner = request_inner_frame(request);
    inner.upgrade = Some(LogiConnUpgradeFrame {
        frame_type: 2,
        server_query: Some(LogiConnServerQueryFrame {
            can_be_client: true,
            can_be_server: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    let info = local_info(&client_identity);
    let credential = info.trusted_group.unwrap().encode_to_vec();
    let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: 10_000,
        trust_level: 0x10,
        device_key: auth.key_indices().1,
        service_name: SERVICE.into(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
        encrypted_cred: auth.keys().seal_outbound(&credential).unwrap(),
        field7_unknown: 0,
        field8_unknown: auth
            .keys()
            .seal_outbound(&crate::wire::netbus_frame::encode_logi_conn_inner_frame(&inner).unwrap())
            .unwrap(),
    });
    let [conn_id] = test_subroute_conn_ids(&auth, 88_990);
    let [client_local_id] = test_subroute_local_ids(&auth);
    let open = encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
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
            for logical in decode_miconnect_frame(pkt.payload)
                .unwrap()
                .frame_v0
                .unwrap()
                .logi_conn_frames
            {
                let inner = decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                match inner.frame.unwrap() {
                    Frame::SyncInfo(_) => {
                        server_local_id = Some(logical.local_id as u8);
                    }
                    Frame::Response(resp) => {
                        assert_eq!(resp.status, 0);
                        // 服务端应以 upgrade=None 保持当前 WLAN 线路，不发起 P2P 切网。
                        assert!(inner.upgrade.is_none());
                        accepted = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(Instant::now() < deadline, "等待服务端接受 P2P 回退子路由超时");
        thread::sleep(Duration::from_millis(5));
    }

    let server_id = server_local_id.unwrap();
    // 额外补发一帧独立的 Upgrade(ServerQuery)，验证服务端忽略该探询而不中断路由。
    let stray_query = upgrade_inner_frame(LogiConnUpgradeFrame {
        frame_type: 2,
        server_query: Some(LogiConnServerQueryFrame {
            can_be_client: true,
            can_be_server: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    let stray_outer = encode_protocol_miconnect_frame(
        client_local_id,
        server_id,
        conn_id,
        &stray_query,
        Some(auth.keys()),
    )
    .unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &stray_outer).unwrap();

    let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
        status: 0,
        private_data: Vec::new(),
        first_sequence: 0,
        options: None,
    });
    let ack_outer =
        encode_protocol_miconnect_frame(client_local_id, server_id, conn_id, &ack, Some(auth.keys()))
            .unwrap();
    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_outer).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let port_payload = 'wait: loop {
        for msg in auth.poll_messages().unwrap() {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                assert!(encrypted);
                break 'wait auth.keys().open_inbound(body).unwrap();
            }
        }
        assert!(Instant::now() < deadline, "等待服务端端口应答超时");
        thread::sleep(Duration::from_millis(5));
    };
    let (_sock, _) = client
        .connect_compatible_socket(endpoint.ip(), &port_payload, || true)
        .unwrap();
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn route_request_params_allow_zero_conn_type_on_authenticated_wlan_and_reject_ble_only() {
    let mut profile = crate::sdk::WlanChannelProfile::default();
    let request = LogiConnRequestFrame {
        further_confirm: true,
        service_name: SERVICE.into(),
        private_data: Vec::new(),
        trust_level: 0x10,
        timeout: 10_000,
        request_conn_type: 0,
        field7_enabled: true,
        options: Vec::new(),
    };
    // 非直接业务根（复用已认证 WLAN 物理连接）允许 conn_type = 0，直接业务根则拒绝。
    assert!(is_accepted_route_request_params(&request, &None, &profile, false));
    assert!(!is_accepted_route_request_params(&request, &None, &profile, true));

    profile.accept_p2p_upgrade_fallback = true;
    assert!(is_accepted_route_request_params(&request, &None, &profile, false));
    assert!(!is_accepted_route_request_params(&request, &None, &profile, true));

    let ble_request = LogiConnRequestFrame {
        request_conn_type: 2,
        ..request
    };
    assert!(!is_accepted_route_request_params(&ble_request, &None, &profile, false));
    profile.accept_p2p_upgrade_fallback = false;
    assert!(!is_accepted_route_request_params(&ble_request, &None, &profile, false));
}

#[test]
fn outbound_subroute_accepts_zero_trust_level_in_reciprocal_sync_info() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-rpc-zero-trust-{}", uuid::Uuid::new_v4()));
    let server_root = root.clone();
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_root.join("server")),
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

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    continue;
                }
                for logical in decode_miconnect_frame(pkt.payload)
                    .unwrap()
                    .frame_v0
                    .unwrap()
                    .logi_conn_frames
                {
                    let inner = decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                    if let Some(Frame::SyncInfo(sync)) = inner.frame {
                        if sync.service_name == SERVICE {
                            let peer_id = logical.local_id as u8;
                            let [server_local_id] = test_subroute_local_ids(&auth);
                            let info = local_info(&server_identity);
                            let cred = info.trusted_group.unwrap().encode_to_vec();
                            let reciprocal = encode_quick_reciprocal_sync_info(
                                server_local_id,
                                peer_id,
                                logical.logi_conn_id,
                                &server_identity.uid,
                                SERVICE,
                                auth.key_indices().0,
                                &cred,
                                auth.keys(),
                                0,
                                0,
                            )
                            .unwrap();
                            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)
                                .unwrap();
                            let peer_keys = auth.keys().clone();
                            send_subroute_accept_response_with_upgrade(
                                auth.transport(),
                                server_local_id,
                                peer_id,
                                logical.logi_conn_id,
                                &peer_keys,
                                None,
                            )
                            .unwrap();
                            let _ = done_rx.recv_timeout(Duration::from_secs(5));
                            return;
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("未收到测试子路由 SyncInfo");
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&root.join("client")),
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
    let sender = routes.register(&peer.short_id.to_string(), SERVICE);
    let mut session = WlanRpcSession::new(&auth);
    let reg = roundtrip_registry(0x10, false, true);
    let info = local_info(&client_identity);
    session
        .poll(
            &mut auth,
            &client_identity.uid,
            &info,
            &reg,
            vec![PendingPluginChannel {
                service_name: SERVICE.into(),
                sender,
                wire_trust: Some(0x10),
            }],
            &client_stop,
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut confirmed = false;
    while Instant::now() < deadline && !confirmed {
        session
            .poll(&mut auth, &client_identity.uid, &info, &reg, Vec::new(), &client_stop)
            .unwrap();
        for event in session.take_route_events() {
            if let EngineEvent::LogicalChannelConfirmed { service_name, .. } = event {
                assert_eq!(service_name, SERVICE);
                confirmed = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(confirmed, "trust_level=0 的互惠 SyncInfo 应推进到已确认应答");
    let _ = done_tx.send(());
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn outbound_subroute_preserves_unencrypted_52019_rejection_and_rejects_unencrypted_ok() {
    use crate::wire::netbus_frame::{
        disconnect_inner_frame, response_inner_frame, LogiConnDisconnectFrame,
        LogiConnResponseFrame,
    };

    #[derive(Clone, Copy)]
    enum RejectionKind {
        EarlyResponse52019,
        Response52019AfterReciprocal,
        Disconnect52019AfterReciprocal,
        UnencryptedOkResponseRejected,
    }

    for kind in [
        RejectionKind::EarlyResponse52019,
        RejectionKind::Response52019AfterReciprocal,
        RejectionKind::Disconnect52019AfterReciprocal,
        RejectionKind::UnencryptedOkResponseRejected,
    ] {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!(
            "sdk-rpc-52019-{}",
            uuid::Uuid::new_v4()
        ));
        let server_root = root.clone();
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server_stop = StopToken::default();
        let client_stop = StopToken::default();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let server = thread::spawn(move || {
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_root.join("server")),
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

            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                for msg in auth.poll_messages().unwrap() {
                    let pkt = decode_trans_packet(&msg).unwrap();
                    if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                        continue;
                    }
                    for logical in decode_miconnect_frame(pkt.payload)
                        .unwrap()
                        .frame_v0
                        .unwrap()
                        .logi_conn_frames
                    {
                        let inner = decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                        if let Some(Frame::SyncInfo(sync)) = inner.frame {
                            if sync.service_name == SERVICE {
                                let peer_id = logical.local_id as u8;
                                let server_local_id = WlanRpcSession::new(&auth).local_id().unwrap();
                                if !matches!(kind, RejectionKind::EarlyResponse52019) {
                                    let info = local_info(&server_identity);
                                    let cred = info.trusted_group.unwrap().encode_to_vec();
                                    let reciprocal = encode_quick_reciprocal_sync_info(
                                        server_local_id,
                                        peer_id,
                                        logical.logi_conn_id,
                                        &server_identity.uid,
                                        SERVICE,
                                        auth.key_indices().0,
                                        &cred,
                                        auth.keys(),
                                        10_000,
                                        0x10,
                                    )
                                    .unwrap();
                                    send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)
                                        .unwrap();
                                }
                                let frame = match kind {
                                    RejectionKind::EarlyResponse52019
                                    | RejectionKind::Response52019AfterReciprocal => {
                                        response_inner_frame(LogiConnResponseFrame {
                                            status: 52019,
                                            private_data: Vec::new(),
                                            field3_enabled: true,
                                            tunnel_capacity: None,
                                            description: "trust mismatch".into(),
                                        })
                                    }
                                    RejectionKind::Disconnect52019AfterReciprocal => {
                                        disconnect_inner_frame(LogiConnDisconnectFrame {
                                            status: 52019,
                                            reason: "trust mismatch".into(),
                                        })
                                    }
                                    RejectionKind::UnencryptedOkResponseRejected => {
                                        response_inner_frame(LogiConnResponseFrame {
                                            status: 0,
                                            private_data: Vec::new(),
                                            field3_enabled: true,
                                            tunnel_capacity: None,
                                            description: String::new(),
                                        })
                                    }
                                };
                                let plain_outer = encode_protocol_miconnect_frame(
                                    server_local_id,
                                    peer_id,
                                    logical.logi_conn_id,
                                    &frame,
                                    None,
                                )
                                .unwrap();
                                send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &plain_outer)
                                    .unwrap();
                                let _ = done_rx.recv_timeout(Duration::from_secs(5));
                                return;
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("未收到测试子路由 SyncInfo");
        });

        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root.join("client")),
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
        let sender = routes.register(&peer.short_id.to_string(), SERVICE);
        let mut session = WlanRpcSession::new(&auth);
        let reg = roundtrip_registry(0x28, false, true);
        let info = local_info(&client_identity);
        session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                vec![PendingPluginChannel {
                    service_name: SERVICE.into(),
                    sender,
                    wire_trust: Some(0x10),
                }],
                &client_stop,
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut failed_event = None;
        while Instant::now() < deadline && failed_event.is_none() {
            let _ = session.poll(&mut auth, &client_identity.uid, &info, &reg, Vec::new(), &client_stop);
            for event in session.take_route_events() {
                if let EngineEvent::LogicalChannelFailed { status, .. } = event {
                    failed_event = Some(status);
                }
                assert!(
                    !matches!(event, EngineEvent::LogicalChannelConfirmed { .. }),
                    "拒绝或未加密应答不得确认子路由"
                );
            }
            thread::sleep(Duration::from_millis(5));
        }

        match kind {
            RejectionKind::UnencryptedOkResponseRejected => {
                assert_eq!(failed_event, Some(None), "未加密成功 Response 必须拒绝且不得伪造状态码");
            }
            _ => {
                assert_eq!(failed_event, Some(Some(52019)), "明文 52019 拒绝码必须透传到上层编排器");
            }
        }
        let _ = done_tx.send(());
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn two_step_inbound_subroute_accepts_empty_field8_and_p2p_fallback_request() {
    for pipelined in [false, true] {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!(
            "sdk-rpc-two-step-{}-{}",
            if pipelined { "pipe" } else { "seq" },
            uuid::Uuid::new_v4()
        ));
        let server_directory = root.join("server");
        let client_directory = root.join("client");
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server_stop = StopToken::default();
        let client_stop = StopToken::default();

        let server = thread::spawn(move || {
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_directory),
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
            let reg = registry(MediumPolicy::WlanOnly);
            reg.set_wlan_profile(
                SERVICE,
                crate::sdk::WlanChannelProfile {
                    allowed_wire_trust_levels: vec![0x10, 0x28, 0x30],
                    default_wire_trust: 0x30,
                    wire_timeout_ms: 15_000,
                    further_confirm: false,
                    compatible_socket_response: true,
                    accept_p2p_upgrade_fallback: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut session = WlanRpcSession::new(&auth);
            let job = poll_job(&mut session, &mut auth, &server_identity, &reg, Vec::new(), &server_stop);
            assert_eq!(job.service_name, SERVICE);
            assert_eq!(job.direction, ChannelDirection::Inbound);
            assert_eq!(job.trust_level, 0x30);
            let mut data = job.job.complete(&server_stop).unwrap();
            let packet = receive_encrypted_business_packet_with_fallback(
                &mut data.session,
                &data.transport_key,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            assert_eq!(unwrap_packet_bytes(&packet).unwrap(), b"two-step-mishare");
        });

        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_directory),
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

        let client = ChannelRpcClient::new();
        let info = local_info(&client_identity);
        let credential = info.trusted_group.unwrap().encode_to_vec();
        let [conn_id] = test_subroute_conn_ids(&auth, if pipelined { 99_102 } else { 99_101 });
        let [client_local_id] = test_subroute_local_ids(&auth);
        let sync = crate::wire::netbus_frame::sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 15_000,
            trust_level: 0x30,
            device_key: auth.key_indices().1,
            service_name: SERVICE.into(),
            uid_feature: Some(
                crate::wire::netbus_frame::UidFeatureInfo::for_account_uid(&client_identity.uid)
                    .unwrap(),
            ),
            encrypted_cred: auth.keys().seal_outbound(&credential).unwrap(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let open = encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();

        let mut req_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: SERVICE.into(),
            private_data: client.connection_private_data("fixture.pkg", 2, 2),
            trust_level: 0x30,
            timeout: 15_000,
            request_conn_type: 32,
            field7_enabled: true,
            options: vec![0x01, 0x02],
        });
        req_inner.upgrade = Some(LogiConnUpgradeFrame {
            frame_type: 2,
            server_query: Some(crate::wire::netbus_frame::LogiConnServerQueryFrame {
                can_be_client: true,
                can_be_server: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });

        let mut server_local_id = None;
        if pipelined {
            let req_outer = encode_protocol_miconnect_frame(
                client_local_id,
                0,
                conn_id,
                &req_inner,
                Some(auth.keys()),
            )
            .unwrap();
            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_outer).unwrap();
        } else {
            let deadline = Instant::now() + Duration::from_secs(5);
            while server_local_id.is_none() {
                for msg in auth.poll_messages().unwrap() {
                    let pkt = decode_trans_packet(&msg).unwrap();
                    if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                        continue;
                    }
                    for logical in decode_miconnect_frame(pkt.payload)
                        .unwrap()
                        .frame_v0
                        .unwrap()
                        .logi_conn_frames
                    {
                        let inner =
                            decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                        if matches!(inner.frame, Some(Frame::SyncInfo(_))) {
                            server_local_id = Some(logical.local_id as u8);
                        }
                    }
                }
                assert!(Instant::now() < deadline, "等待服务端两阶段 SyncInfo 应答超时");
                thread::sleep(Duration::from_millis(5));
            }
            let req_outer = encode_protocol_miconnect_frame(
                client_local_id,
                server_local_id.unwrap(),
                conn_id,
                &req_inner,
                Some(auth.keys()),
            )
            .unwrap();
            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_outer).unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut accepted = false;
        let mut port_payload = None;
        while port_payload.is_none() {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                match pkt.data_type {
                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                        for logical in decode_miconnect_frame(pkt.payload)
                            .unwrap()
                            .frame_v0
                            .unwrap()
                            .logi_conn_frames
                        {
                            let inner =
                                decode_protocol_logical_frame(&logical, Some(auth.keys())).unwrap();
                            if matches!(inner.frame, Some(Frame::Response(ref resp)) if resp.status == 0)
                            {
                                accepted = true;
                            }
                        }
                    }
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                        let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                        assert!(encrypted);
                        port_payload = Some(auth.keys().open_inbound(body).unwrap());
                    }
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline, "等待两阶段入站数据端口超时");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(accepted, "应先收到加密 Response(status=0)");
        let (mut sock, _) = client
            .connect_compatible_socket(endpoint.ip(), &port_payload.unwrap(), || true)
            .unwrap();
        send_encrypted_packet(
            &mut sock.session,
            &sock.transport_key,
            &wrap_packet_bytes(b"two-step-mishare").unwrap(),
        )
        .unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn two_step_inbound_subroute_rejects_plaintext_request_wrong_service_and_tampered_cred() {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-rpc-two-step-neg-{}", uuid::Uuid::new_v4()));
    let server_directory = root.join("server");
    let client_directory = root.join("client");
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server_stop = StopToken::default();
    let client_stop = StopToken::default();

    let client_uid = client_identity.uid.clone();
    let server_identity_thread = server_identity.clone();
    let server_stop_thread = server_stop.clone();
    let server = thread::spawn(move || {
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&server_directory),
            &server_identity_thread,
            server_stop_thread.clone(),
        )
        .unwrap();
        let socket = listener.accept(Duration::from_secs(5)).unwrap();
        accept_authenticated(
            socket,
            &server_identity_thread,
            &server_profile,
            "测试服务端",
            &mut stores,
            &P2pPolicy::default(),
            &server_stop_thread,
            Duration::from_secs(5),
        )
        .unwrap()
    });

    let mut stores = IdentityStores::load_for_generation(
        BootstrapPaths::for_data_dir(&client_directory),
        &client_identity,
        client_stop.clone(),
    )
    .unwrap();
    let client_auth = connect_authenticated(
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
    let mut server_auth = server.join().unwrap();
    let reg = registry(MediumPolicy::WlanOnly);
    let server_info = local_info(&server_identity);
    let client_cred = local_info(&client_identity)
        .trusted_group
        .unwrap()
        .encode_to_vec();
    let mut session = WlanRpcSession::new(&server_auth);
    let [peer_1, peer_2, peer_3] = test_subroute_local_ids(&client_auth);
    let [conn_1, conn_2, conn_3] = test_subroute_conn_ids(&server_auth, 88_001);

    // 负例 1：空 field8 且篡改 encrypted_cred 的 SyncInfo 必须被拒绝。
    let mut tampered_cred = client_auth.keys().seal_outbound(&client_cred).unwrap();
    tampered_cred[0] ^= 0xff;
    let bad_sync = LogiConnSyncInfoFrame {
        timeout: 10_000,
        trust_level: 0x10,
        device_key: server_auth.key_indices().0,
        service_name: SERVICE.into(),
        uid_feature: Some(
            crate::wire::netbus_frame::UidFeatureInfo::for_account_uid(&client_uid).unwrap(),
        ),
        encrypted_cred: tampered_cred,
        field7_unknown: 0,
        field8_unknown: Vec::new(),
    };
    assert!(session
        .accept_route(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &reg,
            peer_1,
            conn_1,
            bad_sync,
            &server_stop,
        )
        .is_err());

    // 先建立一条合法两阶段 AwaitingRequest 路由，验证负例 2（明文 Request 必拒）。
    let good_sync = LogiConnSyncInfoFrame {
        timeout: 10_000,
        trust_level: 0x10,
        device_key: server_auth.key_indices().0,
        service_name: SERVICE.into(),
        uid_feature: Some(
            crate::wire::netbus_frame::UidFeatureInfo::for_account_uid(&client_uid).unwrap(),
        ),
        encrypted_cred: client_auth.keys().seal_outbound(&client_cred).unwrap(),
        field7_unknown: 0,
        field8_unknown: Vec::new(),
    };
    assert!(session
        .accept_route(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &reg,
            peer_2,
            conn_2,
            good_sync.clone(),
            &server_stop,
        )
        .unwrap()
        .is_none());
    let server_local_id = session.routes[&conn_2].local_id;
    let client = ChannelRpcClient::new();
    let plain_req = request_inner_frame(LogiConnRequestFrame {
        further_confirm: false,
        service_name: SERVICE.into(),
        private_data: client.connection_private_data("fixture.pkg", 2, 2),
        trust_level: 0x10,
        timeout: 10_000,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    });
    let plain_frame = decode_miconnect_frame(
        &encode_protocol_miconnect_frame(peer_2, server_local_id, conn_2, &plain_req, None)
            .unwrap(),
    )
    .unwrap()
    .frame_v0
    .unwrap()
    .logi_conn_frames
    .remove(0);
    assert!(session
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &reg,
            plain_frame,
            &server_stop,
        )
        .is_err());

    // 负例 3：AwaitingRequest 阶段收到指向其他服务的加密 Request 必须被拒绝。
    assert!(session
        .accept_route(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &reg,
            peer_3,
            conn_3,
            good_sync,
            &server_stop,
        )
        .unwrap()
        .is_none());
    let server_local_id = session.routes[&conn_3].local_id;
    let wrong_svc_req = request_inner_frame(LogiConnRequestFrame {
        further_confirm: false,
        service_name: "fixture.pkg:other-service".into(),
        private_data: client.connection_private_data("fixture.pkg", 2, 2),
        trust_level: 0x10,
        timeout: 10_000,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    });
    let wrong_svc_frame = decode_miconnect_frame(
        &encode_protocol_miconnect_frame(
            peer_3,
            server_local_id,
            conn_3,
            &wrong_svc_req,
            Some(client_auth.keys()),
        )
        .unwrap(),
    )
    .unwrap()
    .frame_v0
    .unwrap()
    .logi_conn_frames
    .remove(0);
    assert!(session
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &reg,
            wrong_svc_frame,
            &server_stop,
        )
        .is_err());
    let _ = std::fs::remove_dir_all(root);
}
