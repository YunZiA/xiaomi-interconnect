//! 主动建立的逻辑认证会话。认证结果仅在证书握手完成后供通道层使用。

use super::constants::{LOGICAL_SYNC_TIMEOUT_MS, MESSAGE_CENTER_SYNC_SERVICE, SAME_ACCOUNT_TRUST_LEVEL};
use super::protocol::{random_nonzero_u32, random_nonzero_u8};
use crate::auth::{
    chain::{SameAccountClientHandshake, SameAccountClientPhase},
    d2d_cipher::DirectionalD2dKeys,
    key_agree::{HandshakeFrame, HandshakeMessageType},
    trusted_auth::TrustedPeerCredential,
};
use crate::identity::cert_enrol::DeviceIdentity;
use crate::wire::{
    kcp::XiaomiKcpSession,
    logical_channel::encode_protocol_miconnect_frame,
    netbus_frame::{
        auth_handshake_inner_frame, build_miconnect_logical_frame, decode_logi_conn_inner_frame, decode_sync_info_embedded_frame,
        encode_logi_conn_inner_frame, logi_conn_inner_frame, sync_info_inner_frame,
        AuthHandshakeFrame, LogiConnFrame, LogiConnInnerType, LogiConnSyncInfoFrame, UidFeatureInfo,
        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
    },
    trans_packet::encode_trans_packet,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeFailureKind {
    FrameShape,
    ConfirmationAuthentication,
    ConfirmationMismatch,
    PrivateDataAuthentication,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuthError {
    EncodeBootstrap,
    LogicalRouteMismatch,
    DecodeLogical,
    UnexpectedLogicalFrame(i32),
    PeerSyncAccountMismatch,
    PeerKeyIndexChanged,
    HandshakeAlert(Option<u64>),
    HandshakeValidationFailed(SameAccountClientPhase, HandshakeFailureKind),
    SendAuthPayload,
}

impl std::fmt::Display for ClientAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "逻辑认证失败：{self:?}")
    }
}

impl std::error::Error for ClientAuthError {}

pub struct ClientAuthSession {
    pub local_id: u8,
    pub peer_id: Option<u8>,
    pub logi_conn_id: u32,
    pub local_key_index: u32,
    pub peer_key_index: Option<u32>,
    pub handshake: SameAccountClientHandshake,
    pub keys: Option<DirectionalD2dKeys>,
    pub shared_session_key: Option<[u8; 32]>,
    pub auth_frames: u32,
    pub client_auth_payloads: u32,
}

impl ClientAuthSession {
    pub fn new(
        identity: &DeviceIdentity,
        trusted_peer: Option<TrustedPeerCredential>,
    ) -> Result<Self, ClientAuthError> {
        let handshake = SameAccountClientHandshake::new(identity.clone(), Vec::new(), trusted_peer)
            .map_err(|_| ClientAuthError::EncodeBootstrap)?;
        // 路由 ID 分配完成后才由 initial_private_data 启动认证。
        if handshake.phase() != SameAccountClientPhase::NotStarted {
            return Err(ClientAuthError::EncodeBootstrap);
        }
        Ok(Self {
            local_id: random_nonzero_u8(),
            peer_id: None,
            logi_conn_id: random_nonzero_u32(),
            local_key_index: random_nonzero_u32(),
            peer_key_index: None,
            handshake,
            keys: None,
            shared_session_key: None,
            auth_frames: 0,
            client_auth_payloads: 0,
        })
    }

