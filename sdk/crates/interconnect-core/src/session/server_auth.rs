//! 被动逻辑会话的认证状态机；完成后仅交付已认证路由上下文。
use super::identity::IdentityStores;
use super::identity::PeerDisplayInfo;
use super::protocol::decode_authenticated_request;
use super::protocol::random_nonzero_u32;
use super::protocol::random_nonzero_u8;
use super::protocol::InitialLogicalSync;
use super::{quick_auth::{resolve_quick_request, QuickKeyUnavailable, ResolvedQuickRequest}, shared_routes::encode_auth_reciprocal_sync_info_with_profile};
use crate::auth::chain::SameAccountServerHandshake;
use crate::auth::chain::SameAccountServerPhase;
use crate::auth::d2d_cipher::DirectionalD2dKeys;
use crate::auth::trusted_auth::TrustedPeerCredential;
use crate::identity::cert_enrol::DeviceIdentity;
use crate::identity::x509::VerifiedXiaomiPeer;
use crate::wire::kcp::XiaomiKcpSession;
use crate::wire::logical_channel::decode_protocol_logical_frame;
use crate::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::wire::netbus_frame::auth_handshake_inner_frame;
use crate::wire::netbus_frame::decode_sync_info_embedded_frame;
use crate::wire::netbus_frame::logi_conn_inner_frame;
use crate::wire::netbus_frame::AuthHandshakeFrame;
use crate::wire::netbus_frame::LogiConnFrame;
use crate::wire::netbus_frame::LogiConnRequestFrame;
use crate::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::wire::trans_packet::encode_trans_packet;
use anyhow::bail;
use anyhow::Context;

/// 每条物理连接的 DeviceAuth 状态；密钥和握手材料不提供 Debug。
pub struct QuickFallbackContext<'a> {
    pub local_id: u8,
    pub peer_id: u8,
    pub logi_conn_id: u32,
    pub allow_auth_fallback: bool,
    pub pending_request: &'a mut Option<LogiConnRequestFrame>,
    pub peer: &'a VerifiedXiaomiPeer,
    pub keys: &'a DirectionalD2dKeys,
    pub peer_service: &'a str,
    pub peer_display: &'a PeerDisplayInfo,
}

/// 证书握手已完成，可由通道层据此继续业务协商。
pub struct AuthenticatedLogicalContext {
    pub local_id: u8,
    pub peer_id: u8,
    pub logi_conn_id: u32,
    pub local_key_index: u32,
    pub peer_key_index: u32,
    pub peer: VerifiedXiaomiPeer,
    pub keys: DirectionalD2dKeys,
    pub fallback_keys: Vec<DirectionalD2dKeys>,
    pub pending_request: Option<LogiConnRequestFrame>,
    pub peer_service: String,
    pub peer_display: PeerDisplayInfo,
}

pub struct QuickAuthenticatedContext {
    pub authentication: AuthenticatedLogicalContext,
    pub sync_timeout: u32,
    pub sync_trust_level: u32,
}

pub enum PreparedInboundAuthentication {
    DeviceAuth(LogicalAuthSession),
    Quick(QuickAuthenticatedContext),
}

