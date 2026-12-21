//! connected responsibilities of the Xiaomi inbound service.
use super::cli::env_flag;
use super::diagnostics::capture_message;
use super::diagnostics::capture_observed;
use super::identity::IdentityStores;
use super::identity::PeerDisplayInfo;
use super::physical::Observation;
use super::protocol::decode_authenticated_request;
use super::protocol::peer_initial_sync_info;
use super::protocol::random_nonzero_u8;
use super::protocol::supported_logical_service;
use super::protocol::validate_message_center_request;
use super::protocol::validate_quick_device_credential;
use super::protocol::InitialLogicalSync;
use super::protocol::SupportedLogicalService;
use super::routes::encode_quick_reciprocal_sync_info;
use super::routes::ClientClipboardRoute;
use super::routes::ClipboardFetchTarget;
use super::routes::PeerClipboardRoute;
use crate::host::clipboard::ClipboardMonitor;
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::logical_channel::encode_connected_payload;
use crate::continuity::wire::logical_channel::encode_connected_payload_v2;
use crate::continuity::wire::logical_channel::decode_connected_payload;
use crate::continuity::wire::logical_channel::decode_connected_payload_v2;
use crate::continuity::wire::logical_channel::decode_connected_raw_payload_v2;
use crate::continuity::wire::logical_channel::decode_protocol_logical_frame;
use crate::continuity::wire::logical_channel::encode_connected_module_payload_v2;
use crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::services::clipboard::topic_payload::MimeCode;
use crate::services::clipboard::topic_payload::TopicMessage;
use crate::services::clipboard::message_center::build_universal_clipboard_sync_frame;
use crate::services::clipboard::message_center::parse_universal_clipboard_sync_frame;
use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::response_inner_frame;
use crate::continuity::wire::netbus_frame::AuthHandshakeFrame;
use crate::continuity::wire::netbus_frame::LogiConnFrame;
use crate::continuity::wire::netbus_frame::LogiConnRequestFrame;
use crate::continuity::wire::netbus_frame::LogiConnResponseFrame;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::continuity::wire::sync_frame::build_adv_key_reply;
use crate::continuity::wire::sync_frame::build_adv_key_sync;
use crate::continuity::wire::sync_frame::build_device_info_reply;
use crate::continuity::wire::sync_frame::build_device_info_sync;
use crate::continuity::wire::sync_frame::build_device_offline_notify;
use crate::continuity::wire::sync_frame::parse_adv_key_exchange;
use crate::continuity::wire::sync_frame::parse_device_info_exchange;
use crate::continuity::wire::sync_frame::AdvKeyExchange;
use crate::continuity::wire::sync_frame::DeviceInfoExchange;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::sync_frame::ADV_KEY_LEN;
use crate::continuity::session::ipc_bus::claim_remote_clipboard_fetch;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use crate::continuity::wire::logical_channel::decode_typed_module_payload;
use crate::continuity::wire::logical_channel::encode_typed_module_payload;
use crate::continuity::wire::logical_channel::PayloadModule;
use crate::continuity::channel_rpc::clipboard_file_receive_diagnostic_code;
use crate::continuity::channel_rpc::OutboundClipboardHistory;
use crate::continuity::session::ipc_bus::emit_xiaomi_clipboard_event;
use crate::continuity::session::ipc_bus::emit_xiaomi_clipboard_file_start_event;
use crate::continuity::session::ipc_bus::emit_xiaomi_service_diagnostic;
use crate::continuity::session::ipc_bus::xiaomi_service_mode as service_mode;
use crate::continuity::identity::x509::VerifiedXiaomiPeer;
use anyhow::bail;
use anyhow::Context;
use prost::Message;
use std::collections::HashSet;
use std::path::Path;