    pub fn initial_private_data(&mut self, account_uid: &str) -> Result<Vec<u8>, ClientAuthError> {
        let client_notify = self
            .handshake
            .start()
            .map_err(|_| ClientAuthError::EncodeBootstrap)?;
        self.client_auth_payloads = self.client_auth_payloads.saturating_add(1);
        let embedded_auth =
            encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: self.local_key_index,
                data: client_notify,
            }))
            .map_err(|_| ClientAuthError::EncodeBootstrap)?;
        let uid_feature = UidFeatureInfo::for_account_uid(account_uid)
            .map_err(|_| ClientAuthError::EncodeBootstrap)?;
        let sync_info =
            encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: LOGICAL_SYNC_TIMEOUT_MS,
                trust_level: SAME_ACCOUNT_TRUST_LEVEL,
                device_key: 0,
                service_name: MESSAGE_CENTER_SYNC_SERVICE.to_owned(),
                uid_feature: Some(uid_feature),
                encrypted_cred: Vec::new(),
                field7_unknown: 0,
                field8_unknown: embedded_auth,
            }))
            .map_err(|_| ClientAuthError::EncodeBootstrap)?;
        build_miconnect_logical_frame(self.local_id, 0, self.logi_conn_id, false, &sync_info)
            .map_err(|_| ClientAuthError::EncodeBootstrap)
    }

    pub fn handle_logical(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        account_uid: &str,
    ) -> Result<(), ClientAuthError> {
        self.handle_logical_with_sender(logical, account_uid, |packet| {
            session.send_message(packet).map_err(|_| ClientAuthError::SendAuthPayload)
        })
    }

    /// WLAN 和 BLE 使用同一证书握手状态机。异步链路可先收集有序报文，再在本轮完成实际发送。
    pub(crate) fn handle_logical_with_sender(
        &mut self,
        logical: LogiConnFrame,
        account_uid: &str,
        mut send: impl FnMut(&[u8]) -> Result<(), ClientAuthError>,
    ) -> Result<(), ClientAuthError> {
        let incoming_peer_id =
            u8::try_from(logical.local_id).map_err(|_| ClientAuthError::LogicalRouteMismatch)?;
        if incoming_peer_id == 0
            || logical.logi_conn_id != self.logi_conn_id
            || (logical.remote_id != 0 && logical.remote_id != u32::from(self.local_id))
            || logical.encrypt
        {
            return Err(ClientAuthError::LogicalRouteMismatch);
        }
        match self.peer_id {
            Some(peer_id) if peer_id != incoming_peer_id => {
                return Err(ClientAuthError::LogicalRouteMismatch)
            }
            None => self.peer_id = Some(incoming_peer_id),
            Some(_) => {}
        }

        let inner = decode_logi_conn_inner_frame(&logical.data)
            .map_err(|_| ClientAuthError::DecodeLogical)?;
        let raw_inner_type = inner.frame_type;
        let inner_type = LogiConnInnerType::try_from(raw_inner_type)
            .map_err(|_| ClientAuthError::UnexpectedLogicalFrame(raw_inner_type))?;
        match (inner_type, inner.frame) {
            (
                LogiConnInnerType::AuthHandshake,
                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)),
            ) => self.handle_auth_with_sender(auth, &mut send),
            (
                LogiConnInnerType::SyncInfo,
                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)),
            ) => {
                if !sync_info
                    .uid_feature
                    .as_ref()
                    .is_some_and(|feature| feature.matches_account_uid(account_uid))
                {
                    return Err(ClientAuthError::PeerSyncAccountMismatch);
                }
                if let Some(embedded) = decode_sync_info_embedded_frame(&sync_info)
                    .map_err(|_| ClientAuthError::DecodeLogical)?
                {
                    let auth = match embedded.frame {
                        Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => auth,
                        _ => {
                            return Err(ClientAuthError::UnexpectedLogicalFrame(embedded.frame_type))
                        }
                    };
                    self.handle_auth_with_sender(auth, &mut send)?;
                }
                // 兼容只含账号特征的应答 SyncInfo 和随后独立的 ServerNotify。
                Ok(())
            }
            (LogiConnInnerType::Disconnect, _) if self.is_complete() => Ok(()),
            (LogiConnInnerType::Disconnect, _) => {
                Err(ClientAuthError::UnexpectedLogicalFrame(raw_inner_type))
            }
            _ => Err(ClientAuthError::UnexpectedLogicalFrame(raw_inner_type)),
        }
    }

    pub fn handle_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
        auth: AuthHandshakeFrame,
    ) -> Result<(), ClientAuthError> {
        self.handle_auth_with_sender(auth, &mut |packet| {
            session.send_message(packet).map_err(|_| ClientAuthError::SendAuthPayload)
        })
    }

    fn handle_auth_with_sender(
        &mut self,
        auth: AuthHandshakeFrame,
        send: &mut impl FnMut(&[u8]) -> Result<(), ClientAuthError>,
    ) -> Result<(), ClientAuthError> {
        self.auth_frames = self.auth_frames.saturating_add(1);
        let post_auth = matches!(
            self.handshake.phase(),
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        );
        if auth.key_index != 0 {
            match self.peer_key_index {
                Some(key_index) if key_index != auth.key_index && !post_auth => {
                    return Err(ClientAuthError::PeerKeyIndexChanged)
                }
                _ => self.peer_key_index = Some(auth.key_index),
            }
        }

        if let Some(code) = handshake_alert(&auth.data) {
            return Err(ClientAuthError::HandshakeAlert(code));
        }
        let phase = self.handshake.phase();
        let next = self
            .handshake
            .handle_server_payload(&auth.data)
            .map_err(|error| {
                ClientAuthError::HandshakeValidationFailed(phase, classify_handshake_error(&error))
            })?;
        if let Some(payload) = next {
            send(&self.encode_auth_payload(&payload)?)?;
            self.client_auth_payloads = self.client_auth_payloads.saturating_add(1);
        }
        if self.handshake.phase() == SameAccountClientPhase::Complete && self.keys.is_none() {
            let session_key =
                *self
                    .handshake
                    .session_key()
                    .ok_or(ClientAuthError::HandshakeValidationFailed(
                        SameAccountClientPhase::Complete,
                        HandshakeFailureKind::Other,
                    ))?;
            self.keys = Some(DirectionalD2dKeys::from_shared_session_key(session_key));
            self.shared_session_key = Some(session_key);
        }
        Ok(())
    }

    pub fn send_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        handshake_payload: &[u8],
    ) -> Result<(), ClientAuthError> {
        session.send_message(&self.encode_auth_payload(handshake_payload)?)
            .map_err(|_| ClientAuthError::SendAuthPayload)
    }

    /// 将新一轮认证消息绑定到已经协商的逻辑 ID，不要求特定物理传输对象。
    pub(crate) fn encode_auth_payload(&self, handshake_payload: &[u8]) -> Result<Vec<u8>, ClientAuthError> {
        let peer_id = self.peer_id.ok_or(ClientAuthError::LogicalRouteMismatch)?;
        let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.local_key_index,
            data: handshake_payload.to_vec(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &inner,
            None,
        )
        .map_err(|_| ClientAuthError::SendAuthPayload)?;
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
            .map_err(|_| ClientAuthError::SendAuthPayload)
    }

    pub fn is_complete(&self) -> bool {
        self.handshake.phase() == SameAccountClientPhase::Complete && self.keys.is_some()
    }
}

