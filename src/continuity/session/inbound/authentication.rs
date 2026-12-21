//! 应用仅把 SDK 认证完成的上下文装配到业务路由。

use super::{connected::ConnectedLogicalSession, identity::IdentityStores, protocol::SupportedLogicalService};
use crate::continuity::{
    identity::cert_enrol::DeviceIdentity,
    wire::{kcp::XiaomiKcpSession, netbus_frame::{AuthHandshakeFrame, LogiConnFrame}, sync_frame::TrustedDeviceInfoFrame},
};
use interconnect_core::sdk::protocol::session::server_auth::{LogicalAuthSession as CoreAuthSession, QuickFallbackContext};
use std::collections::HashSet;

pub(super) struct LogicalAuthSession(CoreAuthSession);

impl LogicalAuthSession {
    pub(super) fn from_core(authentication: CoreAuthSession) -> Self { Self(authentication) }

    pub(super) fn from_quick_fallback(route: &mut ConnectedLogicalSession, auth: AuthHandshakeFrame, identity: DeviceIdentity) -> anyhow::Result<Self> {
        let fallback = QuickFallbackContext {
            local_id: route.local_id,
            peer_id: route.peer_id,
            logi_conn_id: route.logi_conn_id,
            allow_auth_fallback: route.allow_auth_fallback,
            pending_request: &mut route.pending_request,
            peer: &route.peer,
            keys: &route.keys,
            peer_service: &route.peer_service,
            peer_display: &route.peer_display,
        };
        Ok(Self(CoreAuthSession::from_quick_fallback(fallback, auth, identity)?))
    }

    pub(super) fn send_initial_flights(&mut self, session: &mut XiaomiKcpSession, account_uid: &str) -> anyhow::Result<()> {
        self.0.send_initial_flights(session, account_uid)
    }

    pub(super) fn send_initial_auth_response(&mut self, session: &mut XiaomiKcpSession) -> anyhow::Result<()> {
        self.0.send_initial_auth_response(session)
    }

    pub(super) fn handle_frame(&mut self, session: &mut XiaomiKcpSession, logical: LogiConnFrame, identity: &DeviceIdentity, stores: &mut IdentityStores, local_device_info: &TrustedDeviceInfoFrame) -> anyhow::Result<Option<ConnectedLogicalSession>> {
        let Some(authenticated) = self.0.handle_frame(session, logical, identity, stores, |name| {
            crate::continuity::netbus::service::supported_logical_service(name).is_some()
        })? else { return Ok(None); };
        let mut connected = ConnectedLogicalSession {
            local_id: authenticated.local_id,
            peer_id: authenticated.peer_id,
            logi_conn_id: authenticated.logi_conn_id,
            local_key_index: authenticated.local_key_index,
            peer_key_index: authenticated.peer_key_index,
            peer: authenticated.peer,
            keys: authenticated.keys,
            fallback_keys: authenticated.fallback_keys,
            service: SupportedLogicalService::MessageCenter,
            connected: false,
            awaiting_response_ack: false,
            allow_auth_fallback: false,
            initial_networking_sent: false,
            pending_request: authenticated.pending_request,
            quick_local_key_index: None,
            peer_service: authenticated.peer_service,
            peer_display: authenticated.peer_display,
            peer_clipboard_routes: Vec::new(),
            client_clipboard_routes: Vec::new(),
            route_orchestrator: Box::new(()),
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
}