pub(super) struct ConnectedLogicalSession {
    pub(super) local_id: u8,
    pub(super) peer_id: u8,
    pub(super) logi_conn_id: u32,
    /// The reusable local D2D key index is needed again when the phone opens
    /// an additional authenticated business route on this physical session.
    pub(super) local_key_index: u32,
    /// HyperOS builds differ on whether a secondary SyncInfo selects the
    /// locally owned or peer-owned half of the persisted D2D key record.
    pub(super) peer_key_index: u32,
    pub(super) peer: VerifiedXiaomiPeer,
    pub(super) keys: DirectionalD2dKeys,
    pub(super) fallback_keys: Vec<DirectionalD2dKeys>,
    pub(super) service: SupportedLogicalService,
    pub(super) connected: bool,
    pub(super) awaiting_response_ack: bool,
    pub(super) allow_auth_fallback: bool,
    pub(super) initial_networking_sent: bool,
    pub(super) pending_request: Option<LogiConnRequestFrame>,
    /// Present only while replying to a phone-initiated D2D quick connection.
    pub(super) quick_local_key_index: Option<u32>,
    /// Service name echoed in the reciprocal sync-info.
    pub(super) peer_service: String,
    pub(super) peer_display: PeerDisplayInfo,
    /// Newer HyperOS releases open universalClipboard as a second logical
    /// business route instead of publishing only on the root MessageCenter
    /// route. Those routes share this physical session's authenticated keys.
    pub(super) peer_clipboard_routes: Vec<PeerClipboardRoute>,
    /// File publications arrive on the phone-initiated MessageCenter session,
    /// so their reverse byte-fetch routes must live on this same KCP session.
    pub(super) client_clipboard_routes: Vec<ClientClipboardRoute>,
    /// Other Xiaomi services may multiplex independent logical connections on
    /// the same physical KCP session. The clipboard probe deliberately leaves
    /// those routes unaccepted without terminating its MessageCenter route.
    pub(super) ignored_peer_routes: HashSet<(u32, u32)>,
    pub(super) channel_server:
        Option<crate::continuity::channel_rpc::UniversalClipboardChannelServer>,
    pub(super) channel_server_opened: bool,
    pub(super) sync_timeout: u32,
    pub(super) sync_trust_level: u32,
}
impl ConnectedLogicalSession {
    pub(super) fn from_quick(
        initial: InitialLogicalSync,
        peer_did_candidates: &[String],
        peer_display: PeerDisplayInfo,
        stores: &IdentityStores,
    ) -> anyhow::Result<Self> {
        if initial.sync_info.field8_unknown.is_empty() {
            bail!("Xiaomi quick-connect sync-info omitted its encrypted request");
        }
        let mut key_candidates = stores
            .d2d_keys
            .inbound_authentication_candidates(initial.sync_info.device_key);
        // The physical id is only a non-authoritative ordering hint.  Real
        // devices commonly use an id unrelated to their certificate DID.
        key_candidates.sort_by_key(|stored| {
            !peer_did_candidates
                .iter()
                .any(|candidate| candidate == stored.peer_did())
        });

        let candidate_count = key_candidates.len();
        let mut credential_auth_count = 0usize;
        let mut credential_valid_count = 0usize;
        let mut request_auth_count = 0usize;
        let mut request_decode_count = 0usize;
        let mut request_valid_count = 0usize;
        let mut authenticated = None;
        for stored in key_candidates {
            let Ok(credential) = stored
                .keys()
                .open_inbound(&initial.sync_info.encrypted_cred)
            else {
                continue;
            };
            credential_auth_count += 1;
            if validate_quick_device_credential(&credential).is_err() {
                continue;
            }
            credential_valid_count += 1;
            let Ok(request_plaintext) = stored
                .keys()
                .open_inbound(&initial.sync_info.field8_unknown)
            else {
                continue;
            };
            request_auth_count += 1;
            let Ok(request) = decode_authenticated_request(&request_plaintext) else {
                continue;
            };
            request_decode_count += 1;
            if validate_message_center_request(&request).is_err() {
                continue;
            }
            request_valid_count += 1;
            if authenticated.is_some() {
                bail!("multiple authenticated Xiaomi D2D keys match the quick-connect request");
            }
            authenticated = Some((stored, request));
        }
        let Some((stored, request)) = authenticated else {
            bail!(
                "no authenticated Xiaomi D2D key matches the quick-connect request (candidates={candidate_count}, credential_auth={credential_auth_count}, credential_valid={credential_valid_count}, request_auth={request_auth_count}, request_decode={request_decode_count}, request_valid={request_valid_count})"
            );
        };
        let certificate_peer_did = stored.peer_did().to_owned();
        let local_key_index = stored.local_key_index();
        let peer_key_index = stored.peer_key_index();
        let peer_service = request.service_name.clone();
        let service = supported_logical_service(&request.service_name)
            .context("quick-connect Xiaomi request targets an unsupported service")?;
        println!(
            "快速密钥选择完成：入站选择器匹配已认证记录的本地索引={}，匹配对端索引={}。",
            initial.sync_info.device_key == stored.local_key_index(),
            initial.sync_info.device_key == stored.peer_key_index(),
        );

        let trusted = stores
            .trusted_peers
            .get(&certificate_peer_did)
            .context("quick-connect Xiaomi peer is absent from trusted-peer state")?;
        let peer = VerifiedXiaomiPeer {
            subject: trusted.subject()?,
            public_key: trusted.public_key_bytes()?,
        };
        Ok(Self {
            local_id: random_nonzero_u8(),
            peer_id: initial.peer_id(),
            logi_conn_id: initial.logical.logi_conn_id,
            local_key_index,
            peer_key_index,
            peer,
            keys: stored.into_keys(),
            fallback_keys: Vec::new(),
            service,
            connected: false,
            awaiting_response_ack: false,
            allow_auth_fallback: true,
            initial_networking_sent: false,
            pending_request: Some(request),
            quick_local_key_index: Some(local_key_index),
            peer_service,
            peer_display,
            peer_clipboard_routes: Vec::new(),
            client_clipboard_routes: Vec::new(),
            ignored_peer_routes: HashSet::new(),
            channel_server: None,
            channel_server_opened: false,
            sync_timeout: initial.sync_info.timeout,
            sync_trust_level: initial.sync_info.trust_level,
        })
    }

    pub(super) fn matches_route(&self, logical: &LogiConnFrame) -> bool {
        logical.logi_conn_id == self.logi_conn_id
            && logical.local_id == u32::from(self.peer_id)
            && logical.remote_id == u32::from(self.local_id)
    }

    pub(super) fn next_peer_route_local_id(&self) -> u8 {
        loop {
            let candidate = random_nonzero_u8();
            if candidate != self.local_id
                && self
                    .peer_clipboard_routes
                    .iter()
                    .all(|route| route.local_id != candidate)
                && self
                    .client_clipboard_routes
                    .iter()
                    .all(|route| route.local_id != candidate)
            {
                return candidate;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_peer_route_protocol(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        account_uid: &str,
        local_device_info: &TrustedDeviceInfoFrame,
        outbound_clipboards: &OutboundClipboardHistory,
        observation: &mut Observation,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
        peer_candidates: &[crate::continuity::auth::trusted_auth::TrustedPeerCredential],
    ) -> anyhow::Result<bool> {
        if self.matches_route(logical) {
            return Ok(false);
        }

        if let Some(index) = self
            .client_clipboard_routes
            .iter()
            .position(|route| route.matches_protocol_route(logical))
        {
            let keep = self.client_clipboard_routes[index].handle_protocol_frame(
                session,
                logical,
                account_uid,
                self.local_key_index,
                self.peer_key_index,
                identity,
                stores,
                &self.keys,
            );
            match keep {
                Ok(false) => {
                    self.client_clipboard_routes.remove(index);
                }
                Ok(true) => {}
                Err(error) => {
                    // A failed optional byte-fetch route must never tear down
                    // the authenticated MessageCenter text/service route.
                    self.client_clipboard_routes.remove(index);
                    emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(&error));
                }
            }
            return Ok(true);
        }

        let route = (logical.local_id, logical.logi_conn_id);
        if self.ignored_peer_routes.contains(&route) {
            observation.ignored_non_target_logical_frames = observation
                .ignored_non_target_logical_frames
                .saturating_add(1);
            return Ok(true);
        }
        if let Some(index) = self
            .peer_clipboard_routes
            .iter()
            .position(|route| route.matches_route(logical))
        {
            let keep = self.peer_clipboard_routes[index]
                .handle_protocol_frame(session, logical, local_device_info, outbound_clipboards, &self.keys)?;
            if !keep {
                self.peer_clipboard_routes.remove(index);
            }
            return Ok(true);
        }
        if peer_initial_sync_info(logical, Some(&self.keys)).is_none() {
            observation.ignored_non_target_logical_frames = observation
                .ignored_non_target_logical_frames
                .saturating_add(1);
            return Ok(true);
        }

        let local_id = self.next_peer_route_local_id();
        if let Some(route) = PeerClipboardRoute::accept_initial_sync(
            session,
            logical,
            account_uid,
            self.local_key_index,
            self.peer_key_index,
            local_id,
            local_device_info,
            outbound_clipboards,
            &self.keys,
            identity,
            peer_candidates,
        )? {
            let waiting = !route.is_connected();
            self.peer_clipboard_routes.push(route);
            if waiting {
                println!("已接受小米独立剪贴板逻辑通道，等待手机最终确认。");
            } else {
                println!("小米独立剪贴板逻辑通道已建立。");
            }
            return Ok(true);
        }

        self.ignored_peer_routes.insert(route);
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .map(|tg| tg.encode_to_vec())
            .unwrap_or_default();
        let peer_service = peer_initial_sync_info(logical, Some(&self.keys))
            .map(|s| s.service_name.clone())
            .unwrap_or_else(|| "pcmanager:miLyraShareTransfer".to_string());
        if let Ok(reciprocal) = encode_quick_reciprocal_sync_info(
            local_id,
            logical.local_id as u8,
            logical.logi_conn_id,
            account_uid,
            &peer_service,
            self.local_key_index,
            &local_credential,
            &self.keys,
            15000,
            16,
        ) {
            if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal) {
                let _ = session.send_message(&packet);
            }
        }

        let response = response_inner_frame(LogiConnResponseFrame {
            status: 0,
            private_data: Vec::new(),
            field3_enabled: true,
            tunnel_capacity: None,
            description: String::new(),
        });
        if let Ok(outer) = encode_protocol_miconnect_frame(
            local_id,
            logical.local_id as u8,
            logical.logi_conn_id,
            &response,
            Some(&self.keys),
        ) {
            if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                let _ = session.send_message(&packet);
            }
        }
        observation.ignored_non_target_logical_frames = observation
            .ignored_non_target_logical_frames
            .saturating_add(1);
        tracing::info!(service = %peer_service, "Acknowledged secondary logical service channel with reciprocal sync and status 0");
        Ok(true)
    }