/// 首联、已认证 D2D 快速引导与明确快速拒绝共用同一个入站选择器。
/// 具体业务只提供请求验证和服务准入，不能选择跳过认证的分支。
#[allow(clippy::too_many_arguments)]
pub fn prepare_inbound_authentication(
    initial: InitialLogicalSync,
    peer_did_candidates: &[String],
    peer_display: PeerDisplayInfo,
    identity: DeviceIdentity,
    stores: &IdentityStores,
    decode_request: impl Fn(&[u8]) -> anyhow::Result<LogiConnRequestFrame>,
    validate_quick: impl Fn(&InitialLogicalSync, &ResolvedQuickRequest) -> anyhow::Result<()>,
) -> anyhow::Result<PreparedInboundAuthentication> {
    let has_quick = initial.sync_info.device_key != 0;
    anyhow::ensure!(has_quick != initial.sync_info.encrypted_cred.is_empty(), "快速连接密钥与凭据不完整");
    let credentials = stores.trusted_peers.credentials().cloned().collect();
    if !has_quick {
        return Ok(PreparedInboundAuthentication::DeviceAuth(LogicalAuthSession::from_initial(
            initial, peer_display, identity, credentials,
        )?));
    }
    match resolve_quick_request(&initial, peer_did_candidates, stores, decode_request) {
        Ok(resolved) => {
            validate_quick(&initial, &resolved)?;
            anyhow::ensure!(resolved.peer.subject.matches_account(&identity.uid), "快速连接记录属于其他账号");
            let local_key_index = resolved.key.local_key_index();
            let peer_key_index = resolved.key.peer_key_index();
            tracing::debug!(
                local_selector = initial.sync_info.device_key == local_key_index,
                peer_selector = initial.sync_info.device_key == peer_key_index,
                "快速密钥选择完成"
            );
            Ok(PreparedInboundAuthentication::Quick(QuickAuthenticatedContext {
                sync_timeout: initial.sync_info.timeout,
                sync_trust_level: initial.sync_info.trust_level,
                authentication: AuthenticatedLogicalContext {
                    local_id: random_nonzero_u8(),
                    peer_id: initial.peer_id(),
                    logi_conn_id: initial.logical.logi_conn_id,
                    local_key_index, peer_key_index,
                    peer: resolved.peer,
                    keys: resolved.key.into_keys(),
                    fallback_keys: Vec::new(),
                    peer_service: resolved.request.service_name.clone(),
                    pending_request: Some(resolved.request),
                    peer_display,
                },
            }))
        }
        Err(error) if error.downcast_ref::<QuickKeyUnavailable>().is_some() => {
            Ok(PreparedInboundAuthentication::DeviceAuth(LogicalAuthSession::from_quick_rejected(
                initial, peer_display, identity, credentials,
            )?))
        }
        Err(error) => Err(error),
    }
}

pub struct LogicalAuthSession {
    pub local_id: u8,
    pub peer_id: u8,
    pub logi_conn_id: u32,
    pub local_key_index: u32,
    pub peer_key_index: u32,
    pub initial_auth_response: Option<Vec<u8>>,
    pub pending_request: Option<LogiConnRequestFrame>,
    /// 快速连接回退的 DeviceAuth 仍保持在已加密的逻辑路由内，直到替换握手派生出新的会话密钥；
    /// 首次建联的 DeviceAuth 则没有外层 D2D 加密保护。
    pub transport_keys: Option<DirectionalD2dKeys>,
    pub handshake: SameAccountServerHandshake,
    pub auth_key_recorded: bool,
    pub auth_peer_key_index: Option<u32>,
    /// 手机端的快速连接回退仅执行 Auth 阶段，随后直接发送通道 Request；
    /// 首次建联的 DeviceAuth 还会继续执行 AccountPair 阶段。
    pub auth_only: bool,
    /// 来自手机端初始 SyncInfo 的服务名，在互惠应答中原样回显以通过手机端的快速连接服务校验。
    pub peer_service: String,
    pub peer_display: PeerDisplayInfo,
    sync_profile: (u32, u32),
}

impl LogicalAuthSession {
    pub fn from_initial(
        initial: InitialLogicalSync,
        peer_display: PeerDisplayInfo,
        identity: DeviceIdentity,
        peer_credentials: Vec<TrustedPeerCredential>,
    ) -> anyhow::Result<Self> {
        let embedded = decode_sync_info_embedded_frame(&initial.sync_info)?
            .context("Xiaomi initial sync-info omitted embedded DeviceAuth")?;
        let auth = match embedded.frame {
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => auth,
            _ => bail!("Xiaomi sync-info embedded frame is not DeviceAuth"),
        };

        let local_key_index = random_nonzero_u32();
        let peer_key_index = auth.key_index;
        let mut handshake = SameAccountServerHandshake::with_peer_candidates(
            identity,
            Vec::new(),
            None,
            peer_credentials,
        )
        .context("initialize Xiaomi same-account server handshake")?;
        let response = handshake
            .handle_client_payload(&auth.data)
            .context("process Xiaomi DeviceAuth initial client payload")?;
        Ok(Self {
            local_id: random_nonzero_u8(),
            peer_id: initial.peer_id(),
            logi_conn_id: initial.logical.logi_conn_id,
            local_key_index,
            peer_key_index,
            initial_auth_response: Some(response),
            pending_request: None,
            transport_keys: None,
            handshake,
            auth_key_recorded: false,
            auth_peer_key_index: None,
            auth_only: false,
            peer_service: initial.sync_info.service_name.clone(),
            peer_display,
            sync_profile: (initial.sync_info.timeout, initial.sync_info.trust_level),
        })
    }

