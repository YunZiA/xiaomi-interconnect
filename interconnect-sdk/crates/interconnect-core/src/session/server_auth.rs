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
use crate::domain::failure::{HandshakeError, HandshakeErrorKind, HandshakeRejectStage};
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
use crate::wire::netbus_frame::LogiConnInnerFrame;
use crate::wire::netbus_frame::LogiConnRequestFrame;
use crate::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::wire::trans_packet::encode_trans_packet;
use anyhow::bail;
use anyhow::Context;

fn keys_equal(a: &DirectionalD2dKeys, b: &DirectionalD2dKeys) -> bool {
    a.inbound == b.inbound && a.outbound == b.outbound
}

/// 唯一根线路解密与密钥晋升原语。
///
/// - 明文帧（`encrypted == false`）仅执行解码，绝不清空或遍历 `fallback_keys`；
/// - 密文帧（`encrypted == true`）主 `keys` 成功时立即清空 `fallback_keys`，避免旧中间密钥长期残留；
/// - 密文帧主 `keys` 失败且某候选成功时，将该候选原地晋升为主 `keys` 并清空其余候选。
pub(crate) fn open_with_key_promotion<T>(
    keys: &mut DirectionalD2dKeys,
    fallback_keys: &mut Vec<DirectionalD2dKeys>,
    encrypted: bool,
    mut op: impl FnMut(&DirectionalD2dKeys) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if !encrypted {
        return op(keys);
    }
    match op(keys) {
        Ok(value) => {
            fallback_keys.clear();
            Ok(value)
        }
        Err(primary_err) => {
            for idx in 0..fallback_keys.len() {
                if let Ok(value) = op(&fallback_keys[idx]) {
                    *keys = fallback_keys.swap_remove(idx);
                    fallback_keys.clear();
                    return Ok(value);
                }
            }
            Err(primary_err)
        }
    }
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

impl AuthenticatedLogicalContext {
    /// 解码逻辑控制帧并在加密首帧命中候选密钥时原地晋升主 `keys`。
    pub(crate) fn decode_logical_frame(
        &mut self,
        logical: &LogiConnFrame,
    ) -> anyhow::Result<LogiConnInnerFrame> {
        open_with_key_promotion(
            &mut self.keys,
            &mut self.fallback_keys,
            logical.encrypt,
            |keys| decode_protocol_logical_frame(logical, Some(keys)),
        )
    }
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
    if has_quick == initial.sync_info.encrypted_cred.is_empty() {
        return Err(HandshakeError::local_gate(
            HandshakeErrorKind::AuthenticationFailed,
            HandshakeRejectStage::InvalidQuickCredential,
            "快速连接密钥与凭据不完整",
        )
        .into());
    }
    let credentials = stores.trusted_peers.credentials().cloned().collect();
    if !has_quick {
        return Ok(PreparedInboundAuthentication::DeviceAuth(LogicalAuthSession::from_initial(
            initial, peer_display, identity, credentials,
        )?));
    }
    match resolve_quick_request(&initial, peer_did_candidates, stores, decode_request) {
        Ok(resolved) => {
            validate_quick(&initial, &resolved)?;
            if !resolved.peer.subject.matches_account(&identity.uid) {
                return Err(HandshakeError::local_gate(
                    HandshakeErrorKind::AuthenticationFailed,
                    HandshakeRejectStage::AccountMismatch,
                    "快速连接记录属于其他账号",
                )
                .into());
            }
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
            .map_err(|error| {
                HandshakeError::local_gate(
                    HandshakeErrorKind::AuthenticationFailed,
                    HandshakeRejectStage::DeviceAuthFailed,
                    format!("process Xiaomi DeviceAuth initial client payload: {error:#}"),
                )
            })?;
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
                if disconnect.status != 0 {
                    return Err(HandshakeError::wire_reject(
                        HandshakeErrorKind::Disconnected,
                        disconnect.status,
                        format!(
                            "phone disconnected the Xiaomi logical connection (status={})",
                            disconnect.status
                        ),
                    )
                    .into());
                }
                return Err(HandshakeError::local_gate(
                    HandshakeErrorKind::Disconnected,
                    HandshakeRejectStage::DeviceAuthFailed,
                    "phone disconnected the Xiaomi logical connection (status=0)",
                )
                .into());
            }
            _ => {
                return Err(HandshakeError::local_gate(
                    HandshakeErrorKind::InvalidState,
                    HandshakeRejectStage::DeviceAuthFailed,
                    "Xiaomi logical connection advanced before DeviceAuth completed",
                )
                .into());
            }
        };
        if let Some(Some(code)) = super::client_auth::handshake_alert(&auth.data) {
            let status = u32::try_from(code).ok();
            return Err(match status {
                Some(code) if code != 0 => HandshakeError::wire_reject(
                    HandshakeErrorKind::AuthenticationFailed,
                    code,
                    format!("Xiaomi DeviceAuth received peer Alert (code={code})"),
                ),
                _ => HandshakeError::local_gate(
                    HandshakeErrorKind::AuthenticationFailed,
                    HandshakeRejectStage::DeviceAuthFailed,
                    format!("Xiaomi DeviceAuth received peer Alert (code={code})"),
                ),
            }
            .into());
        }
        if self.handshake.phase() == SameAccountServerPhase::Complete {
            return Err(HandshakeError::local_gate(
                HandshakeErrorKind::InvalidState,
                HandshakeRejectStage::DeviceAuthFailed,
                "Xiaomi DeviceAuth sent an extra frame after completion",
            )
            .into());
        }
        if auth.key_index != 0 && auth.key_index != self.peer_key_index {
            if !post_auth && !awaiting_fallback && self.peer_key_index != 0 {
                return Err(HandshakeError::local_gate(
                    HandshakeErrorKind::AuthenticationFailed,
                    HandshakeRejectStage::DeviceAuthFailed,
                    "Xiaomi DeviceAuth peer key index changed during handshake",
                )
                .into());
            }
            self.peer_key_index = auth.key_index;
        }
        if post_auth && self.peer_key_index != 0 {
            self.record_auth_stage_key(self.peer_key_index, identity, stores)?;
        }
        let response = self
            .handshake
            .handle_client_payload(&auth.data)
            .map_err(|error| {
                HandshakeError::local_gate(
                    HandshakeErrorKind::AuthenticationFailed,
                    HandshakeRejectStage::DeviceAuthFailed,
                    format!("process Xiaomi DeviceAuth client payload: {error:#}"),
                )
            })?;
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
        let primary_keys = DirectionalD2dKeys::from_shared_session_key(session_key);
        let mut fallback_keys: Vec<DirectionalD2dKeys> = Vec::new();
        let mut push_unique = |candidate: DirectionalD2dKeys| {
            if !keys_equal(&candidate, &primary_keys)
                && !fallback_keys.iter().any(|existing| keys_equal(existing, &candidate))
            {
                fallback_keys.push(candidate);
            }
        };
        if let Some(auth_key) = self.handshake.auth_session_key() {
            push_unique(DirectionalD2dKeys::from_shared_session_key(*auth_key));
        }
        if let Some(d2d) = self.handshake.d2d_key() {
            push_unique(DirectionalD2dKeys::from_shared_session_key(*d2d));
        }
        if let Some(transport) = self.transport_keys.as_ref() {
            push_unique(transport.clone());
        }
        let connected = AuthenticatedLogicalContext {
            local_id: self.local_id,
            peer_id: self.peer_id,
            logi_conn_id: self.logi_conn_id,
            local_key_index: self.local_key_index,
            peer_key_index: self.peer_key_index,
            peer,
            keys: primary_keys,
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

#[cfg(test)]
mod fallback_key_tests {
    use super::*;

    #[test]
    fn open_with_key_promotion_preserves_candidates_on_plaintext_and_promotes_on_encrypted_hit() {
        let primary = DirectionalD2dKeys::from_shared_session_key([0x11; 32]);
        let auth_stage = DirectionalD2dKeys::from_shared_session_key([0x22; 32]);
        let other = DirectionalD2dKeys::from_shared_session_key([0x33; 32]);

        // 1. 明文帧不得提前清空 fallback_keys。
        let mut keys = primary.clone();
        let mut fallbacks = vec![auth_stage.clone(), other.clone()];
        let clear = open_with_key_promotion(&mut keys, &mut fallbacks, false, |_| Ok(42)).unwrap();
        assert_eq!(clear, 42);
        assert_eq!(fallbacks.len(), 2);

        // 2. 加密首帧由 auth_stage 加密时，原地晋升 auth_stage 为主 keys 并清空其余候选。
        let peer_auth_cipher = auth_stage.seal_outbound(b"fixture-request").unwrap();
        let opened = open_with_key_promotion(&mut keys, &mut fallbacks, true, |k| {
            k.open_inbound(&peer_auth_cipher)
        })
        .unwrap();
        assert_eq!(opened, b"fixture-request");
        assert_eq!(keys.inbound, auth_stage.inbound);
        assert_eq!(keys.outbound, auth_stage.outbound);
        assert!(fallbacks.is_empty());

        // 3. 加密首帧命中主 keys 后立即清空 fallback_keys，旧候选不再被接受。
        let mut keys2 = primary.clone();
        let mut fallbacks2 = vec![auth_stage.clone()];
        let peer_primary_cipher = primary.seal_outbound(b"fixture-primary").unwrap();
        let opened2 = open_with_key_promotion(&mut keys2, &mut fallbacks2, true, |k| {
            k.open_inbound(&peer_primary_cipher)
        })
        .unwrap();
        assert_eq!(opened2, b"fixture-primary");
        assert!(fallbacks2.is_empty());
        assert!(open_with_key_promotion(&mut keys2, &mut fallbacks2, true, |k| {
            k.open_inbound(&peer_auth_cipher)
        })
        .is_err());
    }
}