    pub(super) fn validate_route(&self, logical: &LogiConnFrame) -> anyhow::Result<()> {
        if !self.matches_route(logical) {
            bail!("Xiaomi connected logical frame used an unexpected route");
        }
        Ok(())
    }

    pub(super) fn open_client_clipboard_route(
        &mut self,
        session: &mut XiaomiKcpSession,
        identity: &DeviceIdentity,
        target: ClipboardFetchTarget,
        stores: &IdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        for route in &mut self.client_clipboard_routes {
            if route.transfer_done.load(std::sync::atomic::Ordering::Acquire) {
                let _ = route.send_disconnect(session);
            }
        }
        self.client_clipboard_routes
            .retain(|route| !route.transfer_done.load(std::sync::atomic::Ordering::Acquire));
        let sequence_id = target.sequence_id();
        if self
            .client_clipboard_routes
            .iter()
            .any(|route| route.target.sequence_id() == sequence_id)
        {
            return Ok(());
        }
        if !claim_remote_clipboard_fetch(&self.peer.subject.did, sequence_id) {
            return Ok(());
        }
        if self.client_clipboard_routes.len() >= 8 {
            self.client_clipboard_routes.remove(0);
        }

        let data_dir = stores
            .paths
            .directory
            .parent()
            .context("Xiaomi state directory has no application data parent")?
            .to_path_buf();
        let route = ClientClipboardRoute::open(
            session,
            &identity.uid,
            self.next_peer_route_local_id(),
            self.peer_key_index,
            target,
            session.peer_addr()?.ip(),
            data_dir,
            self.peer.subject.did.clone(),
            self.peer_display.source_name(&self.peer),
            self.peer_display.source_type(&self.peer).to_owned(),
            identity,
            local_device_info,
            &self.keys,
        )?;
        if let ClipboardFetchTarget::File(ref advertisement) = route.target {
            let _ = emit_xiaomi_clipboard_file_start_event(
                advertisement.sequence_id,
                &advertisement.file_name,
                advertisement.mime_code.to_mime_str(),
                &route.source_device_id,
                &route.source_device_name,
                &route.source_device_type,
            );
            emit_xiaomi_service_diagnostic("clipboard_file_channel_opening");
        }
        self.client_clipboard_routes.push(route);
        Ok(())
    }

    pub(super) fn send_reciprocal_sync(
        &mut self,
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        let local_key_index = self
            .quick_local_key_index
            .context("Xiaomi logical route has no pending quick-connect key index")?;
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .context("Linux Xiaomi device info omitted its trusted-group credential")?
            .encode_to_vec();
        let reciprocal = encode_quick_reciprocal_sync_info(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            account_uid,
            &self.peer_service,
            local_key_index,
            &local_credential,
            &self.keys,
            self.sync_timeout,
            self.sync_trust_level,
        )?;
        capture_message("quick_reciprocal_sync", &reciprocal, 8_999);
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
        session
            .send_message(&packet)
            .context("send Xiaomi quick-connect reciprocal sync-info")?;
        self.quick_local_key_index = None;
        Ok(())
    }

    pub(super) fn accept_pending_request(
        &mut self,
        session: &mut XiaomiKcpSession,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        let request = self
            .pending_request
            .as_ref()
            .cloned()
            .context("Xiaomi logical route has no pending request")?;
        self.accept_request(session, request, local_device_info)
    }

