//! 真实 KCP 物理同步、证书认证及可信 D2D 快速连接；认证完成前不交付业务数据。

use super::{
    client_auth::ClientAuthSession,
    constants::MESSAGE_CENTER_SYNC_SERVICE,
    identity::{IdentityStores, PeerDisplayInfo},
    physical::{decode_wlan_sync_request, encode_wlan_sync_request, encode_wlan_sync_response},
    protocol::{decode_authenticated_request, InitialLogicalSync},
    quick_auth::{OutboundQuick, QuickProgress, validate_expected_peer},
    server_auth::{prepare_inbound_authentication, PreparedInboundAuthentication},
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    driver_api::StopToken,
    identity::{cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile, x509::VerifiedXiaomiPeer},
    netbus::peer::{PeerIdentity, ShortDeviceId},
    sdk::{AuthenticatedTrust, ChannelDirection, MediumKind, ServiceRegistry},
    transport::p2p::{addr_is_lan, P2pPolicy},
    wire::{
        kcp::XiaomiKcpSession,
        netbus_frame::{
            build_miconnect_logical_frame, decode_miconnect_frame, phys_conn_frame, LogiConnFrame, LogiConnRequestFrame,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use anyhow::{bail, ensure, Context, Result};
use std::{collections::VecDeque, net::SocketAddr, time::{Duration, Instant}};

mod quick;
mod direct_request;
use direct_request::{validate_root_request, validate_root_service};

/// 握手成功的 KCP 连接及其已认证对端和线路索引。
/// 构造入口只有下面的真实认证路径。
pub struct AuthenticatedWlan {
    session: XiaomiKcpSession,
    peer: VerifiedXiaomiPeer,
    keys: DirectionalD2dKeys,
    display: PeerDisplayInfo,
    route_ids: (u8, u8, u32),
    key_indices: (u32, u32),
    direction: ChannelDirection,
    root_connected: bool,
    reused_d2d: bool,
    message_center_root: bool,
    direct_request: Option<LogiConnRequestFrame>,
    pending: VecDeque<Vec<u8>>,
}

impl AuthenticatedWlan {
    pub fn peer(&self) -> &VerifiedXiaomiPeer { &self.peer }
    pub fn keys(&self) -> &DirectionalD2dKeys { &self.keys }
    pub fn peer_identity(&self) -> Option<PeerIdentity> {
        PeerIdentity::from_authenticated(
            None,
            &self.peer.subject.did,
            self.session.peer_addr().ok(),
        )
    }
    /// 物理发现和同步自报的属性只用于展示，不能作为证书身份匹配依据。
    pub fn peer_display(&self) -> &PeerDisplayInfo { &self.display }
    pub fn route_ids(&self) -> (u8, u8, u32) { self.route_ids }
    pub fn direction(&self) -> ChannelDirection { self.direction }
    /// 认证期间已验证加密 Request 并完成根线路 Request/Response，不代表 MessageCenter 已就绪。
    pub fn root_connected(&self) -> bool { self.root_connected }
    pub(crate) fn reused_d2d(&self) -> bool { self.reused_d2d }
    pub(crate) fn is_message_center_root(&self) -> bool { self.message_center_root }
    pub(crate) fn take_accepted_root_request(&mut self) -> Option<LogiConnRequestFrame> { self.direct_request.take() }
    pub fn key_indices(&self) -> (u32, u32) { self.key_indices }
    pub fn transport(&mut self) -> &mut XiaomiKcpSession { &mut self.session }

    /// 认证末帧与后续逻辑帧可能同次 KCP 轮询到达，优先交付未消费的尾部。
    pub fn poll_messages(&mut self) -> Result<Vec<Vec<u8>>> {
        let mut messages: Vec<_> = self.pending.drain(..).collect();
        messages.extend(self.session.poll_messages()?);
        Ok(messages)
    }
}

fn push_logical_tail(pending: &mut VecDeque<Vec<u8>>, frame: LogiConnFrame) -> Result<()> {
    let outer = build_miconnect_logical_frame(
        u8::try_from(frame.local_id)?,
        u8::try_from(frame.remote_id)?,
        frame.logi_conn_id,
        frame.encrypt,
        &frame.data,
    )?;
    pending.push_back(encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?);
    Ok(())
}

fn poll_wait(stop: &StopToken, deadline: Instant) -> Result<()> {
    stop.check()?;
    ensure!(Instant::now() < deadline, "WLAN 物理认证超时");
    std::thread::sleep(Duration::from_millis(5));
    Ok(())
}

/// 未明确提供预期对端时执行完整证书认证，不能基于 IP 复用已有信任记录。
pub fn connect_authenticated(
    endpoint: SocketAddr,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    device_name: &str,
    stores: &mut IdentityStores,
    p2p: &P2pPolicy,
    stop: &StopToken,
    timeout: Duration,
) -> Result<AuthenticatedWlan> {
    connect_authenticated_for_peer(endpoint, identity, profile, device_name, stores, p2p, stop, None, timeout)
}

/// 明确指定证书短标识时优先尝试可信 D2D 快速连接；失败仍须完成新的证书认证。
#[allow(clippy::too_many_arguments)]
pub fn connect_authenticated_for_peer(
    endpoint: SocketAddr,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    device_name: &str,
    stores: &mut IdentityStores,
    p2p: &P2pPolicy,
    stop: &StopToken,
    expected: Option<ShortDeviceId>,
    timeout: Duration,
) -> Result<AuthenticatedWlan> {
    stop.check()?;
    stores.reload_from_disk(identity)?;
    let (quick, expected_did) = OutboundQuick::select(expected, stores)?;
    if quick.is_some() {
        let started = Instant::now();
        match connect_with_bootstrap(endpoint, identity, profile, device_name, stores, p2p,
            stop, quick, expected, expected_did.as_deref(), timeout.min(Duration::from_secs(8))) {
            Ok(auth) => return Ok(auth),
            Err(error) => {
                stop.check()?;
                tracing::debug!(%error, "可信快速连接未完成，重新进行证书认证");
                return connect_with_bootstrap(endpoint, identity, profile, device_name, stores, p2p,
                    stop, None, expected, expected_did.as_deref(), timeout.saturating_sub(started.elapsed()));
            }
        }
    }
    connect_with_bootstrap(endpoint, identity, profile, device_name, stores, p2p,
        stop, None, expected, expected_did.as_deref(), timeout)
}

#[allow(clippy::too_many_arguments)]
fn connect_with_bootstrap(
    endpoint: SocketAddr,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    device_name: &str,
    stores: &mut IdentityStores,
    p2p: &P2pPolicy,
    stop: &StopToken,
    mut quick: Option<OutboundQuick>,
    expected: Option<ShortDeviceId>,
    expected_did: Option<&str>,
    timeout: Duration,
) -> Result<AuthenticatedWlan> {
    stop.check()?;
    ensure!(!timeout.is_zero(), "WLAN 物理认证超时");
    let mut state = ClientAuthSession::new(identity, None)?;
    let initial = match &quick {
        Some(candidate) => candidate.initial(&state, identity, super::shared_routes::master_message_center_request())?,
        None => state.initial_private_data(&identity.uid)?,
    };
    let request = encode_wlan_sync_request(
        device_name, &profile.device_id_short_hex(), &identity.uid, &initial,
        Some(addr_is_lan(endpoint)), p2p,
    )?;
    let mut session = XiaomiKcpSession::connect(endpoint)?;
    session.send_message(&request)?;
    let deadline = Instant::now() + timeout;
    let mut display = None;
    let mut pending = VecDeque::new();
    let mut quick_peer_id = None;
    loop {
        stop.check()?;
        ensure!(Instant::now() < deadline, "WLAN 物理认证超时");
        for message in session.poll_messages()? {
            if state.is_complete() || quick_peer_id.is_some() {
                pending.push_back(message);
                continue;
            }
            let packet = decode_trans_packet(&message)?;
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    let frame = decode_miconnect_frame(packet.payload)?;
                    let physical = frame.frame_v0.and_then(|v| v.phys_conn_frame)
                        .context("缺少物理同步响应")?;
                    let Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)) = physical.frame else {
                        continue;
                    };
                    ensure!(response.result_code == 0, "对端拒绝物理同步");
                    display = Some(PeerDisplayInfo::from_physical(
                        response.device_info.as_ref().context("物理同步应答缺少设备属性")?,
                    ));
                    if !response.conn_private_data.is_empty() {
                        let logical = decode_miconnect_frame(&response.conn_private_data)?
                            .frame_v0.context("物理应答缺少逻辑引导")?.logi_conn_frames;
                        for frame in logical {
                            if state.is_complete() || quick_peer_id.is_some() {
                                push_logical_tail(&mut pending, frame)?;
                            } else {
                                handle_outbound_logical(&mut session, &mut state, &mut quick, &mut quick_peer_id,
                                    frame, &identity.uid)?;
                            }
                        }
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    ensure!(display.is_some(), "物理同步确认前收到逻辑认证");
                    let logical = decode_miconnect_frame(packet.payload)?
                        .frame_v0.context("缺少逻辑认证外层")?.logi_conn_frames;
                    for frame in logical {
                        if state.is_complete() || quick_peer_id.is_some() {
                            push_logical_tail(&mut pending, frame)?;
                        } else {
                            handle_outbound_logical(&mut session, &mut state, &mut quick, &mut quick_peer_id,
                                frame, &identity.uid)?;
                        }
                    }
                }
                _ => bail!("认证完成前收到业务载荷"),
            }
        }
        if let Some(peer_id) = quick_peer_id {
            stop.check()?;
            let candidate = quick.take().context("缺少已认证快速连接记录")?;
            validate_expected_peer(&candidate.peer, expected, expected_did)?;
            stores.validate_current_d2d(identity, &candidate.peer,
                candidate.key.local_key_index(), candidate.key.peer_key_index(), candidate.key.keys())?;
            return Ok(AuthenticatedWlan {
                session, peer: candidate.peer,
                key_indices: (candidate.key.local_key_index(), candidate.key.peer_key_index()),
                keys: candidate.key.into_keys(),
                display: display.context("缺少已确认的物理设备属性")?,
                route_ids: (state.local_id, peer_id, state.logi_conn_id),
                direction: ChannelDirection::Outbound,
                root_connected: true,
                reused_d2d: true,
                message_center_root: true,
                direct_request: None,
                pending,
            });
        }
        if state.is_complete() {
            stop.check()?;
            let peer = state.handshake.peer().cloned().context("认证未产生可信对端")?;
            validate_expected_peer(&peer, expected, expected_did)?;
            let shared_key = state.shared_session_key.context("认证未产生共享密钥")?;
            let peer_key_index = state.peer_key_index.context("认证未产生对端密钥索引")?;
            stores.record_device_auth(identity, &peer, state.local_key_index, peer_key_index, shared_key)?;
            return Ok(AuthenticatedWlan {
                session, peer,
                keys: state.keys.context("认证未产生加密上下文")?,
                display: display.context("缺少已确认的物理设备属性")?,
                route_ids: (state.local_id, state.peer_id.context("认证未分配对端路由")?, state.logi_conn_id),
                key_indices: (state.local_key_index, peer_key_index),
                direction: ChannelDirection::Outbound,
                root_connected: false,
                reused_d2d: false,
                message_center_root: true,
                direct_request: None,
                pending,
            });
        }
        poll_wait(stop, deadline)?;
    }
}

