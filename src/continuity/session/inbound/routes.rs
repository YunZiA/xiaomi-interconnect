//! 入站主连接上的逻辑子路由；公共状态与数据通道由 session 公共层持有。
use super::constants::LOGICAL_SYNC_TIMEOUT_MS;
use super::constants::MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE;
use super::constants::SAME_ACCOUNT_TRUST_LEVEL;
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
use crate::continuity::channel_rpc::ChannelRpcClient;
use crate::continuity::channel_rpc::ChannelRpcServer;
use crate::continuity::session::bindings::SessionBindings;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::session::lan_preference::try_request_mishare_lan_fallback;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::logical_channel::decode_protocol_logical_frame;
use crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::continuity::wire::netbus_frame::auth_handshake_inner_frame;
use crate::continuity::wire::netbus_frame::decode_logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::decode_sync_info_embedded_frame;
use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::AuthHandshakeFrame;
use crate::continuity::wire::netbus_frame::LogiConnFrame;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use anyhow::bail;
use anyhow::Context;
use prost::Message;
use std::net::IpAddr;
use std::path::PathBuf;

pub(super) use crate::continuity::netbus::routes::{
    ClientRoutePhase as ClientClipboardRoutePhase, PeerRoutePhase as PeerClipboardRoutePhase,
};

pub(super) use crate::continuity::session::shared_routes::{
    encode_auth_reciprocal_sync_info, encode_quick_reciprocal_sync_info,
    send_subroute_accept_response_with_upgrade, send_subroute_disconnect, ClipboardFetchTarget,
};

/// 入站主连接上主动打开的剪贴板或共享通道。
pub(super) struct ClientClipboardRoute {
    pub(super) state: crate::continuity::session::clipboard_subroute::ClipboardSubroute,
}

