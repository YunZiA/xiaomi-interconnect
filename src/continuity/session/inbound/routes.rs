//! routes responsibilities of the Xiaomi inbound service.
use super::constants::LOGICAL_SYNC_TIMEOUT_MS;
use crate::continuity::session::lan_preference::try_request_mishare_lan_fallback;
use super::constants::MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE;
use super::constants::SAME_ACCOUNT_TRUST_LEVEL;
use super::constants::WIFI_LAN_MEDIUM_GROUP;
use super::diagnostics::capture_message;
use super::identity::IdentityStores;
use super::protocol::decode_authenticated_request_with_upgrade;
use super::protocol::peer_initial_sync_info;
use super::protocol::random_nonzero_u32;
use super::protocol::supported_logical_service;
use super::protocol::validate_message_center_request;
use super::protocol::validate_quick_device_credential;
use super::protocol::SupportedLogicalService;
use crate::continuity::auth::chain::SameAccountClientHandshake;
use crate::continuity::auth::chain::SameAccountClientPhase;
use crate::continuity::auth::chain::SameAccountServerHandshake;
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::auth::trusted_auth::TrustedPeerCredential;
use crate::continuity::channel_rpc::OutboundClipboardHistory;
use crate::continuity::channel_rpc::UniversalClipboardChannelClient;
use crate::continuity::channel_rpc::UniversalClipboardChannelServer;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::logical_channel::decode_connected_payload;
use crate::continuity::wire::logical_channel::decode_connected_raw_payload_v2;
use crate::continuity::wire::logical_channel::decode_protocol_logical_frame;
use crate::continuity::wire::logical_channel::encode_connected_payload;
use crate::continuity::wire::logical_channel::encode_connected_payload_v2;
use crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::continuity::wire::netbus_frame::auth_handshake_inner_frame;
use crate::continuity::wire::netbus_frame::decode_logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::decode_sync_info_embedded_frame;
use crate::continuity::wire::netbus_frame::encode_logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::request_inner_frame;
use crate::continuity::wire::netbus_frame::response_ack_inner_frame;
use crate::continuity::wire::netbus_frame::sync_info_inner_frame;
use crate::continuity::wire::netbus_frame::AuthHandshakeFrame;
use crate::continuity::wire::netbus_frame::LogiConnFrame;
use crate::continuity::wire::netbus_frame::LogiConnRequestFrame;
use crate::continuity::wire::netbus_frame::LogiConnResponseAckFrame;
use crate::continuity::wire::netbus_frame::LogiConnSyncInfoFrame;
use crate::continuity::wire::netbus_frame::UidFeatureInfo;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use anyhow::bail;
use anyhow::Context;
use prost::Message;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Inbound peer route handshake state; connected routes may process application payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerClipboardRoutePhase {
    /// A response requiring confirmation was sent; wait for the peer's `ResponseAck`.
    AwaitingResponseAck,
    /// The peer acknowledged the route; application payloads may be handled.
    Connected,
}

/// Outbound client subroute handshake and channel-open lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientClipboardRoutePhase {
    /// Initial `SyncInfo` was sent; waiting for the peer's response.
    SyncSent,
    /// Waiting for the logical connection response.
    AwaitingResponse,
    /// Response acknowledgement was sent; waiting for the channel-open payload.
    AwaitingChannelOpen,
    /// The channel-open payload was consumed; do not process it again.
    ChannelOpenConsumed,
}

pub(super) use crate::continuity::session::shared_routes::{
    encode_auth_reciprocal_sync_info, encode_quick_reciprocal_sync_info,
    send_subroute_accept_response_with_upgrade,
    send_subroute_disconnect, spawn_reverse_clipboard_receiver, ClipboardFetchTarget,
};

/// Reverse universalClipboard route opened after a phone publishes image/file
/// or advanced-channel text metadata on MessageCenter.
pub(super) struct ClientClipboardRoute {
    pub(super) local_id: u8,
    pub(super) peer_id: Option<u8>,
    pub(super) logi_conn_id: u32,
    pub(super) phase: ClientClipboardRoutePhase,
    pub(super) channel: UniversalClipboardChannelClient,
    pub(super) fallback_handshake: SameAccountClientHandshake,
    pub(super) fallback_local_key_index: u32,
    pub(super) fallback_peer_key_index: Option<u32>,
    pub(super) route_keys: Option<DirectionalD2dKeys>,
    pub(super) target: ClipboardFetchTarget,
    pub(super) peer_ip: IpAddr,
    pub(super) data_dir: PathBuf,
    pub(super) source_device_id: String,
    pub(super) source_device_name: String,
    pub(super) source_device_type: String,
    pub(super) transfer_done: Arc<AtomicBool>,
    pub(super) disconnect_sent: bool,
    pub(super) service_name: String,
    pub(super) trust_level: u32,
    pub(super) shared_channel_payload: Option<Vec<u8>>,
}

pub(super) struct PeerClipboardRoute {
    pub(super) local_id: u8,
    pub(super) peer_id: u8,
    pub(super) logi_conn_id: u32,
    pub(super) phase: PeerClipboardRoutePhase,
    pub(super) service: SupportedLogicalService,
    pub(super) service_name: String,
    pub(super) channel_server: Option<UniversalClipboardChannelServer>,
    pub(super) channel_server_opened: bool,
    pub(super) identity: DeviceIdentity,
    pub(super) peer_candidates: Vec<TrustedPeerCredential>,
    pub(super) auth_local_key_index: u32,
    pub(super) server_handshake: Option<SameAccountServerHandshake>,
    pub(super) derived_keys: Option<DirectionalD2dKeys>,
}

impl PeerClipboardRoute {
    pub(super) fn matches_route(&self, logical: &LogiConnFrame) -> bool {
        logical.logi_conn_id == self.logi_conn_id
            && (logical.remote_id == u32::from(self.local_id)
                || logical.local_id == u32::from(self.peer_id))
    }

