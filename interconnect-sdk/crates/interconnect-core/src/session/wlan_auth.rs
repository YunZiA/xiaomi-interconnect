//! 真实 KCP 物理同步、证书认证及可信 D2D 快速连接；认证完成前不交付业务数据。

use super::{
    client_auth::ClientAuthSession,
    constants::MESSAGE_CENTER_SYNC_SERVICE,
    identity::{IdentityStores, PeerDisplayInfo},
    physical::{decode_wlan_sync_request, encode_wlan_sync_request, encode_wlan_sync_response},
    protocol::{decode_authenticated_request, InitialLogicalSync},
    quick_auth::{OutboundQuick, QuickProgress, validate_expected_peer},
    route_validation::message_center_sync_matches_request,
    server_auth::{open_with_key_promotion, prepare_inbound_authentication, PreparedInboundAuthentication},
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    domain::{
        channel::{AuthenticatedTrust, ChannelDirection, MediumKind},
        failure::{HandshakeError, HandshakeErrorKind, HandshakeRejectStage},
    },
    driver_api::StopToken,
    identity::{cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile, x509::VerifiedXiaomiPeer},
    netbus::peer::{PeerIdentity, ShortDeviceId},
    service_contract::ServiceRegistry,
    transport::p2p::{addr_is_lan, P2pPolicy},
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            build_miconnect_logical_frame, decode_miconnect_frame, phys_conn_frame, LogiConnFrame,
            LogiConnInnerFrame, LogiConnRequestFrame, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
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
    fallback_keys: Vec<DirectionalD2dKeys>,
    display: PeerDisplayInfo,
    route_ids: (u8, u8, u32),
    key_indices: (u32, u32),
    direction: ChannelDirection,
    root_connected: bool,
    reused_d2d: bool,
    message_center_root: bool,
    direct_request: Option<LogiConnRequestFrame>,
    accepted_mc_quick_request: Option<LogiConnRequestFrame>,
    direct_request_p2p_upgrading: bool,
    pending: VecDeque<Vec<u8>>,
    /// 回环测试只替换同网判定所见的本机与对端 IP，实际收发仍走已认证的 KCP 连接。
    #[cfg(test)]
    pub(super) test_lan_ips: Option<(std::net::IpAddr, std::net::IpAddr)>,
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
    pub(crate) fn accepted_mc_quick_request(&self) -> Option<&LogiConnRequestFrame> {
        self.accepted_mc_quick_request.as_ref()
    }
    pub(crate) fn direct_request_p2p_upgrading(&self) -> bool { self.direct_request_p2p_upgrading }
    pub fn key_indices(&self) -> (u32, u32) { self.key_indices }
    pub fn transport(&mut self) -> &mut XiaomiKcpSession { &mut self.session }

    /// 唯一根线路解密与密钥晋升入口：密文首帧命中 `fallback_keys` 时原地晋升主 `keys` 并清空候选。
    pub(crate) fn promote_with<T>(
        &mut self,
        encrypted: bool,
        op: impl FnMut(&DirectionalD2dKeys) -> Result<T>,
    ) -> Result<T> {
        open_with_key_promotion(&mut self.keys, &mut self.fallback_keys, encrypted, op)
    }

    /// 解码根线路逻辑控制帧并在加密首帧命中候选密钥时原地晋升主 `keys`。
    pub(crate) fn decode_logical_frame(&mut self, logical: &LogiConnFrame) -> Result<LogiConnInnerFrame> {
        self.promote_with(logical.encrypt, |keys| {
            decode_protocol_logical_frame(logical, Some(keys))
        })
    }

    /// 替换根线路密钥（用于入站快连 `00150323` 根回退 `DeviceAuth` 换钥完成），并清空历史候选。
    pub(crate) fn replace_root_keys(
        &mut self,
        keys: DirectionalD2dKeys,
        local_key_index: u32,
        peer_key_index: Option<u32>,
    ) {
        self.keys = keys;
        self.fallback_keys.clear();
        if local_key_index != 0 {
            self.key_indices.0 = local_key_index;
        }
        if let Some(peer_index) = peer_key_index.filter(|&idx| idx != 0) {
            self.key_indices.1 = peer_index;
        }
    }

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
    ensure!(Instant::now() < deadline, std::io::Error::new(std::io::ErrorKind::TimedOut, "WLAN 物理认证超时"));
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
    connect_authenticated_for_peer_tracked(endpoint, identity, profile, device_name, stores, p2p, stop, expected, timeout, &|| {})
}

