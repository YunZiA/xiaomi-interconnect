//! authentication responsibilities of the Xiaomi inbound service.
use super::connected::ConnectedLogicalSession;
use super::identity::IdentityStores;
use super::identity::PeerDisplayInfo;
use super::protocol::decode_authenticated_request;
use super::protocol::random_nonzero_u32;
use super::protocol::random_nonzero_u8;
use super::protocol::InitialLogicalSync;
use super::protocol::SupportedLogicalService;
use super::routes::encode_auth_reciprocal_sync_info;
use crate::continuity::auth::chain::SameAccountServerHandshake;
use crate::continuity::auth::chain::SameAccountServerPhase;
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::auth::trusted_auth::TrustedPeerCredential;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::identity::x509::VerifiedXiaomiPeer;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::logical_channel::decode_protocol_logical_frame;
use crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::continuity::wire::netbus_frame::auth_handshake_inner_frame;
use crate::continuity::wire::netbus_frame::decode_sync_info_embedded_frame;
use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::AuthHandshakeFrame;
use crate::continuity::wire::netbus_frame::LogiConnFrame;
use crate::continuity::wire::netbus_frame::LogiConnRequestFrame;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use anyhow::bail;
use anyhow::Context;
use std::collections::HashSet;

/// Per-connection DeviceAuth state. It deliberately has no `Debug`
/// implementation because the handshake owns ephemeral and derived keys.
pub(super) struct LogicalAuthSession {
    pub(super) local_id: u8,
    pub(super) peer_id: u8,
    pub(super) logi_conn_id: u32,
    pub(super) local_key_index: u32,
    pub(super) peer_key_index: u32,
    pub(super) initial_auth_response: Option<Vec<u8>>,
    pub(super) pending_request: Option<LogiConnRequestFrame>,
    /// Quick-connect fallback DeviceAuth remains inside the already encrypted
    /// logical route until the replacement handshake derives a fresh session
    /// key. First-contact DeviceAuth has no outer D2D protection.
    pub(super) transport_keys: Option<DirectionalD2dKeys>,
    pub(super) handshake: SameAccountServerHandshake,
    pub(super) auth_key_recorded: bool,
    pub(super) auth_peer_key_index: Option<u32>,
    /// The phone's quick-connect fallback runs only the Auth stage and then
    /// sends its channel Request directly; first-contact DeviceAuth also runs
    /// the AccountPair stage.
    pub(super) auth_only: bool,
    /// Service name from the phone's initial SyncInfo, echoed in our
    /// reciprocal so the phone's quick-connect service check passes.
    pub(super) peer_service: String,
    pub(super) peer_display: PeerDisplayInfo,
}

impl LogicalAuthSession {
    pub(super) fn from_initial(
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
        })
    }

    pub(super) fn from_quick_rejected(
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
        })
    }

    pub(super) fn from_quick_fallback(
        route: &mut ConnectedLogicalSession,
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
            peer_service: route.peer_service.clone(),
            peer_display: route.peer_display.clone(),
        })
    }

    pub(super) fn send_initial_flights(
        &mut self,
        session: &mut XiaomiKcpSession,
        account_uid: &str,
    ) -> anyhow::Result<()> {
        let reciprocal = encode_auth_reciprocal_sync_info(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            account_uid,
            &self.peer_service,
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
        session
            .send_message(&packet)
            .context("send Xiaomi reciprocal logical sync-info")?;
        if self.initial_auth_response.is_some() {
            self.send_initial_auth_response(session)?;
        } else {
            println!("快速密钥不可用，已发送认证式应答，等待手机回退到设备认证。");
        }
        Ok(())
    }

    pub(super) fn send_initial_auth_response(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> anyhow::Result<()> {
        let response = self
            .initial_auth_response
            .take()
            .context("Xiaomi initial DeviceAuth response was already sent")?;
        self.send_auth_payload(session, &response)
    }

    pub(super) fn record_auth_stage_key(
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

    pub(super) fn encode_auth_payload(&self, handshake_payload: &[u8]) -> anyhow::Result<Vec<u8>> {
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

    pub(super) fn send_auth_payload(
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

    pub(super) fn handle_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<Option<ConnectedLogicalSession>> {
        // Auth-stage keys are recorded once Auth ClientFinished succeeds or when
        // the AccountPair continuation supplies a non-zero peer key index.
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
        self.send_auth_payload(session, &response)?;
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
            Some(decode_authenticated_request(&peer_private_data)?)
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
        let mut connected = ConnectedLogicalSession {
            local_id: self.local_id,
            peer_id: self.peer_id,
            logi_conn_id: self.logi_conn_id,
            local_key_index: self.local_key_index,
            peer_key_index: self.peer_key_index,
            peer,
            keys: DirectionalD2dKeys::from_shared_session_key(session_key),
            fallback_keys,
            service: SupportedLogicalService::MessageCenter,
            connected: false,
            awaiting_response_ack: false,
            allow_auth_fallback: false,
            initial_networking_sent: false,
            pending_request,
            quick_local_key_index: None,
            peer_service: self.peer_service.clone(),
            peer_display: self.peer_display.clone(),
            peer_clipboard_routes: Vec::new(),
            client_clipboard_routes: Vec::new(),
            ignored_peer_routes: HashSet::new(),
            channel_server: None,
            channel_server_opened: false,
            sync_timeout: 0,
            sync_trust_level: 0,
        };
        if connected.pending_request.is_some() {
            connected.accept_pending_request(session, local_device_info)?;
        }
        println!("小米同账号证书握手已完成，逻辑通道加密密钥已安装。");
        Ok(Some(connected))
    }

    pub(super) fn validate_route(&self, logical: &LogiConnFrame) -> anyhow::Result<()> {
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