    pub(super) fn is_connected(&self) -> bool {
        self.phase == PeerClipboardRoutePhase::Connected
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn accept_initial_sync(
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        account_uid: &str,
        local_key_index: u32,
        peer_key_index: u32,
        local_id: u8,
        local_device_info: &TrustedDeviceInfoFrame,
        outbound_clipboards: &OutboundClipboardHistory,
        keys: &DirectionalD2dKeys,
        identity: &DeviceIdentity,
        peer_candidates: &[TrustedPeerCredential],
    ) -> anyhow::Result<Option<Self>> {
        let Some(sync_info) = peer_initial_sync_info(logical, Some(keys)) else {
            return Ok(None);
        };
        if supported_logical_service(&sync_info.service_name).is_none()
            || !sync_info
                .uid_feature
                .as_ref()
                .is_some_and(|feature| feature.matches_account_uid(account_uid))
        {
            return Ok(None);
        }

        let _ = peer_key_index;
        let mut channel_server = None;
        let mut has_embedded_request = false;
        let mut embedded_upgrade = None;
        let mut embedded_conn_type = 0_u32;
        let (further_confirm, service_name) = match keys.open_inbound(&sync_info.field8_unknown) {
            Ok(plaintext) => {
                if let Ok((request, req_upgrade)) = decode_authenticated_request_with_upgrade(&plaintext) {
                    has_embedded_request = true;
                    embedded_upgrade = req_upgrade;
                    embedded_conn_type = request.request_conn_type;
                    let req_svc = supported_logical_service(&request.service_name);
                    if !request.private_data.is_empty()
                        && req_svc != Some(SupportedLogicalService::MessageCenter)
                    {
                        channel_server =
                            UniversalClipboardChannelServer::from_connection_private_data_for_service(
                                &request.private_data,
                                matches!(
                                    req_svc,
                                    Some(
                                        SupportedLogicalService::MiShare
                                            | SupportedLogicalService::CrossFileShare
                                    )
                                ),
                            )
                            .ok();
                    }
                    (request.further_confirm, request.service_name)
                } else {
                    (false, sync_info.service_name.clone())
                }
            }
            Err(_) => (false, sync_info.service_name.clone()),
        };
        let needs_p2p_upgrade = embedded_conn_type == 32
            || embedded_upgrade
                .as_ref()
                .is_some_and(|u| u.server_query.is_some());

        let peer_id = u8::try_from(logical.local_id)
            .context("Xiaomi peer clipboard-route id does not fit one byte")?;
        let initial_service = supported_logical_service(&service_name)
            .or_else(|| supported_logical_service(&sync_info.service_name))
            .unwrap_or(SupportedLogicalService::UniversalClipboard);
        let is_mishare = matches!(
            initial_service,
            SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
        );
        // 只有真的会回 upgrade 帧时才等 ResponseAck：不回帧时手机不会发 ack。
        let upgrading = needs_p2p_upgrade
            && crate::platform::wifi_p2p::p2p_upgrade_allowed_for_service(
                is_mishare,
                crate::platform::wifi_p2p::session_peer_on_lan(session),
            );
        let mut route = Self {
            local_id,
            peer_id,
            logi_conn_id: logical.logi_conn_id,
            phase: if further_confirm || upgrading {
                PeerClipboardRoutePhase::AwaitingResponseAck
            } else {
                PeerClipboardRoutePhase::Connected
            },
            service: initial_service,
            service_name: service_name.clone(),
            channel_server,
            channel_server_opened: false,
            identity: identity.clone(),
            peer_candidates: peer_candidates.to_vec(),
            auth_local_key_index: random_nonzero_u32(),
            server_handshake: None,
            derived_keys: None,
        };

        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .context("Linux Xiaomi device info omitted its trusted-group credential")?
            .encode_to_vec();
        let reciprocal = encode_quick_reciprocal_sync_info(
            route.local_id,
            route.peer_id,
            route.logi_conn_id,
            account_uid,
            &service_name,
            local_key_index,
            &local_credential,
            keys,
            sync_info.timeout,
            sync_info.trust_level,
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
        session
            .send_message(&packet)
            .context("send Xiaomi clipboard-route reciprocal sync-info")?;
        if has_embedded_request {
            if try_request_mishare_lan_fallback(
                session, &route.service_name, embedded_conn_type, local_device_info,
                (route.local_id, route.peer_id, route.logi_conn_id), keys,
            )? {
                return Ok(None);
            }
            let upgrade_reply = crate::platform::wifi_p2p::p2p_query_response_for_service(
                is_mishare,
                needs_p2p_upgrade,
                embedded_upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                &local_device_info.ip,
                crate::platform::wifi_p2p::session_peer_on_lan(session),
            );
            route.send_accept_response_with_upgrade(session, keys, upgrade_reply)?;
            if route.is_connected() && route.channel_server.is_some() {
                route.send_clipboard_channel_open(session, keys, outbound_clipboards)?;
            }
        }
        Ok(Some(route))
    }

    pub(super) fn send_accept_response_with_upgrade(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
        upgrade: Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
    ) -> anyhow::Result<()> {
        let effective_keys = self.derived_keys.as_ref().unwrap_or(keys);
        send_subroute_accept_response_with_upgrade(
            session,
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            effective_keys,
            upgrade,
        )
    }

    pub(super) fn send_clipboard_channel_open(
        &mut self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        if self.channel_server_opened {
            return Ok(());
        }
        let Some(server) = self.channel_server.as_ref() else {
            return Ok(());
        };
        let response = server.open_response()?;
        self.send_connected_bytes(
            session,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            &response,
            keys,
        )?;
        self.channel_server
            .as_mut()
            .expect("channel_server checked above")
            .start_socket_worker(outbound_clipboards.clone())?;
        self.channel_server_opened = true;
        Ok(())
    }

    /// P2P 建链失败后，复用原路由把剪贴板通道重新开放在 WLAN 上。
    pub(super) fn poll_failed_p2p_upgrade(
        &mut self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        let Some(server) =
            crate::platform::wifi_p2p::take_failed_p2p_channel_server(self.logi_conn_id)
        else {
            return Ok(());
        };
        self.channel_server = Some(server);
        self.channel_server_opened = false;
        tracing::warn!(
            logi_conn_id = self.logi_conn_id,
            "P2P upgrade failed before channel open; reopening MiShare over WLAN"
        );
        self.send_clipboard_channel_open(session, keys, outbound_clipboards)
    }

    pub(super) fn handle_protocol_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        local_device_info: &TrustedDeviceInfoFrame,
        outbound_clipboards: &OutboundClipboardHistory,
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<bool> {
        if !self.matches_route(logical) {
            bail!("Xiaomi clipboard logical frame used an unexpected route");
        }
        if logical.local_id != 0 && self.peer_id != logical.local_id as u8 {
            self.peer_id = logical.local_id as u8;
        }
        let effective_keys = self.derived_keys.clone().unwrap_or_else(|| keys.clone());
        let inner = decode_protocol_logical_frame(logical, Some(&effective_keys))?;
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(request)) => {
                if let Some(hs) = self.server_handshake.as_mut() {
                    let _ = hs.complete_after_auth();
                }
                validate_message_center_request(&request)?;
                if try_request_mishare_lan_fallback(
                    session, &request.service_name, request.request_conn_type, local_device_info,
                    (self.local_id, self.peer_id, self.logi_conn_id), &effective_keys,
                )? {
                    return Ok(false);
                }
                let req_svc = supported_logical_service(&request.service_name);
                if let Some(svc) = req_svc {
                    self.service = svc;
                }
                if !request.service_name.is_empty() {
                    self.service_name = request.service_name.clone();
                }
                if !request.private_data.is_empty()
                    && req_svc != Some(SupportedLogicalService::MessageCenter)
                {
                    self.channel_server =
                        UniversalClipboardChannelServer::from_connection_private_data_for_service(
                            &request.private_data,
                            matches!(
                                req_svc,
                                Some(
                                    SupportedLogicalService::MiShare
                                        | SupportedLogicalService::CrossFileShare
                                )
                            ),
                        )
                        .ok();
                    self.channel_server_opened = false;
                }
                let needs_p2p_upgrade = request.request_conn_type == 32
                    || inner
                        .upgrade
                        .as_ref()
                        .is_some_and(|u| u.server_query.is_some());
                let is_mishare = matches!(
                    self.service,
                    SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
                );
                let upgrade_reply = crate::platform::wifi_p2p::p2p_query_response_for_service(
                    is_mishare,
                    needs_p2p_upgrade,
                    inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                    &local_device_info.ip,
                    crate::platform::wifi_p2p::session_peer_on_lan(session),
                );
                let upgrading = upgrade_reply.is_some();
                self.send_accept_response_with_upgrade(session, &effective_keys, upgrade_reply)?;
                self.phase = if request.further_confirm || upgrading {
                    PeerClipboardRoutePhase::AwaitingResponseAck
                } else {
                    PeerClipboardRoutePhase::Connected
                };
                if self.is_connected() && self.channel_server.is_some() {
                    self.send_clipboard_channel_open(session, &effective_keys, outbound_clipboards)?;
                }
                return Ok(true);
            }
            Some(logi_conn_inner_frame::Frame::ResponseAck(ack)) => {
                if ack.status != 0 {
                    bail!(
                        "phone rejected the Xiaomi clipboard logical connection (status={})",
                        ack.status
                    );
                }
                if let Some(ref upgrade) = inner.upgrade {
                    if let Some(ref avail) = upgrade.server_available {
                        tracing::info!(
                            logi_conn_id = self.logi_conn_id,
                            "Received P2P ServerAvailable in ResponseAck on inbound route; connecting to phone P2P GO"
                        );
                        crate::platform::wifi_p2p::spawn_p2p_client_upgrade_worker(
                            avail.clone(),
                            self.local_id,
                            self.peer_id,
                            self.logi_conn_id,
                            crate::platform::wifi_p2p::p2p_upgrade_allowed_for_service(
                                matches!(
                                    self.service,
                                    SupportedLogicalService::MiShare
                                        | SupportedLogicalService::CrossFileShare
                                ),
                                crate::platform::wifi_p2p::session_peer_on_lan(session),
                            ),
                            local_device_info.device_id_short.clone(),
                            self.identity.did.clone(),
                            local_device_info.device_name.clone(),
                            self.identity.uid.clone(),
                            effective_keys.clone(),
                            self.channel_server.take(),
                            outbound_clipboards.clone(),
                        );
                        self.channel_server_opened = true;
                        self.phase = PeerClipboardRoutePhase::Connected;
                        return Ok(true);
                    }
                }
                self.phase = PeerClipboardRoutePhase::Connected;
                if self.channel_server.is_some() {
                    self.send_clipboard_channel_open(session, &effective_keys, outbound_clipboards)?;
                }
                return Ok(true);
            }
            _ => {}
        }
        if let Some(ref upgrade) = inner.upgrade {
            tracing::info!(
                logi_conn_id = self.logi_conn_id,
                frame_type = upgrade.frame_type,
                has_available = upgrade.server_available.is_some(),
                has_query = upgrade.server_query.is_some(),
                has_intro = upgrade.client_introduction.is_some(),
                "Received inbound LOGICAL_CONN_UPGRADE frame"
            );
            if let Some(ref avail) = upgrade.server_available {
                crate::platform::wifi_p2p::spawn_p2p_client_upgrade_worker(
                    avail.clone(),
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    crate::platform::wifi_p2p::p2p_upgrade_allowed_for_service(
                        matches!(
                            self.service,
                            SupportedLogicalService::MiShare
                                | SupportedLogicalService::CrossFileShare
                        ),
                        crate::platform::wifi_p2p::session_peer_on_lan(session),
                    ),
                    local_device_info.device_id_short.clone(),
                    self.identity.did.clone(),
                    local_device_info.device_name.clone(),
                    self.identity.uid.clone(),
                    effective_keys.clone(),
                    self.channel_server.take(),
                    outbound_clipboards.clone(),
                );
                self.channel_server_opened = true;
                self.phase = PeerClipboardRoutePhase::Connected;
                return Ok(true);
            }
            if upgrade.server_query.is_some() {
                let is_mishare = matches!(
                    self.service,
                    SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
                );
                let reply = crate::platform::wifi_p2p::p2p_query_response_for_service(
                    is_mishare,
                    true,
                    upgrade.server_query.as_ref(),
                    &local_device_info.ip,
                    crate::platform::wifi_p2p::session_peer_on_lan(session),
                );
                let Some(reply) = reply else {
                    // 不升级时不回任何 upgrade 帧：手机把任何 upgrade 帧都当成“正在接入”。
                    // 若普通响应仍在等 ResponseAck，保留该状态，不能提前接收业务负载。
                    if self.phase != PeerClipboardRoutePhase::AwaitingResponseAck {
                        self.phase = PeerClipboardRoutePhase::Connected;
                    }
                    return Ok(true);
                };
                let reply_inner = crate::continuity::wire::netbus_frame::upgrade_inner_frame(reply);
                let outer = encode_protocol_miconnect_frame(
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    &reply_inner,
                    Some(&effective_keys),
                )?;
                let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                session.send_message(&packet)?;
                self.phase = PeerClipboardRoutePhase::AwaitingResponseAck;
                return Ok(true);
            }
            let _ = self.send_upgrade_client_introduction_ack(session, &effective_keys);
            self.phase = PeerClipboardRoutePhase::Connected;
            if self.channel_server.is_some() {
                self.send_clipboard_channel_open(session, &effective_keys, outbound_clipboards)?;
            }
            return Ok(true);
        }
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(_))
            | Some(logi_conn_inner_frame::Frame::ResponseAck(_)) => Ok(true),
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                let handshake = match self.server_handshake.as_mut() {
                    Some(existing) => existing,
                    None => {
                        let created = SameAccountServerHandshake::with_peer_candidates(
                            self.identity.clone(),
                            Vec::new(),
                            None,
                            self.peer_candidates.clone(),
                        )?;
                        self.server_handshake.insert(created)
                    }
                };
                let response = handshake.handle_client_payload(&auth.data)?;
                let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                    key_index: self.auth_local_key_index,
                    data: response,
                });
                let outer = encode_protocol_miconnect_frame(
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    &inner,
                    Some(keys),
                )?;
                let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                session.send_message(&packet)?;
                if let Some(session_key) = handshake
                    .session_key()
                    .or_else(|| handshake.auth_session_key())
                    .or_else(|| handshake.d2d_key())
                {
                    self.derived_keys =
                        Some(DirectionalD2dKeys::from_shared_session_key(*session_key));
                }
                Ok(true)
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(_)) => Ok(false),
            Some(logi_conn_inner_frame::Frame::Response(_))
            | Some(logi_conn_inner_frame::Frame::SyncInfo(_))
            | Some(logi_conn_inner_frame::Frame::ClientIntroduction(_))
            | Some(logi_conn_inner_frame::Frame::ClientIntroductionAck(_))
            | None => Ok(true),
        }
    }

    pub(super) fn send_upgrade_client_introduction_ack(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<()> {
        let ack = crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
            frame_type: 4,
            server_available: None,
            server_query: None,
            client_introduction: None,
            client_introduction_ack: Some(
                crate::continuity::wire::netbus_frame::LogiConnClientIntroductionAckFrame {
                    device_id: self.identity.did.clone(),
                },
            ),
        };
        let inner = crate::continuity::wire::netbus_frame::upgrade_inner_frame(ack);
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            &inner,
            Some(keys),
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session.send_message(&packet)?;
        tracing::info!(
            logi_conn_id = self.logi_conn_id,
            device_id = %self.identity.did,
            "Sent inbound MiShare LOGI_CONN_UPGRADE CLIENT_INTRODUCTION_ACK to phone!"
        );
        Ok(())
    }

    pub(super) fn send_connected_bytes(
        &self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        bytes: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<()> {
        if !self.is_connected() {
            bail!("Xiaomi clipboard logical route is not connected");
        }
        let effective_keys = self.derived_keys.as_ref().unwrap_or(keys);
        let connected = match trans_data_type {
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                encode_connected_payload(self.peer_id, bytes, effective_keys)
            }
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                encode_connected_payload_v2(self.peer_id, bytes, effective_keys)
            }
            _ => bail!("unsupported Xiaomi connected payload transport type"),
        }?;
        let packet = encode_trans_packet(trans_data_type, &connected)?;
        session.send_message(&packet)?;
        Ok(())
    }
}