fn handle_outbound_logical(
    session: &mut XiaomiKcpSession,
    state: &mut ClientAuthSession,
    quick: &mut Option<OutboundQuick>,
    quick_peer_id: &mut Option<u8>,
    logical: LogiConnFrame,
    account_uid: &str,
) -> Result<()> {
    if let Some(candidate) = quick {
        match candidate.handle(state, &logical, account_uid)? {
            QuickProgress::AwaitingResponse => {}
            QuickProgress::Connected(peer_id) => *quick_peer_id = Some(peer_id),
            QuickProgress::Rejected(peer_id) => {
                // 明确的快速拒绝只允许回退到完整 AccountPair，不能把拒绝本身当成已认证。
                *quick = None;
                state.peer_id = Some(peer_id);
                let notify = state.handshake.start()?;
                state.send_auth_payload(session, &notify)?;
                state.client_auth_payloads = state.client_auth_payloads.saturating_add(1);
            }
        }
        Ok(())
    } else {
        state.handle_logical(session, logical, account_uid)?;
        Ok(())
    }
}

/// 被动连接端：消费真实物理同步并完成证书认证，未认证数据不会交付 Registry。
pub fn accept_authenticated(
    session: XiaomiKcpSession,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    device_name: &str,
    stores: &mut IdentityStores,
    p2p: &P2pPolicy,
    stop: &StopToken,
    timeout: Duration,
) -> Result<AuthenticatedWlan> {
    accept_authenticated_inner(session, identity, profile, device_name, stores, p2p, stop, timeout, None)
}