impl std::ops::Deref for ClientClipboardRoute {
    type Target = crate::continuity::session::clipboard_subroute::ClipboardSubroute;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl std::ops::DerefMut for ClientClipboardRoute {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

pub(super) struct PeerClipboardRoute {
    pub(super) state: crate::continuity::session::peer_subroute::PeerSubroute,
}
impl std::ops::Deref for PeerClipboardRoute {
    type Target = crate::continuity::session::peer_subroute::PeerSubroute;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl std::ops::DerefMut for PeerClipboardRoute {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl PeerClipboardRoute {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn accept_initial_sync(
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        account_uid: &str,
        local_key_index: u32,
        peer_key_index: u32,
        local_id: u8,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
        keys: &DirectionalD2dKeys,
        identity: &DeviceIdentity,
        peer_candidates: &[TrustedPeerCredential],
        business_peer: Option<crate::continuity::netbus::peer::PeerIdentity>,
        business_account: Option<String>,
        data_dir: PathBuf,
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
                if let Ok((request, req_upgrade)) =
                    decode_authenticated_request_with_upgrade(&plaintext)
                {
                    has_embedded_request = true;
                    embedded_upgrade = req_upgrade;
                    embedded_conn_type = request.request_conn_type;
                    let req_svc = supported_logical_service(&request.service_name);
                    if !request.private_data.is_empty()
                        && req_svc != Some(SupportedLogicalService::MessageCenter)
                    {
                        channel_server =
                            ChannelRpcServer::from_connection_private_data_for_service(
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
            && bindings.p2p.policy.p2p_upgrade_allowed_for_service(
                is_mishare,
                crate::continuity::transport::p2p::session_peer_on_lan(session),
            );
        let mut route = Self {
            state: crate::continuity::session::peer_subroute::PeerSubroute {
                data_dir,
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
                opened_at: std::time::Instant::now(),
                channel_server,
                channel_server_opened: false,
                identity: identity.clone(),
                peer_candidates: peer_candidates.to_vec(),
                auth_local_key_index: random_nonzero_u32(),
                server_handshake: None,
                derived_keys: None,
                business_peer,
                business_account,
            },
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
                session,
                &route.service_name,
                embedded_conn_type,
                local_device_info,
                (route.local_id, route.peer_id, route.logi_conn_id),
                keys,
                bindings.p2p.policy.p2p_preference(),
            )? {
                return Ok(None);
            }
            let upgrade_reply = bindings.p2p.policy.p2p_query_response_for_service(
                is_mishare,
                needs_p2p_upgrade,
                embedded_upgrade
                    .as_ref()
                    .and_then(|u| u.server_query.as_ref()),
                &local_device_info.ip,
                crate::continuity::transport::p2p::session_peer_on_lan(session),
            );
            route.send_accept_response_with_upgrade(session, keys, upgrade_reply)?;
            if route.is_connected() && route.channel_server.is_some() {
                route.send_clipboard_channel_open(session, keys, bindings)?;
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
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        if self.channel_server_opened || self.channel_server.is_none() {
            return Ok(());
        }
        if !self.is_connected() {
            bail!("Xiaomi clipboard logical route is not connected");
        }
        self.state.open_channel(session, keys, bindings)
    }

    /// P2P 建链失败后，复用原路由把剪贴板通道重新开放在 WLAN 上。
    pub(super) fn poll_failed_p2p_upgrade(
        &mut self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        if self.state.reclaim_failed_upgrade(bindings) {
            self.send_clipboard_channel_open(session, keys, bindings)?;
        }
        Ok(())
    }

    pub(super) fn handle_protocol_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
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
                    session,
                    &request.service_name,
                    request.request_conn_type,
                    local_device_info,
                    (self.local_id, self.peer_id, self.logi_conn_id),
                    &effective_keys,
                    bindings.p2p.policy.p2p_preference(),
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
                        ChannelRpcServer::from_connection_private_data_for_service(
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
                let upgrade_reply =
                    bindings.p2p.policy.p2p_query_response_for_service(
                        is_mishare,
                        needs_p2p_upgrade,
                        inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                        &local_device_info.ip,
                        crate::continuity::transport::p2p::session_peer_on_lan(session),
                    );
                let upgrading = upgrade_reply.is_some();
                self.send_accept_response_with_upgrade(session, &effective_keys, upgrade_reply)?;
                self.phase = if request.further_confirm || upgrading {
                    PeerClipboardRoutePhase::AwaitingResponseAck
                } else {
                    PeerClipboardRoutePhase::Connected
                };
                if self.is_connected() && self.channel_server.is_some() {
                    self.send_clipboard_channel_open(
                        session,
                        &effective_keys,
                        bindings,
                    )?;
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
                        crate::continuity::transport::p2p::spawn_p2p_client_upgrade_worker(
                            self.data_dir.clone(),
                            avail.clone(),
                            self.local_id,
                            self.peer_id,
                            self.logi_conn_id,
                            bindings.p2p.policy.p2p_upgrade_allowed_for_service(
                                matches!(
                                    self.service,
                                    SupportedLogicalService::MiShare
                                        | SupportedLogicalService::CrossFileShare
                                ),
                                crate::continuity::transport::p2p::session_peer_on_lan(session),
                            ),
                            local_device_info.device_id_short.clone(),
                            self.identity.did.clone(),
                            local_device_info.device_name.clone(),
                            self.identity.uid.clone(),
                            effective_keys.clone(),
                            self.business_peer.as_ref().map(|peer| crate::continuity::transport::p2p::P2pHandoffKey::wlan(peer, self.logi_conn_id)),
                            Some(self.service_name.clone()),
                            self.business_peer.clone(),
                            self.business_account.clone(),
                            self.channel_server.take(),
                            bindings,
                        );
                        self.channel_server_opened = true;
                        self.phase = PeerClipboardRoutePhase::Connected;
                        return Ok(true);
                    }
                }
                self.phase = PeerClipboardRoutePhase::Connected;
                if self.channel_server.is_some() {
                    self.send_clipboard_channel_open(
                        session,
                        &effective_keys,
                        bindings,
                    )?;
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
                crate::continuity::transport::p2p::spawn_p2p_client_upgrade_worker(
                    self.data_dir.clone(),
                    avail.clone(),
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    bindings.p2p.policy.p2p_upgrade_allowed_for_service(
                        matches!(
                            self.service,
                            SupportedLogicalService::MiShare
                                | SupportedLogicalService::CrossFileShare
                        ),
                        crate::continuity::transport::p2p::session_peer_on_lan(session),
                    ),
                    local_device_info.device_id_short.clone(),
                    self.identity.did.clone(),
                    local_device_info.device_name.clone(),
                    self.identity.uid.clone(),
                    effective_keys.clone(),
                    self.business_peer.as_ref().map(|peer| crate::continuity::transport::p2p::P2pHandoffKey::wlan(peer, self.logi_conn_id)),
                    Some(self.service_name.clone()),
                    self.business_peer.clone(),
                    self.business_account.clone(),
                    self.channel_server.take(),
                    bindings,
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
                let reply = bindings.p2p.policy.p2p_query_response_for_service(
                    is_mishare,
                    true,
                    upgrade.server_query.as_ref(),
                    &local_device_info.ip,
                    crate::continuity::transport::p2p::session_peer_on_lan(session),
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
                self.send_clipboard_channel_open(session, &effective_keys, bindings)?;
            }
            return Ok(true);
        }
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(_))
            | Some(logi_conn_inner_frame::Frame::ResponseAck(_)) => Ok(true),
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                let handshake = match self.state.server_handshake.as_mut() {
                    Some(existing) => existing,
                    None => {
                        let created = SameAccountServerHandshake::with_peer_candidates(
                            self.state.identity.clone(),
                            Vec::new(),
                            None,
                            self.state.peer_candidates.clone(),
                        )?;
                        self.state.server_handshake.insert(created)
                    }
                };
                let response = handshake.handle_client_payload(&auth.data)?;
                let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                    key_index: self.state.auth_local_key_index,
                    data: response,
                });
                let outer = encode_protocol_miconnect_frame(
                    self.state.local_id,
                    self.state.peer_id,
                    self.state.logi_conn_id,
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
                    self.state.derived_keys =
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
        self.state
            .send_connected(session, trans_data_type, bytes, keys)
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
        let channel = ChannelRpcClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)
                .context("prepare reverse clipboard DeviceAuth fallback")?;
        let request = crate::continuity::session::clipboard_subroute::ClipboardSubroute::request(
            &channel,
            MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE,
            SAME_ACCOUNT_TRUST_LEVEL,
            false,
        );
        let logi_conn_id = random_nonzero_u32();
        let outer = crate::continuity::session::shared_routes::encode_client_subroute_open(
            local_id,
            logi_conn_id,
            peer_key_index,
            account_uid,
            local_device_info,
            request,
            keys,
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("open Xiaomi reverse clipboard logical route")?;

        Ok(Self {
            state: crate::continuity::session::clipboard_subroute::ClipboardSubroute::new(
                local_id,
                logi_conn_id,
                channel,
                fallback_handshake,
                random_nonzero_u32(),
                target,
                peer_ip,
                data_dir,
                source_device_id,
                source_device_name,
                source_device_type,
                String::from(MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE),
                SAME_ACCOUNT_TRUST_LEVEL,
                None,
            ),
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
        let channel = ChannelRpcClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)
                .context("prepare reverse shared_channel DeviceAuth fallback")?;
        let svc = svc_override.to_string();
        // 必须传入完整 `svc`（含 `:DistributedFile` / `:DistributedFileServer`），
        // 否则 `connection_private_data_for_app` 会把 `platform_type` 编成 1 (Android)，
        // 被手机侧 `FSServer.onChannelOrRpcConfirm` 按 `ERR_CLIENT_IS_ANDROID (521)` 拒绝。
        let request = crate::continuity::session::clipboard_subroute::ClipboardSubroute::request(
            &channel,
            &svc,
            trust_override,
            true,
        );
        let logi_conn_id = random_nonzero_u32();
        let outer = crate::continuity::session::shared_routes::encode_client_subroute_open(
            local_id,
            logi_conn_id,
            peer_key_index,
            account_uid,
            local_device_info,
            request,
            keys,
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("open Xiaomi reverse shared_channel logical route")?;

        Ok(Self {
            state: crate::continuity::session::clipboard_subroute::ClipboardSubroute::new(
                local_id,
                logi_conn_id,
                channel,
                fallback_handshake,
                random_nonzero_u32(),
                ClipboardFetchTarget::Text {
                    sequence_id: 250,
                    item_id: 0,
                    mime_code: 0,
                },
                peer_ip,
                data_dir,
                source_device_id,
                source_device_name,
                source_device_type,
                svc,
                trust_override,
                Some(payload),
            ),
        })
    }

    pub(super) fn send_fallback_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        payload: &[u8],
    ) -> anyhow::Result<()> {
        let peer_id = self
            .peer_id
            .context("Xiaomi reverse clipboard DeviceAuth has no peer id")?;
        let outer = self.state.encode_fallback_auth(peer_id, payload)?;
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
        let outer = self.state.encode_channel_request(peer_id, keys)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("send authenticated Xiaomi reverse clipboard request")
    }

    pub(super) fn start_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> anyhow::Result<()> {
        let Some(payload) = self
            .state
            .start_fallback()
            .context("start Xiaomi reverse clipboard DeviceAuth")?
        else {
            return Ok(());
        };
        self.send_fallback_auth_payload(session, &payload)
    }

    pub(super) fn handle_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
        auth: AuthHandshakeFrame,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
    ) -> anyhow::Result<()> {
        use crate::continuity::session::clipboard_subroute::FallbackAuthError;
        self.state
            .accept_fallback_key_index(auth.key_index)
            .map_err(|err| match err {
                FallbackAuthError::NotStarted => {
                    anyhow::anyhow!("phone sent reverse clipboard DeviceAuth before client start")
                }
                FallbackAuthError::ChangedKeyIndex => {
                    anyhow::anyhow!("phone changed key index during reverse clipboard DeviceAuth")
                }
            })?;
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
        bindings: &SessionBindings,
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
                    tracing::info!(
                        svc = %self.service_name,
                        sync_trust = sync_info.trust_level,
                        self_trust = self.trust_level,
                        sync_svc = %sync_info.service_name,
                        dev_key = sync_info.device_key,
                        "入站会话子路由收到对端 SyncInfo"
                    );
                    if sync_info.timeout != LOGICAL_SYNC_TIMEOUT_MS
                        || !crate::continuity::session::shared_routes::is_accepted_subroute_trust_level(
                            sync_info.trust_level,
                            self.trust_level,
                        )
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
                Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                    tracing::info!(
                        svc = %self.service_name,
                        logi_conn_id = self.logi_conn_id,
                        status = disc.status,
                        reason = %disc.reason,
                        "入站会话子路由收到未加密 Disconnect"
                    );
                    self.last_reject_status = Some(disc.status);
                    self.last_disconnect_reason = disc.reason;
                    bindings.route_disconnected(&self.service_name, &self.source_device_id);
                    return Ok(false);
                }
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
                    tracing::warn!(
                        svc = %self.service_name,
                        logi_conn_id = self.logi_conn_id,
                        status = response.status,
                        desc = %response.description,
                        "入站会话子路由被对端拒绝 (Response)"
                    );
                    self.last_reject_status = Some(response.status);
                    self.last_disconnect_reason = response.description;
                    bindings.route_disconnected(&self.service_name, &self.source_device_id);
                    bail!(
                        "phone rejected the reverse clipboard route (status={})",
                        response.status
                    );
                }
                let peer_id = self
                    .peer_id
                    .context("Xiaomi reverse clipboard response omitted its peer id")?;
                let ack = crate::continuity::netbus::routes::accepted_response_ack();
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
                tracing::info!(
                    svc = %self.service_name,
                    logi_conn_id = self.logi_conn_id,
                    "入站会话子路由已确认，等待对端返回 Channel 端口"
                );
                Ok(true)
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                tracing::info!(
                    svc = %self.service_name,
                    logi_conn_id = self.logi_conn_id,
                    status = disc.status,
                    reason = %disc.reason,
                    "入站会话子路由收到加密 Disconnect"
                );
                self.last_reject_status = Some(disc.status);
                self.last_disconnect_reason = disc.reason;
                bindings.route_disconnected(&self.service_name, &self.source_device_id);
                Ok(false)
            }
            _ => bail!("Xiaomi reverse clipboard route received an unexpected frame"),
        }
    }

    pub(super) fn handle_connected_payload(
        &mut self,
        trans_data_type: u8,
        bytes: &[u8],
        keys: &DirectionalD2dKeys,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        use crate::continuity::session::clipboard_subroute::ChannelOpenError;
        let plaintext = self
            .state
            .decode_channel_open(trans_data_type, bytes, keys)
            .map_err(|err| match err {
                ChannelOpenError::WrongRoute => anyhow::anyhow!(
                    "Xiaomi reverse clipboard route is not awaiting the expected channel open"
                ),
                ChannelOpenError::Decode(err) => err,
            })?;
        capture_message("reverse_channel_open_plaintext", &plaintext, 9_001);
        self.state.consume_channel_open(
            plaintext,
            "xiaomi-inbound-shared-channel",
            "入站子路由",
            "xiaomi-inbound-clipboard-receiver",
            bindings,
        )
    }
}