impl ClientClipboardRoute {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_id: u8,
        peer_key_index: u32,
        target: ClipboardFetchTarget,
        peer_ip: IpAddr,
        data_dir: PathBuf,
        source_device_id: String,
        source_device_name: String,
        source_device_type: String,
        identity: &DeviceIdentity,
        local_device_info: &TrustedDeviceInfoFrame,
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<Self> {
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .context("Linux Xiaomi device info omitted its trusted-group credential")?
            .encode_to_vec();
        validate_quick_device_credential(&local_credential)?;

        let channel = UniversalClipboardChannelClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)
                .context("prepare reverse clipboard DeviceAuth fallback")?;
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE.to_owned(),
            private_data: channel.connection_private_data(),
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        });
        let request = encode_logi_conn_inner_frame(&request)?;
        let logi_conn_id = random_nonzero_u32();
        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            device_key: peer_key_index,
            service_name: MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE.to_owned(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(account_uid)?),
            encrypted_cred: keys.seal_outbound(&local_credential)?,
            field7_unknown: 0,
            field8_unknown: keys.seal_outbound(&request)?,
        });
        let outer = encode_protocol_miconnect_frame(local_id, 0, logi_conn_id, &sync_info, None)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("open Xiaomi reverse clipboard logical route")?;

        Ok(Self {
            local_id,
            peer_id: None,
            logi_conn_id,
            phase: ClientClipboardRoutePhase::SyncSent,
            channel,
            fallback_handshake,
            fallback_local_key_index: random_nonzero_u32(),
            fallback_peer_key_index: None,
            route_keys: None,
            target,
            peer_ip,
            data_dir,
            source_device_id,
            source_device_name,
            source_device_type,
            transfer_done: Arc::new(AtomicBool::new(false)),
            disconnect_sent: false,
            service_name: MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE.to_owned(),
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            shared_channel_payload: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_shared_channel(
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_id: u8,
        peer_key_index: u32,
        peer_ip: IpAddr,
        data_dir: PathBuf,
        source_device_id: String,
        source_device_name: String,
        source_device_type: String,
        identity: &DeviceIdentity,
        local_device_info: &TrustedDeviceInfoFrame,
        keys: &DirectionalD2dKeys,
        payload: Vec<u8>,
        svc_override: &str,
        trust_override: u32,
    ) -> anyhow::Result<Self> {
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .context("Linux Xiaomi device info omitted its trusted-group credential")?
            .encode_to_vec();
        validate_quick_device_credential(&local_credential)?;

        let channel = UniversalClipboardChannelClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)
                .context("prepare reverse shared_channel DeviceAuth fallback")?;
        let svc = svc_override.to_string();
        let app_pkg = svc.split(':').next().unwrap_or("com.milink.service");
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: svc.clone(),
            private_data: channel.connection_private_data_for_app(app_pkg),
            trust_level: trust_override,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        });
        let request = encode_logi_conn_inner_frame(&request)?;
        let logi_conn_id = random_nonzero_u32();
        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            trust_level: trust_override,
            device_key: peer_key_index,
            service_name: svc.clone(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(account_uid)?),
            encrypted_cred: keys.seal_outbound(&local_credential)?,
            field7_unknown: 0,
            field8_unknown: keys.seal_outbound(&request)?,
        });
        let outer = encode_protocol_miconnect_frame(local_id, 0, logi_conn_id, &sync_info, None)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("open Xiaomi reverse shared_channel logical route")?;

        Ok(Self {
            local_id,
            peer_id: None,
            logi_conn_id,
            phase: ClientClipboardRoutePhase::SyncSent,
            channel,
            fallback_handshake,
            fallback_local_key_index: random_nonzero_u32(),
            fallback_peer_key_index: None,
            route_keys: None,
            target: ClipboardFetchTarget::Text {
                sequence_id: 250,
                item_id: 0,
                mime_code: crate::services::clipboard::topic_payload::MimeCode::OctetStream,
            },
            peer_ip,
            data_dir,
            source_device_id,
            source_device_name,
            source_device_type,
            transfer_done: Arc::new(AtomicBool::new(false)),
            disconnect_sent: false,
            service_name: svc,
            trust_level: trust_override,
            shared_channel_payload: Some(payload),
        })
    }

    pub(super) fn matches_protocol_route(&self, logical: &LogiConnFrame) -> bool {
        logical.logi_conn_id == self.logi_conn_id
            && (logical.remote_id == 0 || logical.remote_id == u32::from(self.local_id))
            && self
                .peer_id
                .is_none_or(|peer_id| logical.local_id == u32::from(peer_id))
    }

    pub(super) fn send_fallback_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        payload: &[u8],
    ) -> anyhow::Result<()> {
        let peer_id = self
            .peer_id
            .context("Xiaomi reverse clipboard DeviceAuth has no peer id")?;
        let auth = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.fallback_local_key_index,
            data: payload.to_vec(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &auth,
            None,
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("send Xiaomi reverse clipboard DeviceAuth payload")
    }

    pub(super) fn send_channel_request(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<()> {
        let peer_id = self
            .peer_id
            .context("Xiaomi reverse clipboard request has no peer id")?;
        let app_pkg = self.service_name.split(':').next().unwrap_or("com.milink.service");
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: self.service_name.clone(),
            private_data: if self.shared_channel_payload.is_some() {
                self.channel.connection_private_data_for_app(app_pkg)
            } else {
                self.channel.connection_private_data()
            },
            trust_level: self.trust_level,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &request,
            Some(keys),
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("send authenticated Xiaomi reverse clipboard request")
    }

    pub(super) fn start_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> anyhow::Result<()> {
        if self.fallback_handshake.phase() != SameAccountClientPhase::NotStarted {
            return Ok(());
        }
        let payload = self
            .fallback_handshake
            .start()
            .context("start Xiaomi reverse clipboard DeviceAuth")?;
        self.send_fallback_auth_payload(session, &payload)
    }

    pub(super) fn handle_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
        auth: AuthHandshakeFrame,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
    ) -> anyhow::Result<()> {
        if self.fallback_handshake.phase() == SameAccountClientPhase::NotStarted {
            bail!("phone sent reverse clipboard DeviceAuth before client start");
        }
        let post_auth = matches!(
            self.fallback_handshake.phase(),
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        );
        if auth.key_index != 0 {
            match self.fallback_peer_key_index {
                Some(index) if index != auth.key_index && !post_auth => {
                    bail!("phone changed key index during reverse clipboard DeviceAuth");
                }
                _ => self.fallback_peer_key_index = Some(auth.key_index),
            }
        }
        let next = self
            .fallback_handshake
            .handle_server_payload(&auth.data)
            .context("process Xiaomi reverse clipboard DeviceAuth payload")?;
        if let Some(payload) = next {
            self.send_fallback_auth_payload(session, &payload)?;
        }
        if self.fallback_handshake.phase() == SameAccountClientPhase::Complete
            && self.route_keys.is_none()
        {
            let session_key = *self
                .fallback_handshake
                .session_key()
                .context("reverse clipboard DeviceAuth completed without a session key")?;
            if let (Some(peer), Some(peer_key_index)) =
                (self.fallback_handshake.peer(), self.fallback_peer_key_index)
            {
                let _ = stores.record_device_auth(
                    identity,
                    peer,
                    self.fallback_local_key_index,
                    peer_key_index,
                    session_key,
                );
            }
            self.route_keys = Some(DirectionalD2dKeys::from_shared_session_key(session_key));
            self.send_channel_request(
                session,
                self.route_keys
                    .as_ref()
                    .expect("reverse clipboard route keys installed above"),
            )?;
            self.phase = ClientClipboardRoutePhase::AwaitingResponse;
        }
        Ok(())
    }

    pub(super) fn active_keys<'a>(
        &'a self,
        root_keys: &'a DirectionalD2dKeys,
    ) -> &'a DirectionalD2dKeys {
        self.route_keys.as_ref().unwrap_or(root_keys)
    }

    pub(super) fn send_disconnect(&mut self, session: &mut XiaomiKcpSession) -> anyhow::Result<()> {
        if self.disconnect_sent {
            return Ok(());
        }
        let Some(peer_id) = self.peer_id else {
            return Ok(());
        };
        self.disconnect_sent = true;
        send_subroute_disconnect(session, self.local_id, peer_id, self.logi_conn_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_protocol_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        account_uid: &str,
        local_key_index: u32,
        peer_key_index: u32,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<bool> {
        if !self.matches_protocol_route(logical) || logical.local_id == 0 {
            bail!("Xiaomi reverse clipboard logical frame used an unexpected route");
        }
        let incoming_peer_id = u8::try_from(logical.local_id)
            .context("Xiaomi reverse clipboard peer id does not fit one byte")?;
        self.peer_id.get_or_insert(incoming_peer_id);

        if !logical.encrypt {
            let inner = decode_logi_conn_inner_frame(&logical.data)?;
            match inner.frame {
                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                    if sync_info.timeout != LOGICAL_SYNC_TIMEOUT_MS
                        || (sync_info.trust_level != self.trust_level
                            && sync_info.trust_level != 0x10
                            && sync_info.trust_level != 0x20
                            && sync_info.trust_level != 0x30)
                        || !sync_info
                            .uid_feature
                            .as_ref()
                            .is_some_and(|feature| feature.matches_account_uid(account_uid))
                    {
                        bail!("Xiaomi reverse clipboard reciprocal sync-info is invalid");
                    }

                    if sync_info.service_name.is_empty()
                        && sync_info.device_key == 0
                        && sync_info.encrypted_cred.is_empty()
                        && sync_info.field8_unknown.is_empty()
                    {
                        self.start_fallback_auth(session)?;
                        return Ok(true);
                    }

                    if (sync_info.device_key != 0
                        && sync_info.device_key != local_key_index
                        && sync_info.device_key != peer_key_index)
                        || supported_logical_service(&sync_info.service_name).is_none()
                    {
                        bail!("Xiaomi reverse clipboard quick sync-info is invalid");
                    }
                    if !sync_info.encrypted_cred.is_empty() {
                        let credential = keys.open_inbound(&sync_info.encrypted_cred)?;
                        validate_quick_device_credential(&credential)?;
                    }
                    if let Some(embedded) = decode_sync_info_embedded_frame(&sync_info)? {
                        let Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) =
                            embedded.frame
                        else {
                            bail!("reverse clipboard sync-info embedded an unexpected frame");
                        };
                        self.start_fallback_auth(session)?;
                        self.handle_fallback_auth(session, auth, identity, stores)?;
                    } else {
                        self.phase = ClientClipboardRoutePhase::AwaitingResponse;
                    }
                    return Ok(true);
                }
                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                    self.handle_fallback_auth(session, auth, identity, stores)?;
                    return Ok(true);
                }
                Some(logi_conn_inner_frame::Frame::Disconnect(_)) => return Ok(false),
                _ => bail!("Xiaomi reverse clipboard route expected sync-info or DeviceAuth"),
            }
        }

        let active_keys = self.active_keys(keys);
        let inner = decode_protocol_logical_frame(logical, Some(active_keys))?;
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Response(response)) => {
                if !matches!(
                    self.phase,
                    ClientClipboardRoutePhase::SyncSent
                        | ClientClipboardRoutePhase::AwaitingResponse
                ) {
                    bail!("Xiaomi reverse clipboard route received a duplicate response");
                }
                if response.status != 0 {
                    bail!(
                        "phone rejected the reverse clipboard route (status={})",
                        response.status
                    );
                }
                let peer_id = self
                    .peer_id
                    .context("Xiaomi reverse clipboard response omitted its peer id")?;
                let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                    status: 0,
                    private_data: Vec::new(),
                    first_sequence: 0,
                    options: None,
                });
                let outer = encode_protocol_miconnect_frame(
                    self.local_id,
                    peer_id,
                    self.logi_conn_id,
                    &ack,
                    Some(active_keys),
                )?;
                let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                session
                    .send_message(&packet)
                    .context("confirm Xiaomi reverse clipboard logical route")?;
                if self.route_keys.is_some() {
                    if let Ok(req_port_pkt) = self.channel.peer_port_request_protocol() {
                        if let Ok(connected) =
                            crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                peer_id,
                                &req_port_pkt,
                                active_keys,
                            )
                        {
                            if let Ok(tp) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)
                            {
                                let _ = session.send_message(&tp);
                            }
                        }
                    }
                }
                self.phase = ClientClipboardRoutePhase::AwaitingChannelOpen;
                Ok(true)
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(_)) => Ok(false),
            _ => bail!("Xiaomi reverse clipboard route received an unexpected frame"),
        }
    }

    pub(super) fn handle_connected_payload(
        &mut self,
        trans_data_type: u8,
        bytes: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> anyhow::Result<()> {
        if self.phase != ClientClipboardRoutePhase::AwaitingChannelOpen {
            bail!("Xiaomi reverse clipboard route is not awaiting Channel SDK negotiation");
        }
        let active_keys = self.active_keys(keys);
        let (destination, plaintext) = match trans_data_type {
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_connected_payload(bytes, active_keys),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                decode_connected_raw_payload_v2(bytes, active_keys)
            }
            _ => bail!("unsupported Xiaomi reverse clipboard payload transport type"),
        }?;
        if destination != self.local_id {
            bail!("Xiaomi reverse clipboard payload used an unexpected destination");
        }
        capture_message("reverse_channel_open_plaintext", &plaintext, 9_001);
        if let Some(sc_payload) = self.shared_channel_payload.clone() {
            let channel = self.channel.clone();
            let peer_ip = self.peer_ip;
            let dev_id = self.source_device_id.clone();
            let svc_name = self.service_name.clone();
            let done = Arc::clone(&self.transfer_done);
            std::thread::Builder::new()
                .name("xiaomi-inbound-shared-channel".into())
                .spawn(move || {
                    if let Ok(proto) = crate::continuity::channel_rpc::decode_channel_protocol(&plaintext) {
                        if proto.protocol_type == crate::continuity::channel_rpc::CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                            if let Ok(resp) = crate::continuity::channel_rpc::ResponseOfPeerPort::decode(proto.payload) {
                                if resp.status == 0 && resp.port > 0 && resp.port <= u32::from(u16::MAX) {
                                    let addr = std::net::SocketAddr::new(peer_ip, resp.port as u16);
                                    let user_secret_key = (resp.user_security_key.len() == 32).then(|| {
                                        crate::continuity::channel_rpc::derive_proxy_channel_secret_key(
                                            &channel.user_security_key(),
                                            &resp.user_security_key,
                                        )
                                    });
                                    if let Ok(mut sock) = crate::continuity::wire::kcp::XiaomiKcpSession::connect(addr) {
                                        let _ = sock.send_message(&crate::continuity::channel_rpc::build_negotiation_request(resp.server_channel_id));
                                        if let Ok(neg_reply) = sock.receive_message(std::time::Duration::from_secs(5)) {
                                            if crate::continuity::channel_rpc::parse_negotiation_response(&neg_reply, resp.server_channel_id).is_ok() {
                                                let is_distributed_file_rpc = svc_name == crate::services::remote_file::DISTRIBUTED_FILE_FULL_SERVICE_NAME
                                                    || svc_name.ends_with(":DistributedFile");
                                                let is_distributed_file_data = svc_name == crate::services::remote_file::DISTRIBUTED_FILE_DATA_SERVICE_NAME
                                                    || svc_name.ends_with(":DistributedFileServer");
                                                let is_mirror_cast = svc_name == crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME
                                                    || svc_name.ends_with(":cast")
                                                    || svc_name.ends_with(":car-cast");
                                                let is_notify_trans = !is_distributed_file_rpc
                                                    && !is_distributed_file_data
                                                    && sc_payload.starts_with(b"{\"jsonrpc\"");
                                                let local_dev_id = crate::runtime::plugins::plugin_host()
                                                    .map(|h| h.remote_file.local_device_id())
                                                    .filter(|s| !s.is_empty())
                                                    .unwrap_or_else(|| dev_id.clone());
                                                let has_notify_key = crate::runtime::plugins::plugin_host()
                                                    .is_some_and(|h| h.notify_trans.has_encryption_key(&dev_id));
                                                let sent_initial = if sc_payload.is_empty() || (is_notify_trans && !has_notify_key) {
                                                    true
                                                } else if let Ok(wrapped) = crate::continuity::channel_rpc::wrap_packet_bytes(&sc_payload) {
                                                    if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                        &wrapped,
                                                        &channel.transport_key(),
                                                        crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                    ) {
                                                        for frag in frags {
                                                            let _ = sock.send_message(&frag);
                                                        }
                                                        let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
                                                        true
                                                    } else {
                                                        false
                                                    }
                                                } else {
                                                    false
                                                };
                                                if sent_initial {
                                                    {
                                                        if is_notify_trans {
                                                            let mut sent_sub = has_notify_key;
                                                            let mut sent_ack_and_sub = false;
                                                            let mut installed_enc_num: Option<i32> = None;
                                                            for _ in 0..8 {
                                                                if !sent_sub {
                                                                    for _ in 0..40 {
                                                                        if crate::runtime::plugins::plugin_host()
                                                                            .is_some_and(|h| h.notify_trans.has_encryption_key(&dev_id))
                                                                        {
                                                                            sent_sub = true;
                                                                            let sub_rpc = crate::services::notify_trans::NotifyTransService::build_jsonrpc_subscribe(&local_dev_id);
                                                                            if let Ok(w_sub) = crate::continuity::channel_rpc::wrap_packet_bytes(&sub_rpc) {
                                                                                if let Ok(f_sub) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                    &w_sub,
                                                                                    &channel.transport_key(),
                                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                                ) {
                                                                                    for frag in f_sub {
                                                                                        let _ = sock.send_message(&frag);
                                                                                    }
                                                                                    let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
                                                                                }
                                                                            }
                                                                            break;
                                                                        }
                                                                        std::thread::sleep(std::time::Duration::from_millis(100));
                                                                    }
                                                                    if !sent_sub {
                                                                        break;
                                                                    }
                                                                }
                                                                let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet(
                                                                    &mut sock,
                                                                    &channel.transport_key(),
                                                                    std::time::Duration::from_secs(4),
                                                                ) else {
                                                                    break;
                                                                };
                                                                let Ok(inner) = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt) else {
                                                                    continue;
                                                                };
                                                                let text = String::from_utf8_lossy(inner);
                                                                tracing::info!(%dev_id, rpc_msg = %text, "Inbound NotificationTrans JSON-RPC recv");
                                                                let Ok(val) = serde_json::from_slice::<serde_json::Value>(inner) else {
                                                                    continue;
                                                                };
                                                                if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
                                                                    if let Some(req_id) = val.get("id").and_then(|v| v.as_i64()) {
                                                                        let ack_resp = serde_json::to_vec(&serde_json::json!({
                                                                            "jsonrpc": "2.0",
                                                                            "id": req_id,
                                                                            "result": serde_json::Value::Null
                                                                        }))
                                                                        .unwrap_or_default();
                                                                        if let Ok(w_ack) = crate::continuity::channel_rpc::wrap_packet_bytes(&ack_resp) {
                                                                            if let Ok(f_ack) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                &w_ack,
                                                                                &channel.transport_key(),
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in f_ack {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                                let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
                                                                            }
                                                                        }
                                                                    }
                                                                    if method.ends_with(".onSuccess") {
                                                                        let param_obj = val.get("params").and_then(|p| {
                                                                            if p.is_array() {
                                                                                p.as_array().and_then(|a| a.first())
                                                                            } else {
                                                                                Some(p)
                                                                            }
                                                                        });
                                                                        if let Some(p) = param_obj {
                                                                            let key_b64 = p.get("encryptionKey").and_then(|v| v.as_str()).unwrap_or("");
                                                                            let enc_num = p.get("encryptionNumber").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                                                                            if let Ok(key) = crate::services::notify_trans::decode_encryption_key(key_b64) {
                                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                                    host.notify_trans.install_peer_encryption_key(&dev_id, key, enc_num);
                                                                                    host.notify_trans.mark_peer_ready(&dev_id);
                                                                                }
                                                                                installed_enc_num = Some(enc_num);
                                                                                tracing::info!(%dev_id, enc_num, "Installed NotificationTrans AES-256-GCM key from phone (inbound)!");
                                                                            }
                                                                        }
                                                                    } else if method.ends_with(".onResult") {
                                                                        if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                            host.notify_trans.mark_peer_ready(&dev_id);
                                                                        }
                                                                        break;
                                                                    }
                                                                }
                                                                if !sent_ack_and_sub {
                                                                    if let Some(enc_num) = installed_enc_num {
                                                                        sent_ack_and_sub = true;
                                                                        for next_rpc in [
                                                                            crate::services::notify_trans::NotifyTransService::build_jsonrpc_ack_key(&local_dev_id, enc_num),
                                                                            crate::services::notify_trans::NotifyTransService::build_jsonrpc_subscribe(&local_dev_id),
                                                                        ] {
                                                                            if let Ok(w_next) = crate::continuity::channel_rpc::wrap_packet_bytes(&next_rpc) {
                                                                                if let Ok(f_next) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                    &w_next,
                                                                                    &channel.transport_key(),
                                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                                ) {
                                                                                    for frag in f_next {
                                                                                        let _ = sock.send_message(&frag);
                                                                                    }
                                                                                }
                                                                            }
                                                                        }
                                                                        let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
                                                                    }
                                                                }
                                                            }
                                                        } else if is_mirror_cast {
                                                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                host.mirror_cast.set_peer_ip(&dev_id, peer_ip.to_string());
                                                            }
                                                            let trust_msg = crate::services::mirror::protocol::MirrorCastMessage::Trust(
                                                                crate::services::mirror::protocol::ProtoTrust::query_phone_auth_status(),
                                                            )
                                                            .encode();
                                                            if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&trust_msg) {
                                                                if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                    &w,
                                                                    &channel.transport_key(),
                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                ) {
                                                                    for frag in frags {
                                                                        let _ = sock.send_message(&frag);
                                                                    }
                                                                }
                                                            }
                                                            let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
                                                            let channel_cipher = crate::continuity::channel_rpc::new_channel_cipher(&channel.transport_key());
                                                            let fallback_cipher = user_secret_key.as_ref().map(crate::continuity::channel_rpc::new_channel_cipher);
                                                            let start_time = std::time::Instant::now();
                                                            let mut last_hb = std::time::Instant::now();
                                                            while start_time.elapsed() < std::time::Duration::from_secs(3600) {
                                                                if last_hb.elapsed() >= std::time::Duration::from_secs(2) {
                                                                    last_hb = std::time::Instant::now();
                                                                    let hb = crate::services::mirror::protocol::MirrorCastMessage::Heartbeat.encode();
                                                                    if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&hb) {
                                                                        if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                                                            &w,
                                                                            &channel_cipher,
                                                                            crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                        ) {
                                                                            for frag in frags {
                                                                                let _ = sock.send_message(&frag);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                    let outbound_pkts = host.mirror_cast.drain_outbound_for(&dev_id);
                                                                    if !outbound_pkts.is_empty() {
                                                                        for out_pkt in outbound_pkts {
                                                                            if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&out_pkt) {
                                                                                if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                                                                    &w,
                                                                                    &channel_cipher,
                                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                                ) {
                                                                                    for frag in frags {
                                                                                        // `send_message` 内部已立即调用 `ikcp_flush` 将数据报推入网卡，
                                                                                        // 此处不再逐包停等对端 Wi-Fi ACK，避免拖拽事件出现 RTT 级阻塞。
                                                                                        let _ = sock.send_message(&frag);
                                                                                    }
                                                                                }
                                                                            }
                                                                        }
                                                                        if sock.pending_send_segments() > crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK {
                                                                            let _ = sock.wait_send_below(
                                                                                crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK,
                                                                                std::time::Duration::from_millis(10),
                                                                            );
                                                                        }
                                                                    }
                                                                }
                                                                if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_cipher(
                                                                    &mut sock,
                                                                    &channel_cipher,
                                                                    fallback_cipher.as_ref(),
                                                                    std::time::Duration::from_millis(2),
                                                                ) {
                                                                    let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt)
                                                                        .unwrap_or(&pkt);
                                                                    let replies = crate::runtime::plugins::dispatch_plugin_payload(
                                                                        "cast",
                                                                        &dev_id,
                                                                        inner,
                                                                    );
                                                                    for reply in replies {
                                                                        if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&reply) {
                                                                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                                                                &w,
                                                                                &channel_cipher,
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in frags {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                    if host.cast.is_stop_requested_for(&dev_id)
                                                                        || matches!(
                                                                            host.cast.current_state_for(&dev_id),
                                                                            crate::services::mirror::session::CastSessionState::Terminated
                                                                        )
                                                                    {
                                                                        break;
                                                                    }
                                                                }
                                                            }
                                                        } else if is_distributed_file_rpc {
                                                            let canonical_id = crate::services::remote_file::RemoteFileService::canonical_device_id(&dev_id);
                                                            std::thread::sleep(std::time::Duration::from_millis(450));
                                                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                host.remote_file.register_peer(&canonical_id, "", &peer_ip.to_string());
                                                                for boot_pkt in host.remote_file.build_session_bootstrap_rpcs() {
                                                                    if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&boot_pkt) {
                                                                        if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                            &w,
                                                                            &channel.transport_key(),
                                                                            crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                        ) {
                                                                            for frag in frags {
                                                                                let _ = sock.send_message(&frag);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
                                                            }
                                                            let start_time = std::time::Instant::now();
                                                            while start_time.elapsed() < std::time::Duration::from_secs(600) {
                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                    for out_rpc in host.remote_file.drain_outbound_rpc(&canonical_id) {
                                                                        if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&out_rpc) {
                                                                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                &w,
                                                                                &channel.transport_key(),
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in frags {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                    let _ = sock.wait_send_drained(std::time::Duration::from_millis(50));
                                                                }
                                                                if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_fallback(
                                                                    &mut sock,
                                                                    &channel.transport_key(),
                                                                    user_secret_key.as_ref(),
                                                                    std::time::Duration::from_millis(120),
                                                                ) {
                                                                    let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt)
                                                                        .unwrap_or(&pkt);
                                                                    let replies = crate::runtime::plugins::dispatch_plugin_payload(
                                                                        "DistributedFile",
                                                                        &canonical_id,
                                                                        inner,
                                                                    );
                                                                    for reply in replies {
                                                                        if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&reply) {
                                                                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                &w,
                                                                                &channel.transport_key(),
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in frags {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                    let _ = sock.wait_send_drained(std::time::Duration::from_millis(200));
                                                                }
                                                            }
                                                        } else if is_distributed_file_data {
                                                            let canonical_id = crate::services::remote_file::RemoteFileService::canonical_device_id(&dev_id);
                                                            let start_time = std::time::Instant::now();
                                                            while start_time.elapsed() < std::time::Duration::from_secs(600) {
                                                                if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_fallback(
                                                                    &mut sock,
                                                                    &channel.transport_key(),
                                                                    user_secret_key.as_ref(),
                                                                    std::time::Duration::from_millis(200),
                                                                ) {
                                                                    if let Ok(meta) = crate::continuity::channel_rpc::parse_distributed_file_packet_metadata(&pkt) {
                                                                        let _ = crate::continuity::channel_rpc::send_encrypted_packet(
                                                                            &mut sock,
                                                                            &channel.transport_key(),
                                                                            &crate::continuity::channel_rpc::wrap_file_stream_state(meta.packet_id, 2, 0xffff),
                                                                        );
                                                                        if let Ok(file_bytes) = crate::continuity::channel_rpc::receive_distributed_file_stream(
                                                                            &mut sock,
                                                                            &channel.transport_key(),
                                                                            meta.packet_id,
                                                                            meta.content_len,
                                                                        ) {
                                                                            let tag_or_type = if !meta.tag.is_empty() {
                                                                                meta.tag.as_str()
                                                                            } else {
                                                                                meta.content_type.as_str()
                                                                            };
                                                                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                                host.remote_file.handle_data_channel_packet(
                                                                                    &canonical_id,
                                                                                    tag_or_type,
                                                                                    &file_bytes,
                                                                                );
                                                                            }
                                                                        }
                                                                    } else {
                                                                        let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt)
                                                                            .unwrap_or(&pkt);
                                                                        if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                            host.remote_file.handle_data_channel_packet(
                                                                                &canonical_id,
                                                                                "",
                                                                                inner,
                                                                            );
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    done.store(true, std::sync::atomic::Ordering::Release);
                })
                .ok();
            self.phase = ClientClipboardRoutePhase::ChannelOpenConsumed;
            return Ok(());
        }

        spawn_reverse_clipboard_receiver(
            "xiaomi-inbound-clipboard-receiver",
            self.channel.clone(),
            self.peer_ip,
            plaintext,
            self.target.clone(),
            self.data_dir.clone(),
            self.source_device_id.clone(),
            self.source_device_name.clone(),
            self.source_device_type.clone(),
            Arc::clone(&self.transfer_done),
        )?;
        self.phase = ClientClipboardRoutePhase::ChannelOpenConsumed;
        Ok(())
    }
}