    pub(super) fn accept_request(
        &mut self,
        session: &mut XiaomiKcpSession,
        request: LogiConnRequestFrame,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        if self.connected || self.awaiting_response_ack {
            bail!("Xiaomi logical route sent a duplicate connection request");
        }
        validate_message_center_request(&request)?;
        self.service = supported_logical_service(&request.service_name)
            .context("Xiaomi logical Request targets an unsupported service")?;
        if !request.private_data.is_empty()
            && self.service != SupportedLogicalService::MessageCenter
        {
            self.channel_server = crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_connection_private_data_for_service(
                &request.private_data,
                matches!(
                    self.service,
                    SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
                ),
            )
            .ok();
            self.channel_server_opened = false;
        }
        let response = response_inner_frame(LogiConnResponseFrame {
            status: 0,
            private_data: Vec::new(),
            field3_enabled: true,
            tunnel_capacity: None,
            description: String::new(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            &response,
            Some(&self.keys),
        )?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        session
            .send_message(&packet)
            .context("send Xiaomi logical connection response")?;
        self.awaiting_response_ack = request.further_confirm;
        self.connected = !request.further_confirm;
        if self.connected {
            println!("小米逻辑连接确认完成，应用数据通道已建立。");
        }
        if self.connected
            && self.service == SupportedLogicalService::MessageCenter
            && !env_flag("XIAOMI_INBOUND_DEFER_INITIAL_NETWORKING")
        {
            self.send_initial_networking(session, local_device_info)?;
        }
        // Defer `send_root_channel_open` to `handle_protocol_frame` / `handle_connected_payload`
        // where the shared `outbound_clipboards` is available so the socket worker is never
        // started with an empty `OutboundClipboardHistory::default()`.
        Ok(())
    }

    pub(super) fn send_root_channel_open(
        &mut self,
        session: &mut XiaomiKcpSession,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        if self.channel_server_opened {
            return Ok(());
        }
        let Some(server) = self.channel_server.as_ref() else {
            return Ok(());
        };
        let response = server.open_response()?;
        let connected = encode_connected_payload_v2(self.peer_id, &response, &self.keys)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)?;
        session.send_message(&packet)?;
        self.channel_server
            .as_mut()
            .expect("channel_server checked above")
            .start_socket_worker(outbound_clipboards.clone())?;
        self.channel_server_opened = true;
        Ok(())
    }

    pub(super) fn send_initial_networking(
        &mut self,
        session: &mut XiaomiKcpSession,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        if self.initial_networking_sent {
            return Ok(());
        }
        if let Ok(offline) = build_device_offline_notify(local_device_info) {
            let _ = self.send_connected_module(session, PayloadModule::Networking, &offline);
        }
        let device = build_device_info_sync(local_device_info.clone())?;
        self.send_connected_module(session, PayloadModule::Networking, &device)?;
        self.initial_networking_sent = true;
        Ok(())
    }

    pub(super) fn send_connected_module(
        &self,
        session: &mut XiaomiKcpSession,
        module: PayloadModule,
        body: &[u8],
    ) -> anyhow::Result<()> {
        if !self.connected {
            bail!("Xiaomi logical route is not connected");
        }
        let module_payload = encode_typed_module_payload(module, body)?;
        let connected =
            encode_connected_module_payload_v2(self.peer_id, &module_payload, &self.keys)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)?;
        session
            .send_message(&packet)
            .context("send Xiaomi connected application payload")
    }

    pub(super) fn send_clipboard_text(
        &self,
        session: &mut XiaomiKcpSession,
        command_seq: u64,
        text: &str,
        outbound_clipboards: &mut OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        if self.service != SupportedLogicalService::MessageCenter {
            bail!("Xiaomi root route is not the MessageCenter publication route");
        }
        let (_message_sequence, topic_sequence, topic_message) =
            outbound_clipboards.prepare_text_for_command(command_seq, text);
        let payload = topic_message.to_message_data()?;
        let sync_frame = build_universal_clipboard_sync_frame(topic_sequence, &payload)?;
        self.send_connected_module(session, PayloadModule::MessageCenter, &sync_frame)?;
        Ok(())
    }

    pub(super) fn send_clipboard_file(
        &self,
        session: &mut XiaomiKcpSession,
        command_seq: u64,
        path: &str,
        file_name: &str,
        mime_type: &str,
        outbound_clipboards: &mut OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        if self.service != SupportedLogicalService::MessageCenter {
            bail!("Xiaomi root route is not the MessageCenter publication route");
        }
        let mime_code = MimeCode::from_file_mime_or_default(mime_type);
        let data = std::fs::read(path).context("read Xiaomi clipboard file")?;
        if data.is_empty() || data.len() > 64 * 1024 * 1024 {
            bail!("Xiaomi clipboard file size is invalid");
        }
        let thumbnail = if mime_type.starts_with("image/") && data.len() <= 256 * 1024 {
            data.clone()
        } else {
            Vec::new()
        };
        let (_message_sequence, topic_sequence, topic_message) = outbound_clipboards
            .prepare_file_for_command(
                command_seq,
                mime_code,
                mime_type,
                file_name,
                data,
                thumbnail,
            )?;
        let payload = topic_message.to_message_data()?;
        let sync_frame = build_universal_clipboard_sync_frame(topic_sequence, &payload)?;
        self.send_connected_module(session, PayloadModule::MessageCenter, &sync_frame)?;
        Ok(())
    }


    pub(super) fn send_clipboard_files(
        &self,
        session: &mut XiaomiKcpSession,
        command_seq: u64,
        items: &[crate::continuity::session::ipc_bus::XiaomiClipboardFileItem],
        outbound_clipboards: &mut OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        if self.service != SupportedLogicalService::MessageCenter {
            bail!("Xiaomi root route is not the MessageCenter publication route");
        }
        if items.is_empty() {
            bail!("Xiaomi clipboard multi-file publication requires at least one file");
        }
        let mut prepared: Vec<(String, String, u8, Vec<u8>, Vec<u8>)> =
            Vec::with_capacity(items.len());
        let mut cumulative_thumb_bytes = 0usize;
        for item in items {
            let mime_code = MimeCode::from_file_mime_or_default(&item.mime_type);
            let data = std::fs::read(&item.path).context("read Xiaomi clipboard file")?;
            if data.is_empty() || data.len() > 64 * 1024 * 1024 {
                bail!("Xiaomi clipboard file size is invalid");
            }
            let thumbnail = if item.mime_type.starts_with("image/")
                && data.len() <= 256 * 1024
                && cumulative_thumb_bytes.saturating_add(data.len()) <= 768 * 1024
            {
                cumulative_thumb_bytes += data.len();
                data.clone()
            } else {
                Vec::new()
            };
            prepared.push((
                item.file_name.clone(),
                item.mime_type.clone(),
                mime_code as u8,
                data,
                thumbnail,
            ));
        }
        let (message_sequence, topic_sequence, topic_message) =
            outbound_clipboards.prepare_files_for_command(command_seq, prepared)?;
        let payload = topic_message.to_message_data()?;
        let sync_frame = build_universal_clipboard_sync_frame(topic_sequence, &payload)?;
        self.send_connected_module(session, PayloadModule::MessageCenter, &sync_frame)?;
        let _ = message_sequence;
        Ok(())
    }