/// Alert 帧返回错误码；未知载荷编码返回 Some(None)，普通帧返回 None。
pub fn classify_handshake_error(error: &anyhow::Error) -> HandshakeFailureKind {
    let message = format!("{error:#}");
    if message.contains("authenticate Xiaomi AccountPair server confirmation") {
        HandshakeFailureKind::ConfirmationAuthentication
    } else if message.contains("server confirmation does not match transcript") {
        HandshakeFailureKind::ConfirmationMismatch
    } else if message.contains("authenticate Xiaomi AccountPair private data") {
        HandshakeFailureKind::PrivateDataAuthentication
    } else if message.contains("AccountServerFinishedFrame")
        || message.contains("AccountPairFrame")
        || message.contains("server-finished")
    {
        HandshakeFailureKind::FrameShape
    } else {
        HandshakeFailureKind::Other
    }
}

pub fn handshake_alert(data: &[u8]) -> Option<Option<u64>> {
    let outer = HandshakeFrame::parse(data).ok()?;
    (outer.msg_type == HandshakeMessageType::Alert)
        .then(|| decode_first_field_varint(&outer.payload))
}

pub fn decode_first_field_varint(bytes: &[u8]) -> Option<u64> {
    if bytes.first().copied()? != 0x08 {
        return None;
    }
    let mut value = 0u64;
    let mut shift = 0u32;
    for byte in bytes.iter().copied().skip(1).take(10) {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
    None
}