/// 允许已注册 WLAN 业务作为物理根线路；服务准入不会改变同账号认证要求。
#[allow(clippy::too_many_arguments)]
pub(crate) fn accept_authenticated_for_services(
    session: XiaomiKcpSession, identity: &DeviceIdentity, profile: &LinuxDeviceProfile,
    device_name: &str, stores: &mut IdentityStores, p2p: &P2pPolicy,
    stop: &StopToken, timeout: Duration, registry: &ServiceRegistry,
) -> Result<AuthenticatedWlan> {
    accept_authenticated_inner(session, identity, profile, device_name, stores, p2p, stop, timeout, Some(registry))
}

#[allow(clippy::too_many_arguments)]
fn accept_authenticated_inner(
    mut session: XiaomiKcpSession, identity: &DeviceIdentity, profile: &LinuxDeviceProfile,
    device_name: &str, stores: &mut IdentityStores, p2p: &P2pPolicy,
    stop: &StopToken, timeout: Duration, registry: Option<&ServiceRegistry>,
) -> Result<AuthenticatedWlan> {
    stores.reload_from_disk(identity)?;
    let deadline = Instant::now() + timeout;
    let mut state = None;
    let mut result = None;
    let mut pending = VecDeque::new();
    let mut reused_d2d = false;
    let mut root_wire = None;
    let service_allowed = |name: &str| name == MESSAGE_CENTER_SYNC_SERVICE || registry.is_some_and(|registry| {
        registry.admitted_spec(name, AuthenticatedTrust::SameAccount, MediumKind::Wlan).is_ok()
            && registry.wlan_profile(name).is_some()
    });
    loop {
        stop.check()?;
        ensure!(Instant::now() < deadline, "WLAN 入站认证超时");
        for message in session.poll_messages()? {
            if result.is_some() {
                pending.push_back(message);
                continue;
            }
            let packet = decode_trans_packet(&message)?;
            if state.is_none() {
                if packet.data_type != TRANS_DATA_TYPE_PHYSICAL_PROTOCOL { continue; }
                let Some(request) = decode_wlan_sync_request(packet.payload)? else { continue; };
                let peer_device = request.device_info.as_ref().context("物理同步请求缺少设备属性")?;
                let display = PeerDisplayInfo::from_physical(peer_device);
                let initial = InitialLogicalSync::decode(&request.conn_private_data, identity, service_allowed)?;
                let wire = (initial.sync_info.service_name.clone(), initial.sync_info.timeout, initial.sync_info.trust_level);
                validate_root_service(&wire.0, wire.1, wire.2, registry)?;
                root_wire = Some(wire);
                let candidates = super::identity::physical_peer_did_candidates(peer_device).unwrap_or_default();
                let preparation = prepare_inbound_authentication(initial, &candidates, display, identity.clone(), stores,
                    |bytes| decode_authenticated_request(bytes, service_allowed),
                    |initial, resolved| {
                        ensure!(resolved.request.service_name == initial.sync_info.service_name
                            && resolved.request.timeout == initial.sync_info.timeout
                            && resolved.request.trust_level == initial.sync_info.trust_level,
                            "快速连接请求与根线路 SyncInfo 不匹配");
                        validate_root_request(&resolved.request, registry)
                    })?;
                let peer_on_lan = session.peer_addr().ok().map(addr_is_lan);
                let response = encode_wlan_sync_response(device_name, profile, identity, peer_on_lan, p2p)?;
                session.send_message(&response)?;
                match preparation {
                    PreparedInboundAuthentication::Quick(authenticated) => {
                        let authenticated = authenticated.authentication;
                        result = Some(authenticated);
                        reused_d2d = true;
                    }
                    PreparedInboundAuthentication::DeviceAuth(mut authentication) => {
                        authentication.send_initial_flights(&mut session, &identity.uid)?;
                        state = Some(authentication);
                    }
                }
                continue;
            }
            ensure!(packet.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL, "认证完成前收到业务载荷");
            let logical = decode_miconnect_frame(packet.payload)?
                .frame_v0.context("缺少逻辑认证外层")?.logi_conn_frames;
            for frame in logical {
                if result.is_some() {
                    push_logical_tail(&mut pending, frame)?;
                    continue;
                }
                result = state.as_mut().expect("认证状态已初始化").handle_frame(
                    &mut session, frame, identity, stores, service_allowed,
                )?;
            }
        }
        if let Some(mut authenticated) = result {
            stop.check()?;
            if reused_d2d {
                stores.validate_current_d2d(identity, &authenticated.peer,
                    authenticated.local_key_index, authenticated.peer_key_index, &authenticated.keys)?;
                quick::send_quick_reciprocal(&mut session, identity, &authenticated)?;
            }
            let wire = root_wire.context("缺少已认证根线路 SyncInfo")?;
            let direct = wire.0 != MESSAGE_CENTER_SYNC_SERVICE;
            if direct && authenticated.pending_request.is_none() {
                authenticated.pending_request = Some(direct_request::wait_for_request(&mut session, &authenticated, &mut pending, stop, deadline)?);
            }
            let accepted_request = authenticated.pending_request.take();
            if let Some(request) = accepted_request.as_ref() {
                ensure!(request.service_name == wire.0 && request.timeout == wire.1 && request.trust_level == wire.2,
                    "已认证 Request 与根线路 SyncInfo 不匹配");
                validate_root_request(request, registry)?;
                super::shared_routes::send_subroute_accept_response_with_upgrade(
                    &mut session, authenticated.local_id, authenticated.peer_id,
                    authenticated.logi_conn_id, &authenticated.keys, None,
                )?;
            }
            return Ok(AuthenticatedWlan {
                session,
                peer: authenticated.peer,
                keys: authenticated.keys,
                display: authenticated.peer_display,
                route_ids: (authenticated.local_id, authenticated.peer_id, authenticated.logi_conn_id),
                key_indices: (authenticated.local_key_index, authenticated.peer_key_index),
                direction: ChannelDirection::Inbound,
                root_connected: accepted_request.is_some(),
                reused_d2d,
                message_center_root: !direct,
                direct_request: if direct { accepted_request } else { None },
                pending,
            });
        }
        poll_wait(stop, deadline)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority},
        wire::kcp::XiaomiKcpListener,
    };

    #[test]
    fn real_local_kcp_authenticates_both_certificate_identities() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-auth-loopback-{}", uuid::Uuid::new_v4()));
        let server_directory = root.join("server");
        let client_directory = root.join("client");
        let mut listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server_did = server_identity.did.clone();
        let client_did = client_identity.did.clone();
        let server_stop = StopToken::default();
        let client_stop = StopToken::default();
        let expected_client_did = client_did.clone();
        let server = std::thread::spawn(move || {
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_directory), &server_identity, server_stop.clone(),
            ).unwrap();
            let session = listener.accept_next(Duration::from_secs(5)).unwrap();
            let auth = accept_authenticated(
                session, &server_identity, &server_profile, "测试服务端", &mut stores,
                &P2pPolicy::default(), &server_stop, Duration::from_secs(5),
            ).unwrap();
            assert_eq!(auth.peer().subject.did, expected_client_did);
            auth.keys().clone()
        });
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_directory), &client_identity, client_stop.clone(),
        ).unwrap();
        let auth = connect_authenticated(
            endpoint, &client_identity, &client_profile, "测试客户端", &mut stores,
            &P2pPolicy::default(), &client_stop, Duration::from_secs(5),
        ).unwrap();
        assert_eq!(auth.peer().subject.did, server_did);
        let peer_keys = server.join().unwrap();
        assert_eq!(auth.keys().outbound, peer_keys.inbound);
        assert_eq!(auth.keys().inbound, peer_keys.outbound);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn persisted_quick_reconnect_survives_restart_and_recovers_missing_remote_key() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let expected = ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
        let root = std::env::temp_dir().join(format!("sdk-quick-loopback-{}", uuid::Uuid::new_v4()));
        let server_paths = BootstrapPaths::for_data_dir(&root.join("server"));
        let client_paths = BootstrapPaths::for_data_dir(&root.join("client"));

        // 每次重新打开存储、停止令牌和监听器，模拟真正的运行代次重启。
        let attempt = |expected_peer, expect_quick| {
            let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let endpoint = listener.local_addr().unwrap();
            std::thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let stop = StopToken::default();
                    let mut stores = IdentityStores::load_for_generation(
                        server_paths.clone(), &server_identity, stop.clone(),
                    ).unwrap();
                    let socket = listener.accept(Duration::from_secs(5)).unwrap();
                    let auth = accept_authenticated(
                        socket, &server_identity, &server_profile, "测试服务端", &mut stores,
                        &P2pPolicy::default(), &stop, Duration::from_secs(5),
                    ).unwrap();
                    assert_eq!(auth.peer().subject.did, client_identity.did);
                    assert_eq!(auth.root_connected(), expect_quick);
                    (auth.keys().clone(), auth.key_indices())
                });
                let stop = StopToken::default();
                let mut stores = IdentityStores::load_for_generation(
                    client_paths.clone(), &client_identity, stop.clone(),
                ).unwrap();
                let auth = connect_authenticated_for_peer(
                    endpoint, &client_identity, &client_profile, "测试客户端", &mut stores,
                    &P2pPolicy::default(), &stop, expected_peer, Duration::from_secs(5),
                ).unwrap();
                assert_eq!(auth.peer().subject.did, server_identity.did);
                assert_eq!(auth.root_connected(), expect_quick);
                let (server_keys, server_indices) = server.join().unwrap();
                let client_indices = auth.key_indices();
                assert_eq!(client_indices, (server_indices.1, server_indices.0));
                assert_eq!(auth.keys().outbound, server_keys.inbound);
                assert_eq!(auth.keys().inbound, server_keys.outbound);
                (auth.keys().clone(), client_indices)
            })
        };

        let (first_keys, first_indices) = attempt(None, false);
        let (reused_keys, reused_indices) = attempt(Some(expected), true);
        assert_eq!(first_indices, reused_indices);
        assert!(first_keys.outbound == reused_keys.outbound);

        // 只删测试对端的 D2D 文件，保留其可信证书记录，验证快速拒绝不跳过完整认证。
        std::fs::remove_file(&server_paths.d2d_keys).unwrap();
        let (refreshed_keys, _) = attempt(Some(expected), false);
        assert!(refreshed_keys.outbound != first_keys.outbound);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn explicit_short_target_is_checked_against_verified_certificate_before_persisting() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let mut other_short = ShortDeviceId::from_cert_did(&server_identity.did).unwrap().to_bytes();
        other_short[0] ^= 1;
        let expected = ShortDeviceId::from_bytes(other_short);
        let root = std::env::temp_dir().join(format!("sdk-expected-peer-fixture-{}", uuid::Uuid::new_v4()));
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let stop = StopToken::default();
                let mut stores = IdentityStores::load_for_generation(
                    BootstrapPaths::for_data_dir(&root.join("server")), &server_identity, stop.clone(),
                ).unwrap();
                let socket = listener.accept(Duration::from_secs(5)).unwrap();
                accept_authenticated(socket, &server_identity, &server_profile, "测试服务端", &mut stores,
                    &P2pPolicy::default(), &stop, Duration::from_secs(5)).unwrap();
            });
            let stop = StopToken::default();
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&root.join("client")), &client_identity, stop.clone(),
            ).unwrap();
            let result = connect_authenticated_for_peer(
                endpoint, &client_identity, &client_profile, "测试客户端", &mut stores,
                &P2pPolicy::default(), &stop, Some(expected), Duration::from_secs(5),
            );
            assert!(result.is_err());
            assert_eq!(stores.trusted_peers.len(), 0);
            assert_eq!(stores.d2d_keys.len(), 0);
            server.join().unwrap();
        });
        let _ = std::fs::remove_dir_all(root);
    }
}