    pub(super) fn handle_protocol_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        local_device_info: &TrustedDeviceInfoFrame,
        identity: &DeviceIdentity,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<Option<AuthHandshakeFrame>> {
        self.validate_route(&logical)?;
        let mut inner_result = decode_protocol_logical_frame(&logical, Some(&self.keys));
        if inner_result.is_err() && !self.fallback_keys.is_empty() {
            for (idx, candidate) in self.fallback_keys.iter().enumerate() {
                if let Ok(inner) = decode_protocol_logical_frame(&logical, Some(candidate)) {
                    tracing::debug!(fallback_key_index = idx, "Decoded logical protocol frame with fallback D2D key");
                    self.keys = candidate.clone();
                    inner_result = Ok(inner);
                    break;
                }
            }
        }
        let inner = inner_result?;
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(request)) => {
                self.accept_request(session, request, local_device_info)?;
                if self.connected && self.channel_server.is_some() {
                    self.send_root_channel_open(session, outbound_clipboards)?;
                }
                Ok(None)
            }
            Some(logi_conn_inner_frame::Frame::ResponseAck(ack)) => {
                if self.connected {
                    return Ok(None);
                }
                if !self.awaiting_response_ack {
                    bail!("Xiaomi logical route received an unsolicited response acknowledgement");
                }
                if ack.status != 0 {
                    bail!(
                        "phone rejected the Xiaomi logical connection acknowledgement (status={})",
                        ack.status
                    );
                }
                self.awaiting_response_ack = false;
                self.allow_auth_fallback = false;
                self.pending_request = None;
                self.connected = true;
                println!("小米逻辑连接确认完成，应用数据通道已建立。");
                if self.service == SupportedLogicalService::MessageCenter
                    && !env_flag("XIAOMI_INBOUND_DEFER_INITIAL_NETWORKING")
                {
                    self.send_initial_networking(session, local_device_info)?;
                }
                if self.channel_server.is_some() {
                    self.send_root_channel_open(session, outbound_clipboards)?;
                }
                Ok(None)
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(disconnect)) => {
                bail!(
                    "phone disconnected the Xiaomi logical connection (status={})",
                    disconnect.status
                )
            }
            Some(logi_conn_inner_frame::Frame::Response(_)) => {
                bail!("Xiaomi server route unexpectedly received a connection response")
            }
            Some(logi_conn_inner_frame::Frame::SyncInfo(_)) => {
                bail!("Xiaomi connected route unexpectedly received sync-info")
            }
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                if !self.allow_auth_fallback {
                    bail!("Xiaomi connected route unexpectedly resumed DeviceAuth");
                }
                println!("小米快速认证复用不可用，正在无缝回退到同账号设备认证。");
                Ok(Some(auth))
            }
            Some(logi_conn_inner_frame::Frame::ClientIntroduction(_))
            | Some(logi_conn_inner_frame::Frame::ClientIntroductionAck(_)) => Ok(None),
            None if inner.upgrade.is_some() => {
                let ack = crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
                    frame_type: 4,
                    server_available: None,
                    server_query: None,
                    client_introduction: None,
                    client_introduction_ack: Some(
                        crate::continuity::wire::netbus_frame::LogiConnClientIntroductionAckFrame {
                            device_id: identity.did.clone(),
                        },
                    ),
                };
                let ack_inner = crate::continuity::wire::netbus_frame::upgrade_inner_frame(ack);
                let outer = encode_protocol_miconnect_frame(
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    &ack_inner,
                    Some(&self.keys),
                )?;
                let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                session.send_message(&packet)?;
                self.awaiting_response_ack = false;
                self.allow_auth_fallback = false;
                self.pending_request = None;
                self.connected = true;
                if self.channel_server.is_some() {
                    self.send_root_channel_open(session, outbound_clipboards)?;
                }
                Ok(None)
            }
            None => bail!("Xiaomi connected route received an empty protocol frame"),
        }
    }

    pub(super) fn handle_connected_payload(
        &mut self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        bytes: &[u8],
        observation: &mut Observation,
        identity: &DeviceIdentity,
        stores: &mut IdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        if !self.connected {
            bail!("Xiaomi application payload arrived before logical connection acceptance");
        }
        if self.channel_server.is_some() && !self.channel_server_opened {
            self.send_root_channel_open(session, outbound_clipboards)?;
        }
        // The destination byte is outside D2D encryption. Dispatch reverse
        // routes before decrypting with the root keys because a full
        // DeviceAuth fallback gives that route its own key pair.
        if let Some(destination) = bytes.first().copied() {
            if let Some(index) = self
                .client_clipboard_routes
                .iter()
                .position(|route| route.local_id == destination)
            {
                if let Err(error) = self.client_clipboard_routes[index].handle_connected_payload(
                    trans_data_type,
                    bytes,
                    &self.keys,
                ) {
                    self.client_clipboard_routes.remove(index);
                    emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(&error));
                }
                return Ok(());
            }
        }
        let raw_destination = bytes.first().copied();
        let destination_route_keys = raw_destination.and_then(|dest| {
            self.peer_clipboard_routes
                .iter()
                .find(|route| route.local_id == dest && route.is_connected())
                .and_then(|route| route.derived_keys.as_ref())
        });
        let payload_keys = destination_route_keys.unwrap_or(&self.keys);
        let decode_with = |cand: &DirectionalD2dKeys| match trans_data_type {
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_connected_payload(bytes, cand),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                if raw_destination.is_some_and(|destination| {
                    self.peer_clipboard_routes
                        .iter()
                        .any(|route| route.local_id == destination && route.is_connected())
                }) || self.service != SupportedLogicalService::MessageCenter
                {
                    decode_connected_raw_payload_v2(bytes, cand)
                        .or_else(|_| decode_connected_payload_v2(bytes, cand))
                } else {
                    decode_connected_payload_v2(bytes, cand)
                        .or_else(|_| decode_connected_raw_payload_v2(bytes, cand))
                }
            }
            _ => Err(anyhow::anyhow!("unsupported Xiaomi connected payload transport type")),
        };
        let mut decoded = decode_with(payload_keys);
        if decoded.is_err() {
            for fb in &self.fallback_keys {
                if let Ok(res) = decode_with(fb) {
                    decoded = Ok(res);
                    break;
                }
            }
        }
        let (destination_local_id, plaintext) = decoded?;
        let is_root_route = destination_local_id == self.local_id;
        let connected_clipboard_route = self
            .peer_clipboard_routes
            .iter()
            .position(|route| route.local_id == destination_local_id && route.is_connected());
        if !is_root_route && connected_clipboard_route.is_none() {
            bail!("Xiaomi connected payload used an unexpected logical destination");
        }
        if !is_root_route {
            let route_idx = connected_clipboard_route.expect("clipboard route checked above");
            if let Ok(Some(new_server)) =
                crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_channel_protocol_request(
                    &plaintext,
                    false,
                )
            {
                let route = &mut self.peer_clipboard_routes[route_idx];
                if route
                    .channel_server
                    .as_ref()
                    .is_none_or(|existing| !existing.matches_socket_request(&new_server))
                {
                    route.channel_server = Some(new_server);
                }
                route.channel_server_opened = false;
                route.send_clipboard_channel_open(session, &self.keys, outbound_clipboards)?;
                return Ok(());
            }
            let (payload_to_handle, is_proxy_external_data) = if let Some(inner_pt) = self
                .peer_clipboard_routes[route_idx]
                .channel_server
                .as_ref()
                .and_then(|s| s.decode_external_data(&plaintext))
            {
                (inner_pt, true)
            } else {
                (plaintext, false)
            };
            if let Some(resp_packet) =
                crate::continuity::channel_rpc::handle_mishare_business_payload(
                    &payload_to_handle,
                )
            {
                let route = &self.peer_clipboard_routes[route_idx];
                if is_proxy_external_data {
                    if let Some(server) = route.channel_server.as_ref() {
                        if let Ok(packets) = server.encode_external_data_packets(&resp_packet) {
                            for pkt in packets {
                                route.send_connected_bytes(
                                    session,
                                    trans_data_type,
                                    &pkt,
                                    &self.keys,
                                )?;
                            }
                            return Ok(());
                        }
                    }
                }
                route.send_connected_bytes(session, trans_data_type, &resp_packet, &self.keys)?;
                return Ok(());
            }
            if matches!(
                self.peer_clipboard_routes[route_idx].service,
                SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase
            ) {
                let route_svc = self.peer_clipboard_routes[route_idx].service_name.clone();
                let peer_key = self.peer_display.source_name(&self.peer);
                let replies = crate::runtime::plugins::dispatch_plugin_payload(
                    &route_svc,
                    &peer_key,
                    &payload_to_handle,
                );
                let route = &self.peer_clipboard_routes[route_idx];
                for reply in replies {
                    if is_proxy_external_data {
                        if let Some(server) = route.channel_server.as_ref() {
                            if let Ok(packets) = server.encode_external_data_packets(&reply) {
                                for pkt in packets {
                                    route.send_connected_bytes(
                                        session,
                                        trans_data_type,
                                        &pkt,
                                        &self.keys,
                                    )?;
                                }
                                continue;
                            }
                        }
                    }
                    route.send_connected_bytes(session, trans_data_type, &reply, &self.keys)?;
                }
                return Ok(());
            }

            if let Some(response) = outbound_clipboards.handle_request(&payload_to_handle)? {
                let route = &self.peer_clipboard_routes[route_idx];
                if is_proxy_external_data {
                    if let Some(server) = route.channel_server.as_ref() {
                        if let Ok(packets) = server.encode_external_data_packets(&response) {
                            for pkt in packets {
                                route.send_connected_bytes(
                                    session,
                                    trans_data_type,
                                    &pkt,
                                    &self.keys,
                                )?;
                            }
                            return Ok(());
                        }
                    }
                }
                route.send_connected_bytes(session, trans_data_type, &response, &self.keys)?;
            }
            return Ok(());
        }
        let is_mishare_root = matches!(
            self.service,
            SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
        );
        if let Ok(Some(new_server)) =
            crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_channel_protocol_request(
                &plaintext,
                is_mishare_root,
            )
        {
            if self
                .channel_server
                .as_ref()
                .is_none_or(|existing| !existing.matches_socket_request(&new_server))
            {
                self.channel_server = Some(new_server);
            }
            self.channel_server_opened = false;
            self.send_root_channel_open(session, outbound_clipboards)?;
            return Ok(());
        }
        let (payload_to_handle, is_proxy_external_data) = if let Some(inner_pt) = self
            .channel_server
            .as_ref()
            .and_then(|s| s.decode_external_data(&plaintext))
        {
            (inner_pt, true)
        } else {
            (plaintext, false)
        };
        if matches!(
            self.service,
            SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase
        ) {
            let replies = crate::runtime::plugins::dispatch_plugin_payload(
                &self.peer_service,
                &self.peer.subject.did,
                &payload_to_handle,
            );
            for reply in replies {
                if is_proxy_external_data {
                    if let Some(server) = self.channel_server.as_ref() {
                        if let Ok(packets) = server.encode_external_data_packets(&reply) {
                            for pkt in packets {
                                let connected = match trans_data_type {
                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                                        encode_connected_payload(self.peer_id, &pkt, &self.keys)?
                                    }
                                    _ => encode_connected_payload_v2(self.peer_id, &pkt, &self.keys)?,
                                };
                                let packet = encode_trans_packet(trans_data_type, &connected)?;
                                session.send_message(&packet)?;
                            }
                            continue;
                        }
                    }
                }
                let connected = match trans_data_type {
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                        encode_connected_payload(self.peer_id, &reply, &self.keys)?
                    }
                    _ => encode_connected_payload_v2(self.peer_id, &reply, &self.keys)?,
                };
                let packet = encode_trans_packet(trans_data_type, &connected)?;
                session.send_message(&packet)?;
            }
            return Ok(());
        }
        if is_mishare_root {
            if let Some(resp_packet) =
                crate::continuity::channel_rpc::handle_mishare_business_payload(
                    &payload_to_handle,
                )
            {
                if is_proxy_external_data {
                    if let Some(server) = self.channel_server.as_ref() {
                        if let Ok(packets) = server.encode_external_data_packets(&resp_packet) {
                            for pkt in packets {
                                let connected = match trans_data_type {
                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                                        encode_connected_payload(self.peer_id, &pkt, &self.keys)?
                                    }
                                    _ => encode_connected_payload_v2(self.peer_id, &pkt, &self.keys)?,
                                };
                                let packet = encode_trans_packet(trans_data_type, &connected)?;
                                session.send_message(&packet)?;
                            }
                            return Ok(());
                        }
                    }
                }
                let connected = match trans_data_type {
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                        encode_connected_payload(self.peer_id, &resp_packet, &self.keys)?
                    }
                    _ => encode_connected_payload_v2(self.peer_id, &resp_packet, &self.keys)?,
                };
                let packet = encode_trans_packet(trans_data_type, &connected)?;
                session.send_message(&packet)?;
            }
            return Ok(());
        }
        if self.service == SupportedLogicalService::UniversalClipboard {
            if is_proxy_external_data {
                if let Some(response) = outbound_clipboards.handle_request(&payload_to_handle)? {
                    if let Some(server) = self.channel_server.as_ref() {
                        if let Ok(packets) = server.encode_external_data_packets(&response) {
                            for pkt in packets {
                                let connected = match trans_data_type {
                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                                        encode_connected_payload(self.peer_id, &pkt, &self.keys)?
                                    }
                                    _ => encode_connected_payload_v2(self.peer_id, &pkt, &self.keys)?,
                                };
                                let packet = encode_trans_packet(trans_data_type, &connected)?;
                                session.send_message(&packet)?;
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        let plaintext = payload_to_handle;
        let (module, body) = decode_typed_module_payload(&plaintext)?;
        match module {
            PayloadModule::Networking => {
                observation.networking_payload_messages =
                    observation.networking_payload_messages.saturating_add(1);
                if let Ok(exchange) = parse_device_info_exchange(body) {
                    if let Some(dir) = std::env::var_os("XIAOMI_INBOUND_CAPTURE_DEVICE_INFO") {
                        let kind = match exchange {
                            DeviceInfoExchange::Request { .. } => "request",
                            DeviceInfoExchange::Reply { .. } => "reply",
                        };
                        let _ = std::fs::write(
                            Path::new(&dir).join(format!("inbound_phone_device_info_{kind}.bin")),
                            body,
                        );
                    }
                    match exchange {
                        DeviceInfoExchange::Request { device } => {
                            if device.adv_key.len() == ADV_KEY_LEN {
                                if let Ok(key) = <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice()) {
                                    let _ = stores.adv_keys.record_authenticated_remote(&self.peer, key);
                                    if !observation.remote_adv_key_received {
                                        observation.remote_adv_key_received = true;
                                        emit_xiaomi_service_diagnostic("adv_key_received");
                                    }
                                }
                            }
                            self.peer_display.update_from_trusted(&device);
                            crate::continuity::session::ipc_bus::emit_xiaomi_service_device_metadata(
                                &self.peer.subject.did,
                                &device,
                            );
                            observation.remote_device_info_messages =
                                observation.remote_device_info_messages.saturating_add(1);
                            let reply =
                                build_device_info_reply(0, Some(local_device_info.clone()))?;
                            self.send_connected_module(session, PayloadModule::Networking, &reply)?;
                        }
                        DeviceInfoExchange::Reply { result, device } => {
                            if result != 0 {
                                bail!("Xiaomi device-info exchange was rejected with {result}");
                            }
                            if !observation.local_device_info_accepted {
                                observation.local_device_info_accepted = true;
                                emit_xiaomi_service_diagnostic("device_info_accepted");
                                if !observation.remote_adv_key_received {
                                    let adv_key = build_adv_key_sync();
                                    let _ = self.send_connected_module(session, PayloadModule::Networking, &adv_key);
                                }
                            }
                            if let Some(device) = device {
                                if device.adv_key.len() == ADV_KEY_LEN {
                                    if let Ok(key) = <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice()) {
                                        let _ = stores.adv_keys.record_authenticated_remote(&self.peer, key);
                                        if !observation.remote_adv_key_received {
                                            observation.remote_adv_key_received = true;
                                            emit_xiaomi_service_diagnostic("adv_key_received");
                                        }
                                    }
                                }
                                self.peer_display.update_from_trusted(&device);
                                crate::continuity::session::ipc_bus::emit_xiaomi_service_device_metadata(
                                    &self.peer.subject.did,
                                    &device,
                                );
                                observation.remote_device_info_messages =
                                    observation.remote_device_info_messages.saturating_add(1);
                            }
                        }
                    }
                } else if let Ok(exchange) = parse_adv_key_exchange(body) {
                    match exchange {
                        AdvKeyExchange::Request => {
                            let reply = build_adv_key_reply(0, Some(stores.adv_keys.local_key()))?;
                            self.send_connected_module(session, PayloadModule::Networking, &reply)?;
                            observation.adv_key_messages =
                                observation.adv_key_messages.saturating_add(1);
                        }
                        AdvKeyExchange::Reply { advertised_key } => {
                            stores
                                .adv_keys
                                .record_authenticated_remote(&self.peer, advertised_key)
                                .context("persist authenticated Xiaomi remote AdvKey")?;
                            observation.adv_key_messages =
                                observation.adv_key_messages.saturating_add(1);
                            if !observation.remote_adv_key_received {
                                observation.remote_adv_key_received = true;
                                emit_xiaomi_service_diagnostic("adv_key_received");
                            }
                        }
                        AdvKeyExchange::ReplyError { result } => {
                            bail!("Xiaomi AdvKey exchange was rejected with {result}");
                        }
                    }
                } else if let Ok(change) = crate::continuity::wire::sync_frame::parse_change_notify(body) {
                    match change {
                        crate::continuity::wire::sync_frame::ParsedChangeNotification::NameChange(new_name) => {
                            tracing::info!(new_name = %new_name, "Peer device name changed via ChangeNotify");
                            self.peer_display.update_name(&new_name, 5);
                        }
                        crate::continuity::wire::sync_frame::ParsedChangeNotification::ScreenState { is_on, is_locked } => {
                            tracing::info!(is_on, is_locked, "Peer screen state updated via ChangeNotify");
                        }
                        crate::continuity::wire::sync_frame::ParsedChangeNotification::ServiceInfo { service_name, is_online } => {
                            tracing::info!(%service_name, is_online, "Peer service online state changed via ChangeNotify");
                        }
                        crate::continuity::wire::sync_frame::ParsedChangeNotification::DeviceInfo(device) => {
                            if device.adv_key.len() == ADV_KEY_LEN {
                                if let Ok(key) = <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice()) {
                                    let _ = stores.adv_keys.record_authenticated_remote(&self.peer, key);
                                    if !observation.remote_adv_key_received {
                                        observation.remote_adv_key_received = true;
                                        emit_xiaomi_service_diagnostic("adv_key_received");
                                    }
                                }
                            }
                            observation.local_device_info_accepted = true;
                            self.peer_display.update_from_trusted(&device);
                            crate::continuity::session::ipc_bus::emit_xiaomi_service_device_metadata(
                                &self.peer.subject.did,
                                &device,
                            );
                        }
                        crate::continuity::wire::sync_frame::ParsedChangeNotification::Raw { .. } => {}
                    }
                } else {
                    observation.other_networking_payload_messages = observation
                        .other_networking_payload_messages
                        .saturating_add(1);
                }
            }
            PayloadModule::MessageCenter => {
                if let Ok(topic_data) =
                    crate::continuity::wire::sync_frame::parse_message_center_sync(body)
                {
                    if let Ok(records) =
                        crate::services::clipboard::message_center::decode_topic_records(
                            &topic_data,
                        )
                    {
                        let dst_ids: Vec<String> = self
                            .peer_display
                            .device_id
                            .iter()
                            .cloned()
                            .collect();
                        for rec in records {
                            if let crate::services::clipboard::message_center::TopicRecord::Dynamic(dyn_rec) = rec {
                                tracing::info!(
                                    topic = %dyn_rec.topic_name,
                                    seq = dyn_rec.sequence,
                                    utf8 = %String::from_utf8_lossy(&dyn_rec.extend_data),
                                    "Received dynamic MessageCenter topic record (inbound)"
                                );
                                let peer_id_str = dst_ids
                                    .first()
                                    .map(String::as_str)
                                    .unwrap_or(&self.peer.subject.did);
                                for reply in crate::runtime::plugins::dispatch_plugin_payload(
                                    &dyn_rec.topic_name,
                                    peer_id_str,
                                    &dyn_rec.extend_data,
                                ) {
                                    let out_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                        sequence: dyn_rec.sequence.wrapping_add(1) & 0x0f,
                                        topic_name: dyn_rec.topic_name.clone(),
                                        extend_data: reply,
                                    };
                                    if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                        &out_rec,
                                        &local_device_info.device_id,
                                        &dst_ids,
                                    ) {
                                        if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                            let _ = self.send_connected_module(
                                                session,
                                                PayloadModule::MessageCenter,
                                                &sync_out,
                                            );
                                        }
                                    }
                                }
                                if dyn_rec.topic_name == crate::services::notify_trans::TOPIC {
                                    if let Ok(entity) = crate::services::notify_trans::MessageEntity::decode(&dyn_rec.extend_data) {
                                        if entity.class_name == crate::services::notify_trans::constants::CLASS_KEY_CALLBACK {
                                            let mut follow_pkts = Vec::new();
                                            if let Some(sub_pkt) = crate::services::notify_trans::NotifyTransService::build_client_init_packets().into_iter().nth(1) {
                                                follow_pkts.push(sub_pkt);
                                            }
                                            for (idx, pkt) in follow_pkts.into_iter().enumerate() {
                                                let sub_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                                    sequence: dyn_rec.sequence.wrapping_add(2 + idx as u8) & 0x0f,
                                                    topic_name: crate::services::notify_trans::TOPIC.to_string(),
                                                    extend_data: pkt,
                                                };
                                                if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                                    &sub_rec,
                                                    &local_device_info.device_id,
                                                    &dst_ids,
                                                ) {
                                                    if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                                        let _ = self.send_connected_module(
                                                            session,
                                                            PayloadModule::MessageCenter,
                                                            &sync_out,
                                                        );
                                                    }
                                                }
                                            }
                                        } else if entity.class_name == crate::services::notify_trans::constants::CLASS_SUB_CALLBACK {
                                            let code = entity.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
                                            if code == 1 {
                                                crate::services::notify_trans::NotifyTransService::mark_device_type_migrated(peer_id_str);
                                                tracing::info!("Phone NotificationTrans subscription succeeded on inbound session (code=1)!");
                                                let query_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                                    sequence: dyn_rec.sequence.wrapping_add(1) & 0x0f,
                                                    topic_name: crate::services::notify_trans::TOPIC.to_string(),
                                                    extend_data: crate::services::notify_trans::NotifyTransService::build_client_query_packet(),
                                                };
                                                if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                                    &query_rec,
                                                    &local_device_info.device_id,
                                                    &dst_ids,
                                                ) {
                                                    if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                                        let _ = self.send_connected_module(
                                                            session,
                                                            PayloadModule::MessageCenter,
                                                            &sync_out,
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
                if let Some(file) = handle_message_center_payload(
                    body,
                    observation,
                    &self.peer,
                    &self.peer_display,
                )? {
                    if let Err(error) = self.open_client_clipboard_route(
                        session,
                        identity,
                        file,
                        stores,
                        local_device_info,
                    ) {
                        emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(
                            &error,
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn handle_message_center_payload(
    body: &[u8],
    observation: &mut Observation,
    peer: &VerifiedXiaomiPeer,
    peer_display: &PeerDisplayInfo,
) -> anyhow::Result<Option<ClipboardFetchTarget>> {
    observation.message_center_payload_messages = observation
        .message_center_payload_messages
        .saturating_add(1);
    // Capture every decrypted body (including successful publications) during
    // opt-in diagnostics. This lets a real Xiaomi 17 event be distinguished
    // from a routing/lifecycle failure without writing clipboard text to logs.
    capture_observed(observation, "message_center_body", body);
    match parse_universal_clipboard_sync_frame(body) {
        Ok(publication) => {
            observation.clipboard_messages = observation.clipboard_messages.saturating_add(1);
            let message = TopicMessage::from_message_data(&publication.payload)
                .context("decode Xiaomi universalClipboard message")?;
            if let Some(text) = message.get_text() {
                if service_mode() {
                    emit_service_clipboard_event(text, peer, peer_display)?;
                } else {
                    ClipboardMonitor::set_text(text)
                        .context("write Xiaomi clipboard text to Linux clipboard")?;
                }
                observation.clipboard_text_messages =
                    observation.clipboard_text_messages.saturating_add(1);
                println!("已接收小米设备剪贴板文本（UTF-8 {} 字节）。", text.len());
                return Ok(None);
            }
            if let Some((item_id, mime_code)) = message.needs_remote_text_fetch_item() {
                println!("已接收小米设备富文本/长文本剪贴板通知，正在建立通道拉取文本。");
                return Ok(Some(ClipboardFetchTarget::Text {
                    sequence_id: message.base.sequence_id,
                    item_id: item_id as i32,
                    mime_code,
                }));
            }
            if let Some(file) = message.get_file() {
                println!("已接收小米设备文件/图片剪贴板通知，正在建立字节传输通道。");
                return Ok(Some(ClipboardFetchTarget::File(file)));
            } else {
                emit_xiaomi_service_diagnostic("clipboard_mime_unsupported");
            }
        }
        Err(error) => {
            tracing::debug!("MessageCenter 载荷未匹配 universalClipboard: {error:#}");
        }
    }
    Ok(None)
}

pub(super) fn emit_service_clipboard_event(
    text: &str,
    peer: &VerifiedXiaomiPeer,
    peer_display: &PeerDisplayInfo,
) -> anyhow::Result<()> {
    let source_name = peer_display.source_name(peer);
    emit_xiaomi_clipboard_event(
        text,
        &peer.subject.did,
        &source_name,
        peer_display.source_type(peer),
    )
}