/// 仅当快连失败并非底层传输不可达、显式取消或对端证书身份不匹配时，才回退执行完整证书认证。
/// 保留超时与协议/认证拒绝的重试路径，以兼容对端静默丢弃旧 D2D 快连包的场景。
fn should_retry_full_auth_after_quick_failure(error: &anyhow::Error) -> bool {
    if error
        .downcast_ref::<super::quick_auth::PeerIdentityMismatchError>()
        .is_some()
    {
        return false;
    }
    !matches!(
        crate::errors::SdkError::classify(error),
        Some(crate::errors::SdkErrorCode::Transport | crate::errors::SdkErrorCode::Cancelled)
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn connect_authenticated_for_peer_tracked(
    endpoint: SocketAddr,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    device_name: &str,
    stores: &mut IdentityStores,
    p2p: &P2pPolicy,
    stop: &StopToken,
    expected: Option<ShortDeviceId>,
    timeout: Duration,
    authenticating: &impl Fn(),
) -> Result<AuthenticatedWlan> {
    stop.check()?;
    stores.reload_from_disk(identity)?;
    let (quick, expected_did) = OutboundQuick::select(expected, stores)?;
    if quick.is_some() {
        let started = Instant::now();
        match connect_with_bootstrap(endpoint, identity, profile, device_name, stores, p2p,
            stop, quick, expected, expected_did.as_deref(), timeout.min(Duration::from_secs(8)), authenticating) {
            Ok(auth) => return Ok(auth),
            Err(error) => {
                stop.check()?;
                if !should_retry_full_auth_after_quick_failure(&error) {
                    return Err(error);
                }
                tracing::warn!(error = %format!("{error:#}"), "可信快速连接未完成，重新进行证书认证");
                return connect_with_bootstrap(endpoint, identity, profile, device_name, stores, p2p,
                    stop, None, expected, expected_did.as_deref(), timeout.saturating_sub(started.elapsed()), authenticating);
            }
        }
    }
    connect_with_bootstrap(endpoint, identity, profile, device_name, stores, p2p,
        stop, None, expected, expected_did.as_deref(), timeout, authenticating)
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
    authenticating: &impl Fn(),
) -> Result<AuthenticatedWlan> {
    stop.check()?;
    ensure!(!timeout.is_zero(), std::io::Error::new(std::io::ErrorKind::TimedOut, "WLAN 物理认证超时"));
    let mut state = ClientAuthSession::new(identity, None)?;
    let initial = match &quick {
        Some(candidate) => candidate.initial(&state, identity, super::shared_routes::master_message_center_request())?,
        None => state.initial_private_data(&identity.uid)?,
    };
    let request = encode_wlan_sync_request(
        device_name, &profile.device_id_short_hex(), identity, &initial,
        Some(addr_is_lan(endpoint)), p2p,
    )?;
    let mut session = XiaomiKcpSession::connect(endpoint)?;
    authenticating();
    stop.check()?;
    session.send_message(&request)?;
    let deadline = Instant::now() + timeout;
    let mut display = None;
    let mut pending = VecDeque::new();
    let mut quick_peer_id = None;
    loop {
        stop.check()?;
        ensure!(Instant::now() < deadline, std::io::Error::new(std::io::ErrorKind::TimedOut, "WLAN 物理认证超时"));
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
                    if response.result_code != 0 {
                        return Err(HandshakeError::wire_reject(
                            HandshakeErrorKind::AuthenticationFailed,
                            response.result_code,
                            format!("对端拒绝物理同步 (result_code={})", response.result_code),
                        )
                        .into());
                    }
                    display = Some(PeerDisplayInfo::from_physical(
                        response.device_info.as_ref().ok_or_else(|| {
                            HandshakeError::local_gate(
                                HandshakeErrorKind::InvalidArgument,
                                HandshakeRejectStage::InvalidPhysicalFrame,
                                "物理同步应答缺少设备属性",
                            )
                        })?,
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
                fallback_keys: Vec::new(),
                display: display.context("缺少已确认的物理设备属性")?,
                route_ids: (state.local_id, peer_id, state.logi_conn_id),
                direction: ChannelDirection::Outbound,
                root_connected: true,
                reused_d2d: true,
                message_center_root: true,
                direct_request: None,
                accepted_mc_quick_request: None,
                direct_request_p2p_upgrading: false,
                pending,
                #[cfg(test)]
                test_lan_ips: None,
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
                fallback_keys: Vec::new(),
                display: display.context("缺少已确认的物理设备属性")?,
                route_ids: (state.local_id, state.peer_id.context("认证未分配对端路由")?, state.logi_conn_id),
                key_indices: (state.local_key_index, peer_key_index),
                direction: ChannelDirection::Outbound,
                root_connected: false,
                reused_d2d: false,
                message_center_root: true,
                direct_request: None,
                accepted_mc_quick_request: None,
                direct_request_p2p_upgrading: false,
                pending,
                #[cfg(test)]
                test_lan_ips: None,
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
            QuickProgress::Rejected {
                peer_id,
                embedded_auth,
            } => {
                // 明确的快速拒绝只允许回退到完整 AccountPair，不能把拒绝本身当成已认证。
                *quick = None;
                state.peer_id = Some(peer_id);
                let notify = state.handshake.start()?;
                state.send_auth_payload(session, &notify)?;
                state.client_auth_payloads = state.client_auth_payloads.saturating_add(1);
                if let Some(auth_frame) = embedded_auth {
                    state.handle_auth(session, auth_frame)?;
                }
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

fn same_canonical_wlan_service(
    sync_service: &str,
    request_service: &str,
    registry: Option<&ServiceRegistry>,
) -> bool {
    sync_service == request_service
        || registry.is_some_and(|registry| {
            let Ok(sync_spec) =
                registry.admitted_spec(sync_service, AuthenticatedTrust::SameAccount, MediumKind::Wlan)
            else {
                return false;
            };
            let Ok(req_spec) = registry.admitted_spec(
                request_service,
                AuthenticatedTrust::SameAccount,
                MediumKind::Wlan,
            ) else {
                return false;
            };
            sync_spec.canonical_name == req_spec.canonical_name
        })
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
        ensure!(
            Instant::now() < deadline,
            std::io::Error::new(std::io::ErrorKind::TimedOut, "WLAN 入站认证超时")
        );
        for message in session.poll_messages()? {
            if result.is_some() {
                pending.push_back(message);
                continue;
            }
            let packet = decode_trans_packet(&message)?;
            if state.is_none() {
                if packet.data_type != TRANS_DATA_TYPE_PHYSICAL_PROTOCOL { continue; }
                let Some(request) = decode_wlan_sync_request(packet.payload)? else { continue; };
                let peer_device = request.device_info.as_ref().ok_or_else(|| {
                    HandshakeError::local_gate(
                        HandshakeErrorKind::InvalidArgument,
                        HandshakeRejectStage::InvalidPhysicalFrame,
                        "物理同步请求缺少设备属性",
                    )
                })?;
                let display = PeerDisplayInfo::from_physical(peer_device);
                let initial = InitialLogicalSync::decode(&request.conn_private_data, identity, service_allowed)?;
                let wire = (initial.sync_info.service_name.clone(), initial.sync_info.timeout, initial.sync_info.trust_level);
                validate_root_service(&wire.0, wire.1, wire.2, registry)?;
                root_wire = Some(wire);
                let candidates = super::identity::physical_peer_did_candidates(peer_device).unwrap_or_default();
                let preparation = prepare_inbound_authentication(initial, &candidates, display, identity.clone(), stores,
                    |bytes| decode_authenticated_request(bytes, service_allowed),
                    |initial, resolved| {
                        if initial.sync_info.service_name == MESSAGE_CENTER_SYNC_SERVICE {
                            if !message_center_sync_matches_request(
                                initial.sync_info.timeout,
                                initial.sync_info.trust_level,
                                &resolved.request,
                            ) {
                                return Err(HandshakeError::local_gate(
                                    HandshakeErrorKind::InvalidArgument,
                                    HandshakeRejectStage::RequestParamsMismatch,
                                    "快速连接请求与根线路 SyncInfo 不匹配",
                                )
                                .into());
                            }
                        } else if !same_canonical_wlan_service(
                            &initial.sync_info.service_name,
                            &resolved.request.service_name,
                            registry,
                        ) {
                            return Err(HandshakeError::local_gate(
                                HandshakeErrorKind::InvalidArgument,
                                HandshakeRejectStage::RequestParamsMismatch,
                                "快速连接请求与根线路 SyncInfo 不匹配",
                            )
                            .into());
                        }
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
            let peer_on_lan = session.peer_addr().ok().is_some_and(addr_is_lan);
            let mut root_upgrade = None;
            if direct && authenticated.pending_request.is_none() {
                let (req, upg) = direct_request::wait_for_request(&mut session, &mut authenticated, &mut pending, stop, deadline)?;
                authenticated.pending_request = Some(req);
                root_upgrade = upg;
            }
            let accepted_request = authenticated.pending_request.take();
            let mut direct_request_p2p_upgrading = false;
            if let Some(request) = accepted_request.as_ref() {
                if wire.0 == MESSAGE_CENTER_SYNC_SERVICE {
                    if !message_center_sync_matches_request(wire.1, wire.2, request) {
                        return Err(HandshakeError::local_gate(
                            HandshakeErrorKind::InvalidArgument,
                            HandshakeRejectStage::RequestParamsMismatch,
                            "已认证 Request 与根线路 SyncInfo 不匹配",
                        )
                        .into());
                    }
                    validate_root_request(request, registry)?;
                    super::shared_routes::send_subroute_accept_response_with_upgrade(
                        &mut session, authenticated.local_id, authenticated.peer_id,
                        authenticated.logi_conn_id, &authenticated.keys, None,
                    )?;
                } else {
                    if !same_canonical_wlan_service(&wire.0, &request.service_name, registry) {
                        return Err(HandshakeError::local_gate(
                            HandshakeErrorKind::InvalidArgument,
                            HandshakeRejectStage::RequestParamsMismatch,
                            "已认证 Request 与根线路 SyncInfo 不匹配",
                        )
                        .into());
                    }
                    let upgrade_reply = registry
                        .and_then(|reg| reg.wlan_profile(&request.service_name))
                        .filter(|profile| profile.allow_p2p_upgrade)
                        .and_then(|_| {
                            let query = root_upgrade.as_ref().and_then(|u| u.server_query.as_ref());
                            let needs_p2p = request.request_conn_type
                                == crate::transport::p2p::P2P_MEDIUM_TYPE
                                || query.is_some();
                            p2p.p2p_query_response_for_named_service(
                                &request.service_name,
                                true,
                                needs_p2p,
                                query,
                                "",
                                peer_on_lan,
                            )
                        });
                    direct_request_p2p_upgrading = upgrade_reply.is_some();
                    direct_request::validate_root_request_with_mode(
                        request,
                        &root_upgrade,
                        registry,
                        !direct_request_p2p_upgrading,
                    )?;
                    super::shared_routes::send_subroute_accept_response_with_upgrade(
                        &mut session, authenticated.local_id, authenticated.peer_id,
                        authenticated.logi_conn_id, &authenticated.keys, upgrade_reply,
                    )?;
                }
            }
            let accepted_mc_quick_request = if !direct && reused_d2d {
                accepted_request.clone()
            } else {
                None
            };
            return Ok(AuthenticatedWlan {
                session,
                peer: authenticated.peer,
                keys: authenticated.keys,
                fallback_keys: authenticated.fallback_keys,
                display: authenticated.peer_display,
                route_ids: (authenticated.local_id, authenticated.peer_id, authenticated.logi_conn_id),
                key_indices: (authenticated.local_key_index, authenticated.peer_key_index),
                direction: ChannelDirection::Inbound,
                root_connected: accepted_request.is_some(),
                reused_d2d,
                message_center_root: !direct,
                direct_request: if direct { accepted_request } else { None },
                accepted_mc_quick_request,
                direct_request_p2p_upgrading,
                pending,
                #[cfg(test)]
                test_lan_ips: None,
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

    #[test]
    fn outbound_quick_accepts_hyperos_minimal_reciprocal_and_enforces_encrypted_response() {
        use crate::wire::{
            logical_channel::encode_protocol_miconnect_frame,
            netbus_frame::{
                build_miconnect_logical_frame, encode_logi_conn_inner_frame,
                response_inner_frame, sync_info_inner_frame, LogiConnResponseFrame,
                LogiConnSyncInfoFrame, UidFeatureInfo,
            },
        };

        let authority = TestAuthority::new();
        let (_, server_identity) = authority.identity("fixture-account");
        let (_, client_identity) = authority.identity("fixture-account");
        let expected = ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
        let root = std::env::temp_dir().join(format!("sdk-quick-hyperos-{}", uuid::Uuid::new_v4()));
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root),
            &client_identity,
            StopToken::default(),
        )
        .unwrap();
        let (leaf, issuer) = server_identity.verified_enrolled_material().unwrap();
        let verified_peer =
            crate::identity::x509::verify_xiaomi_leaf_at(&leaf, &issuer, crate::util::clock::unix_seconds())
                .unwrap();
        stores
            .record_device_auth(&client_identity, &verified_peer, 11, 22, [0x42; 32])
            .unwrap();

        let (Some(mut quick), _) = OutboundQuick::select(Some(expected), &stores).unwrap() else {
            panic!("应当找到已持久化的快速连接候选");
        };
        let auth = ClientAuthSession::new(&client_identity, None).unwrap();
        let reverse_keys = crate::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key([0x42; 32]);

        // 正例：真实 HyperOS 互惠 SyncInfo 可能携带 remote_id=0、空 service_name、trust_level=0、timeout=0 且省略 encrypted_cred。
        let sync_body = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 0,
            trust_level: 0,
            device_key: 11,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&server_identity.uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        }))
        .unwrap();
        let sync_frame = LogiConnFrame {
            local_id: 9,
            remote_id: 0,
            logi_conn_id: auth.logi_conn_id,
            encrypt: false,
            data: sync_body,
        };
        assert!(matches!(
            quick.handle(&auth, &sync_frame, &client_identity.uid).unwrap(),
            QuickProgress::AwaitingResponse
        ));

        // 负例：未开启 D2D 加密的 Response 不得推进为已连接。
        let plain_resp_body = encode_logi_conn_inner_frame(&response_inner_frame(LogiConnResponseFrame {
            status: 0,
            description: String::new(),
            private_data: Vec::new(),
            field3_enabled: true,
            tunnel_capacity: None,
        }))
        .unwrap();
        let plain_resp = LogiConnFrame {
            local_id: 9,
            remote_id: u32::from(auth.local_id),
            logi_conn_id: auth.logi_conn_id,
            encrypt: false,
            data: plain_resp_body,
        };
        assert!(quick.handle(&auth, &plain_resp, &client_identity.uid).is_err());

        // 正例：经对端 D2D 出站密钥加密认证的 Response(status=0) 完成快连。
        let resp_outer = encode_protocol_miconnect_frame(
            9,
            auth.local_id,
            auth.logi_conn_id,
            &response_inner_frame(LogiConnResponseFrame {
                status: 0,
                description: String::new(),
                private_data: Vec::new(),
                field3_enabled: true,
                tunnel_capacity: None,
            }),
            Some(&reverse_keys),
        )
        .unwrap();
        let enc_resp = decode_miconnect_frame(&resp_outer)
            .unwrap()
            .frame_v0
            .unwrap()
            .logi_conn_frames
            .into_iter()
            .next()
            .unwrap();
        assert!(matches!(
            quick.handle(&auth, &enc_resp, &client_identity.uid).unwrap(),
            QuickProgress::Connected(9)
        ));

        // 负例：账号不匹配的 SyncInfo 仍被严格拒绝。
        let (Some(mut mismatch_quick), _) = OutboundQuick::select(Some(expected), &stores).unwrap() else {
            panic!("应当重新选出快速连接候选");
        };
        let bad_sync = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 0,
            trust_level: 0,
            device_key: 11,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo::for_account_uid("other-account").unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        }))
        .unwrap();
        let bad_bytes = build_miconnect_logical_frame(9, 0, auth.logi_conn_id, false, &bad_sync).unwrap();
        let bad_frame = decode_miconnect_frame(&bad_bytes)
            .unwrap()
            .frame_v0
            .unwrap()
            .logi_conn_frames
            .into_iter()
            .next()
            .unwrap();
        assert!(mismatch_quick.handle(&auth, &bad_frame, &client_identity.uid).is_err());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn outbound_quick_rejection_preserves_embedded_auth_and_stays_unauthenticated() {
        use crate::wire::netbus_frame::{
            auth_handshake_inner_frame, encode_logi_conn_inner_frame, sync_info_inner_frame,
            AuthHandshakeFrame, LogiConnSyncInfoFrame, UidFeatureInfo,
        };

        let authority = TestAuthority::new();
        let (_, server_identity) = authority.identity("fixture-account");
        let (_, client_identity) = authority.identity("fixture-account");
        let expected = ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
        let root = std::env::temp_dir().join(format!("sdk-quick-reject-{}", uuid::Uuid::new_v4()));
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root),
            &client_identity,
            StopToken::default(),
        )
        .unwrap();
        let (leaf, issuer) = server_identity.verified_enrolled_material().unwrap();
        let verified_peer =
            crate::identity::x509::verify_xiaomi_leaf_at(&leaf, &issuer, crate::util::clock::unix_seconds())
                .unwrap();
        stores
            .record_device_auth(&client_identity, &verified_peer, 11, 22, [0x42; 32])
            .unwrap();

        let (Some(mut quick), _) = OutboundQuick::select(Some(expected), &stores).unwrap() else {
            panic!("应当找到快速连接候选");
        };
        let auth = ClientAuthSession::new(&client_identity, None).unwrap();
        let embedded = encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 99,
            data: vec![1, 2, 3, 4],
        }))
        .unwrap();
        let reject_body = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 0,
            trust_level: 0,
            device_key: 0,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&server_identity.uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: embedded,
        }))
        .unwrap();
        let reject_frame = LogiConnFrame {
            local_id: 7,
            remote_id: 0,
            logi_conn_id: auth.logi_conn_id,
            encrypt: false,
            data: reject_body,
        };
        match quick.handle(&auth, &reject_frame, &client_identity.uid).unwrap() {
            QuickProgress::Rejected {
                peer_id: 7,
                embedded_auth: Some(auth_frame),
            } => {
                assert_eq!(auth_frame.key_index, 99);
                assert_eq!(auth_frame.data, vec![1, 2, 3, 4]);
            }
            _ => panic!("快连拒绝帧必须保留 peer_id 与内嵌握手载荷且不得认证通过"),
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn quick_failure_retry_skips_transport_and_cancel_but_keeps_timeout_and_auth() {
        let kcp_transport = anyhow::Error::new(kcp::Error::IoError(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "udp unreachable",
        )))
        .context("update Xiaomi KCP state machine");
        assert!(!should_retry_full_auth_after_quick_failure(&kcp_transport));

        let cancelled = anyhow::Error::new(crate::driver_api::StopRequested).context("代次停止");
        assert!(!should_retry_full_auth_after_quick_failure(&cancelled));

        let timed_out = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "WLAN 物理认证超时",
        ));
        assert!(should_retry_full_auth_after_quick_failure(&timed_out));

        let auth_rejected = anyhow::anyhow!("对端拒绝物理同步");
        assert!(should_retry_full_auth_after_quick_failure(&auth_rejected));

        let identity_mismatch = super::super::quick_auth::validate_expected_peer(
            &{
                let authority = TestAuthority::new();
                let (_, other) = authority.identity("fixture-account");
                let (leaf, issuer) = other.verified_enrolled_material().unwrap();
                crate::identity::x509::verify_xiaomi_leaf_at(
                    &leaf,
                    &issuer,
                    crate::util::clock::unix_seconds(),
                )
                .unwrap()
            },
            Some(ShortDeviceId::from_hex("01020304").unwrap()),
            None,
        )
        .unwrap_err();
        assert!(!should_retry_full_auth_after_quick_failure(&identity_mismatch));
    }
}