    pub fn from_quick_rejected(
        initial: InitialLogicalSync,
        peer_display: PeerDisplayInfo,
        identity: DeviceIdentity,
        peer_credentials: Vec<TrustedPeerCredential>,
    ) -> anyhow::Result<Self> {
        let mut handshake = SameAccountServerHandshake::with_peer_candidates(
            identity,
            Vec::new(),
            None,
            peer_credentials,
        )
        .context("initialize Xiaomi same-account server handshake")?;
        let _ = &mut handshake;
        Ok(Self {
            local_id: random_nonzero_u8(),
            peer_id: initial.peer_id(),
            logi_conn_id: initial.logical.logi_conn_id,
            local_key_index: random_nonzero_u32(),
            peer_key_index: 0,
            initial_auth_response: None,
            pending_request: None,
            transport_keys: None,
            handshake,
            auth_key_recorded: false,
            auth_peer_key_index: None,
            auth_only: true,
            peer_service: initial.sync_info.service_name.clone(),
            peer_display,
            sync_profile: (initial.sync_info.timeout, initial.sync_info.trust_level),
        })
    }

    pub fn from_quick_fallback(
        route: QuickFallbackContext<'_>,
        auth: AuthHandshakeFrame,
        identity: DeviceIdentity,
    ) -> anyhow::Result<Self> {
        if !route.allow_auth_fallback {
            bail!("Xiaomi DeviceAuth fallback arrived outside quick-connect acknowledgement");
        }
        if auth.key_index == 0 {
            bail!("Xiaomi DeviceAuth fallback used a zero peer key index");
        }
        let pending_request = route
            .pending_request
            .take()
            .context("Xiaomi quick-connect fallback lost its authenticated request")?;
        let sync_profile = (pending_request.timeout, pending_request.trust_level);
        let local_key_index = random_nonzero_u32();
        let peer_key_index = auth.key_index;
        let expected_peer = TrustedPeerCredential::from_verified(&route.peer);
        let mut handshake =
            SameAccountServerHandshake::new(identity, Vec::new(), Some(expected_peer))
                .context("initialize Xiaomi fallback same-account server handshake")?;
        let response = handshake
            .handle_client_payload(&auth.data)
            .context("process Xiaomi fallback DeviceAuth initial client payload")?;
        Ok(Self {
            local_id: route.local_id,
            peer_id: route.peer_id,
            logi_conn_id: route.logi_conn_id,
            local_key_index,
            peer_key_index,
            initial_auth_response: Some(response),
            pending_request: Some(pending_request),
            transport_keys: Some(route.keys.clone()),
            handshake,
            auth_key_recorded: false,
            auth_peer_key_index: None,
            auth_only: true,
            peer_service: route.peer_service.to_owned(),
            peer_display: route.peer_display.clone(),
            sync_profile,
        })
    }

    pub fn send_initial_flights(
        &mut self,
        session: &mut XiaomiKcpSession,
        account_uid: &str,
    ) -> anyhow::Result<()> {
        for packet in self.initial_flights(account_uid)? {
            session.send_message(&packet)?;
        }
        Ok(())
    }

    /// 生成认证首次线路帧；WLAN 与 GATT 各自负责实际可靠传输。
    pub fn initial_flights(&mut self, account_uid: &str) -> anyhow::Result<Vec<Vec<u8>>> {
        let reciprocal = encode_auth_reciprocal_sync_info_with_profile(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            account_uid,
            &self.peer_service,
            self.sync_profile.0,
            self.sync_profile.1,
        )?;
        let mut packets = vec![encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?];
        if let Some(response) = self.initial_auth_response.take() {
            let outer = self.encode_auth_payload(&response)?;
            packets.push(encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?);
        } else {
            println!("快速密钥不可用，已发送认证式应答，等待手机回退到设备认证。");
        }
        Ok(packets)
    }

