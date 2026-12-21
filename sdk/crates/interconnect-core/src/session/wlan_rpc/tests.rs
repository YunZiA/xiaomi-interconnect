use super::*;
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
        chrono::Utc::now().timestamp(),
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