    pub fn send_initial_auth_response(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> anyhow::Result<()> {
        let response = self
            .initial_auth_response
            .take()
            .context("Xiaomi initial DeviceAuth response was already sent")?;
        self.send_auth_payload(session, &response)
    }

    pub fn record_auth_stage_key(
        &mut self,
        peer_key_index: u32,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
    ) -> anyhow::Result<()> {
        if peer_key_index == 0 {
            return Ok(());
        }
        if self.auth_key_recorded && self.auth_peer_key_index == Some(peer_key_index) {
            return Ok(());
        }
        let (Some(key), Some(peer)) = (
            self.handshake
                .auth_session_key()
                .or_else(|| self.handshake.d2d_key()),
            self.handshake.auth_resolved_peer(),
        ) else {
            return Ok(());
        };
        let verified = VerifiedXiaomiPeer {
            subject: peer.subject()?,
            public_key: peer.public_key_bytes()?,
        };
        stores.record_device_auth(
            identity,
            &verified,
            self.local_key_index,
            peer_key_index,
            *key,
        )?;
        self.auth_key_recorded = true;
        if self.auth_peer_key_index.is_none() {
            self.auth_peer_key_index = Some(peer_key_index);
        }
        println!("同账号认证阶段密钥已记录，可用于手机快速重连。");
        Ok(())
    }

    pub fn encode_auth_payload(&self, handshake_payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.local_key_index,
            data: handshake_payload.to_vec(),
        });
        encode_protocol_miconnect_frame(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            &inner,
            self.transport_keys.as_ref(),
        )
    }

    pub fn send_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        handshake_payload: &[u8],
    ) -> anyhow::Result<()> {
        let outer = self.encode_auth_payload(handshake_payload)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("send Xiaomi DeviceAuth response")
    }

    pub fn handle_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
        service_allowed: impl Fn(&str) -> bool,
    ) -> anyhow::Result<Option<AuthenticatedLogicalContext>> {
        self.handle_frame_with_sender(logical, identity, stores, service_allowed,
            |packet| session.send_message(packet))
    }

    /// 运输无关的认证推进。调用方负责把输出帧送回原物理连接，只有完整认证结果可用于建立路由。
    pub fn handle_frame_with_sender(
        &mut self,
        logical: LogiConnFrame,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
        service_allowed: impl Fn(&str) -> bool,
        mut send: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<AuthenticatedLogicalContext>> {
        // Auth 阶段密钥在 Auth ClientFinished 成功时记录，或在 AccountPair 续传提供非零对端密钥索引时记录。
        if let Some(key) = self.handshake.auth_session_key() {
            self.transport_keys = Some(DirectionalD2dKeys::from_shared_session_key(*key));
        }
        let post_auth = matches!(
            self.handshake.phase(),
            SameAccountServerPhase::WaitAccountPairClientNotify
                | SameAccountServerPhase::WaitAccountPairClientFinished
        );
        let awaiting_fallback = self.initial_auth_response.is_none();
        if logical.logi_conn_id != self.logi_conn_id {
            if !post_auth && !awaiting_fallback {
                self.validate_route(&logical)?;
            }
            self.logi_conn_id = logical.logi_conn_id;
        }
        if awaiting_fallback || post_auth {
            if logical.local_id != 0 {
                self.peer_id = logical.local_id as u8;
            }
            if logical.remote_id != 0 {
                self.local_id = logical.remote_id as u8;
            }
        }
        self.validate_route(&logical)?;
        let inner = decode_protocol_logical_frame(&logical, self.transport_keys.as_ref())
            .context("decode Xiaomi DeviceAuth logical frame")?;
        let auth = match inner.frame {
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => auth,
            Some(logi_conn_inner_frame::Frame::Disconnect(disconnect)) => {
                bail!(
                    "phone disconnected the Xiaomi logical connection (status={})",
                    disconnect.status
                )
            }
            _ => bail!("Xiaomi logical connection advanced before DeviceAuth completed"),
        };
        if self.handshake.phase() == SameAccountServerPhase::Complete {
            bail!("Xiaomi DeviceAuth sent an extra frame after completion");
        }
        if auth.key_index != 0 && auth.key_index != self.peer_key_index {
            if !post_auth && !awaiting_fallback && self.peer_key_index != 0 {
                bail!("Xiaomi DeviceAuth peer key index changed during handshake");
            }
            self.peer_key_index = auth.key_index;
        }
        if post_auth && self.peer_key_index != 0 {
            self.record_auth_stage_key(self.peer_key_index, identity, stores)?;
        }
        let response = self
            .handshake
            .handle_client_payload(&auth.data)
            .context("process Xiaomi DeviceAuth client payload")?;
        let outer = self.encode_auth_payload(&response)?;
        send(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?)?;
        if self.handshake.phase() == SameAccountServerPhase::WaitAccountPairClientNotify {
            self.record_auth_stage_key(self.peer_key_index, identity, stores)?;
        }
        if self.auth_only
            && self.handshake.phase() == SameAccountServerPhase::WaitAccountPairClientNotify
        {
            self.handshake
                .complete_after_auth()
                .context("complete Xiaomi Auth-only DeviceAuth")?;
        }
        if self.handshake.phase() != SameAccountServerPhase::Complete {
            return Ok(None);
        }

        let session_key = *self
            .handshake
            .session_key()
            .context("Xiaomi DeviceAuth completed without a session key")?;
        let peer = self
            .handshake
            .peer()
            .cloned()
            .context("Xiaomi DeviceAuth completed without a verified peer")?;
        if self.auth_key_recorded && self.auth_peer_key_index == Some(self.peer_key_index) {
            if let Some(auth_key) = self
                .handshake
                .auth_session_key()
                .or_else(|| self.handshake.d2d_key())
                .copied()
            {
                if auth_key != session_key {
                    let alt_peer_key_index = if (self.peer_key_index ^ 0x8000_0000) != 0 {
                        self.peer_key_index ^ 0x8000_0000
                    } else {
                        1
                    };
                    stores.record_device_auth(
                        identity,
                        &peer,
                        self.local_key_index,
                        alt_peer_key_index,
                        auth_key,
                    )?;
                }
            }
        }
        if self.peer_key_index != 0 {
            stores.record_device_auth(
                identity,
                &peer,
                self.local_key_index,
                self.peer_key_index,
                session_key,
            )?;
        }

        let peer_private_data = self
            .handshake
            .peer_private_data()
            .unwrap_or_default()
            .to_vec();
        let request_from_auth = if peer_private_data.is_empty() {
            None
        } else {
            Some(decode_authenticated_request(&peer_private_data, service_allowed)?)
        };
        let pending_request = match (self.pending_request.take(), request_from_auth) {
            (Some(quick), Some(authenticated)) if quick != authenticated => {
                bail!("Xiaomi fallback DeviceAuth changed the authenticated logical request")
            }
            (Some(quick), _) => Some(quick),
            (None, authenticated) => authenticated,
        };
        let mut fallback_keys = Vec::new();
        if let Some(auth_key) = self.handshake.auth_session_key() {
            if *auth_key != session_key {
                fallback_keys.push(DirectionalD2dKeys::from_shared_session_key(*auth_key));
            }
        }
        if let Some(d2d) = self.handshake.d2d_key() {
            if *d2d != session_key {
                fallback_keys.push(DirectionalD2dKeys::from_shared_session_key(*d2d));
            }
        }
        if let Some(transport) = self.transport_keys.as_ref() {
            fallback_keys.push(transport.clone());
        }
        let connected = AuthenticatedLogicalContext {
            local_id: self.local_id,
            peer_id: self.peer_id,
            logi_conn_id: self.logi_conn_id,
            local_key_index: self.local_key_index,
            peer_key_index: self.peer_key_index,
            peer,
            keys: DirectionalD2dKeys::from_shared_session_key(session_key),
            fallback_keys,
            pending_request,
            peer_service: self.peer_service.clone(),
            peer_display: self.peer_display.clone(),
        };
        Ok(Some(connected))
    }

    pub fn validate_route(&self, logical: &LogiConnFrame) -> anyhow::Result<()> {
        if logical.logi_conn_id != self.logi_conn_id {
            bail!("Xiaomi logical protocol used an unexpected connection id");
        }
        if logical.local_id != 0 && logical.local_id != u32::from(self.peer_id) {
            bail!("Xiaomi logical protocol used an unexpected peer network id");
        }
        if logical.remote_id != 0 && logical.remote_id != u32::from(self.local_id) {
            bail!("Xiaomi logical protocol used an unexpected local network id");
        }
        Ok(())
    }
}
