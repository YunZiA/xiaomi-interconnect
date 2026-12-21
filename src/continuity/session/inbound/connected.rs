//! 小米入站服务的已连接逻辑会话与子路由分发处理。
use super::cli::env_flag;
use super::diagnostics::capture_message;
use super::diagnostics::capture_observed;
use super::identity::IdentityStores;
use super::identity::PeerDisplayInfo;
use super::physical::Observation;
use super::protocol::peer_initial_sync_info;
use super::protocol::random_nonzero_u8;
use super::protocol::supported_logical_service;
use super::protocol::validate_message_center_request;
use super::protocol::SupportedLogicalService;
use super::routes::encode_quick_reciprocal_sync_info;
use super::routes::ClientClipboardRoute;
use super::routes::ClipboardFetchTarget;
use super::routes::PeerClipboardRoute;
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
use crate::continuity::channel_rpc::ClipboardTopicAction;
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
use crate::continuity::wire::trans_packet::encode_trans_packet;
use crate::continuity::wire::logical_channel::decode_typed_module_payload;
use crate::continuity::wire::logical_channel::encode_typed_module_payload;
use crate::continuity::wire::logical_channel::PayloadModule;
use crate::continuity::channel_rpc::clipboard_file_receive_diagnostic_code;
use crate::continuity::session::bindings::SessionBindings;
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
    /// 当手机在同一物理会话上额外打开已认证业务路由时，需再次使用可复用的本地 D2D 密钥索引。
    pub(super) local_key_index: u32,
    /// 不同 HyperOS 版本在二级 SyncInfo 中可能选用持久化 D2D 密钥记录的本端或对端半区。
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
    /// 仅在回复手机主动发起的 D2D 快速建连期间存在。
    pub(super) quick_local_key_index: Option<u32>,
    /// 在对等 sync-info 中回显的服务名称。
    pub(super) peer_service: String,
    pub(super) peer_display: PeerDisplayInfo,
    /// 较新的 HyperOS 会将 `universalClipboard` 作为第二条逻辑业务路由打开，
    /// 而非仅发布在根 MessageCenter 路由上；这些子路由共享当前物理会话的已认证密钥。
    pub(super) peer_clipboard_routes: Vec<PeerClipboardRoute>,
    /// 文件公告到达手机发起的 MessageCenter 会话，因此反向字节拉取路由也必须驻留于同一 KCP 会话上。
    pub(super) client_clipboard_routes: Vec<ClientClipboardRoute>,
    /// 本物理会话的注册业务开通计划。
    pub(super) route_orchestrator:
        Box<dyn crate::continuity::session::route_orchestration::RouteOrchestrator>,
    /// 其他小米服务可能在同一物理 KCP 会话上复用独立逻辑连接；这里刻意不接受这些路由，同时不终止自身的 MessageCenter 路由。
    pub(super) ignored_peer_routes: HashSet<(u32, u32)>,
    pub(super) channel_server:
        Option<crate::continuity::channel_rpc::ChannelRpcServer>,
    pub(super) channel_server_opened: bool,
    pub(super) sync_timeout: u32,
    pub(super) sync_trust_level: u32,
}
impl ConnectedLogicalSession {
    pub(super) fn from_quick(
        context: interconnect_core::sdk::protocol::session::server_auth::QuickAuthenticatedContext,
    ) -> anyhow::Result<Self> {
        let authenticated = context.authentication;
        let service = supported_logical_service(&authenticated.peer_service)
            .context("quick-connect Xiaomi request targets an unsupported service")?;

        Ok(Self {
            local_id: authenticated.local_id,
            peer_id: authenticated.peer_id,
            logi_conn_id: authenticated.logi_conn_id,
            local_key_index: authenticated.local_key_index,
            peer_key_index: authenticated.peer_key_index,
            peer: authenticated.peer,
            keys: authenticated.keys,
            fallback_keys: authenticated.fallback_keys,
            service,
            connected: false,
            awaiting_response_ack: false,
            allow_auth_fallback: true,
            initial_networking_sent: false,
            pending_request: authenticated.pending_request,
            quick_local_key_index: Some(authenticated.local_key_index),
            peer_service: authenticated.peer_service,
            peer_display: authenticated.peer_display,
            peer_clipboard_routes: Vec::new(),
            client_clipboard_routes: Vec::new(),
            route_orchestrator: Box::new(()),
            ignored_peer_routes: HashSet::new(),
            channel_server: None,
            channel_server_opened: false,
            sync_timeout: context.sync_timeout,
            sync_trust_level: context.sync_trust_level,
        })
    }

    pub(super) fn matches_route(&self, logical: &LogiConnFrame) -> bool {
        use crate::continuity::netbus::routes::{matches_logical_route, LogicalRouteMatch};
        matches_logical_route(logical, self.local_id, Some(self.peer_id), self.logi_conn_id, LogicalRouteMatch::Connected)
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
        bindings: &SessionBindings,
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
            let prev_phase = self.client_clipboard_routes[index].phase;
            let svc = self.client_clipboard_routes[index].service_name.clone();
            let trust_level = self.client_clipboard_routes[index].trust_level;
            let source_dev_id = self.client_clipboard_routes[index].source_device_id.clone();
            let keep = self.client_clipboard_routes[index].handle_protocol_frame(
                session,
                logical,
                account_uid,
                self.local_key_index,
                self.peer_key_index,
                identity,
                stores,
                &self.keys,
                bindings,
            );
            match keep {
                Ok(false) => {
                    let removed = self.client_clipboard_routes.remove(index);
                    bindings.route_open_failed(&svc, &[source_dev_id.clone()]);
                    if prev_phase
                        != crate::continuity::netbus::routes::ClientRoutePhase::ChannelOpenConsumed
                        && self.route_orchestrator.manages_service(
                            &svc,
                        )
                    {
                        self.route_orchestrator.on_route_failed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                            removed.last_reject_status,
                            &removed.last_disconnect_reason,
                        );
                    }
                }
                Ok(true) => {
                    if self.client_clipboard_routes[index].phase
                        == crate::continuity::netbus::routes::ClientRoutePhase::AwaitingChannelOpen
                        && prev_phase
                            != crate::continuity::netbus::routes::ClientRoutePhase::AwaitingChannelOpen
                    {
                        self.route_orchestrator.on_route_confirmed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                        );
                    }
                }
                Err(error) => {
                    // 子路由失败绝不能撕毁已认证的根 MessageCenter 长连接。
                    tracing::warn!(
                        %svc,
                        dev_id = %source_dev_id,
                        ?error,
                        "入站会话子路由处理逻辑协议帧失败"
                    );
                    let removed = self.client_clipboard_routes.remove(index);
                    bindings.route_open_failed(&svc, &[source_dev_id.clone()]);
                    if prev_phase
                        != crate::continuity::netbus::routes::ClientRoutePhase::ChannelOpenConsumed
                        && self.route_orchestrator.manages_service(
                            &svc,
                        )
                    {
                        let reason = if removed.last_disconnect_reason.is_empty() {
                            error.to_string()
                        } else {
                            removed.last_disconnect_reason.clone()
                        };
                        self.route_orchestrator.on_route_failed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                            removed.last_reject_status,
                            &reason,
                        );
                    } else if !self.route_orchestrator.manages_service(&svc) {
                        bindings.events.emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(&error));
                    }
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
                .handle_protocol_frame(session, logical, local_device_info, bindings, &self.keys)?;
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
        let business_peer = crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
            self.peer_display.device_id.as_deref(), &self.peer.subject.did, session.peer_addr().ok(),
        );
        if let Some(route) = PeerClipboardRoute::accept_initial_sync(
            session,
            logical,
            account_uid,
            self.local_key_index,
            self.peer_key_index,
            local_id,
            local_device_info,
            bindings,
            &self.keys,
            identity,
            peer_candidates,
            business_peer,
            crate::continuity::session::confirmation_liveness::verified_same_account(&self.peer.subject, account_uid).map(str::to_owned),
            stores.paths.directory.parent()
                .context("Xiaomi state directory has no application data parent")?
                .to_path_buf(),
        )? {
            let waiting = !route.is_connected();
            const MAX_PEER_ROUTES: usize = 16;
            let now = std::time::Instant::now();
            self.peer_clipboard_routes
                .retain(|existing| !existing.is_stale_unopened(now));
            while self.peer_clipboard_routes.len() >= MAX_PEER_ROUTES {
                let evict_idx = self
                    .peer_clipboard_routes
                    .iter()
                    .position(|existing| existing.service != SupportedLogicalService::MessageCenter)
                    .unwrap_or(0);
                self.peer_clipboard_routes.remove(evict_idx);
            }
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

    /// 定期取回 P2P 建链失败的剪贴板服务端，并在现有 WLAN 路由上开放。
    pub(super) fn poll_failed_p2p_upgrades(
        &mut self,
        session: &mut XiaomiKcpSession,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        for route in &mut self.peer_clipboard_routes {
            route.poll_failed_p2p_upgrade(session, &self.keys, bindings)?;
        }
        Ok(())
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
        bindings: &SessionBindings,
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
        if !bindings.events.claim_remote_clipboard_fetch(&self.peer.subject.did, sequence_id) {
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
            let _ = bindings.events.emit_xiaomi_clipboard_file_start_event(
                advertisement.sequence_id,
                &advertisement.file_name,
                &advertisement.mime_type,
                &route.source_device_id,
                &route.source_device_name,
                &route.source_device_type,
            );
            bindings.events.emit_xiaomi_service_diagnostic("clipboard_file_channel_opening");
        }
        self.client_clipboard_routes.push(route);
        Ok(())
    }

    pub(super) fn open_shared_channel_route(
        &mut self,
        session: &mut XiaomiKcpSession,
        identity: &DeviceIdentity,
        stores: &IdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        payload: Vec<u8>,
        service_name: &str,
        trust_level: u32,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let mut idx = 0;
        while idx < self.client_clipboard_routes.len() {
            let should_remove = self.client_clipboard_routes[idx]
                .transfer_done
                .load(std::sync::atomic::Ordering::Acquire)
                || (self.route_orchestrator.manages_service(
                    service_name,
                ) && self.client_clipboard_routes[idx].service_name == service_name);
            if should_remove {
                let mut old = self.client_clipboard_routes.remove(idx);
                let _ = old.send_disconnect(session);
            } else {
                idx += 1;
            }
        }
        while self.client_clipboard_routes.len() >= 8 {
            let mut evicted = self.client_clipboard_routes.remove(0);
            let _ = evicted.send_disconnect(session);
        }
        let data_dir = stores
            .paths
            .directory
            .parent()
            .context("Xiaomi state directory has no application data parent")?
            .to_path_buf();
        let peer_ip = session.peer_addr()?.ip();
        let canonical_peer_id = self.peer_display.canonical_short_id(&self.peer);
        bindings.dispatch.observe_endpoint(&canonical_peer_id, &peer_ip.to_string());
        let route = ClientClipboardRoute::open_shared_channel(
            session,
            &identity.uid,
            self.next_peer_route_local_id(),
            self.peer_key_index,
            peer_ip,
            data_dir,
            canonical_peer_id,
            self.peer_display.source_name(&self.peer),
            self.peer_display.source_type(&self.peer).to_owned(),
            identity,
            local_device_info,
            &self.keys,
            payload,
            service_name,
            trust_level,
        )?;
        self.client_clipboard_routes.push(route);
        Ok(())
    }

    /// 清理已完成或握手超时的子路由，消费业务编排器已到期的通用开通动作。
    pub(super) fn poll_route_plans(
        &mut self,
        session: &mut XiaomiKcpSession,
        identity: &DeviceIdentity,
        stores: &IdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
    ) {
        let mut idx = 0;
        while idx < self.client_clipboard_routes.len() {
            let done = self.client_clipboard_routes[idx]
                .transfer_done
                .load(std::sync::atomic::Ordering::Acquire);
            let timed_out = self.client_clipboard_routes[idx].phase
                != crate::continuity::netbus::routes::ClientRoutePhase::ChannelOpenConsumed
                && self.client_clipboard_routes[idx].opened_at.elapsed()
                    >= crate::continuity::session::route_orchestration::PENDING_SUBROUTE_HANDSHAKE_TIMEOUT;
            if done || timed_out {
                let mut removed = self.client_clipboard_routes.remove(idx);
                let _ = removed.send_disconnect(session);
                if timed_out {
                    tracing::warn!(
                        svc = %removed.service_name,
                        dev_id = %removed.source_device_id,
                        phase = ?removed.phase,
                        "入站会话子路由握手超时，已清理"
                    );
                    if self.route_orchestrator.manages_service(
                        &removed.service_name,
                    ) {
                        self.route_orchestrator.on_route_failed(
                            &removed.service_name,
                            &removed.source_device_id,
                            removed.trust_level,
                            None,
                            "handshake timeout",
                        );
                    }
                }
            } else {
                idx += 1;
            }
        }

        for action in self
            .route_orchestrator
            .take_due_actions(std::time::Instant::now())
        {
            let dev_id = action.device_id;
            let svc_name = action.service_name.as_str();
            let trust_level = action.trust_level;
            tracing::info!(
                dev_id = %dev_id,
                svc = %svc_name,
                trust_level,
                "入站 KCP 会话发起业务计划子路由打开"
            );
            if let Err(err) = self.open_shared_channel_route(
                session,
                identity,
                stores,
                local_device_info,
                action.initial_payload,
                svc_name,
                trust_level,
                bindings,
            ) {
                tracing::warn!(dev_id = %dev_id, svc = %svc_name, ?err, "入站 KCP 会话打开业务计划子路由失败");
                self.route_orchestrator.on_route_failed(
                    svc_name,
                    &dev_id,
                    trust_level,
                    None,
                    &err.to_string(),
                );
            }
        }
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
            self.channel_server = crate::continuity::channel_rpc::ChannelRpcServer::from_connection_private_data_for_service(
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
        // 将 `send_root_channel_open` 延迟到可访问共享 `bindings` 的 `handle_protocol_frame` / `handle_connected_payload` 中执行，
        // 避免工作线程以空的 `SessionBindings::default()` 启动。
        Ok(())
    }

    pub(super) fn send_root_channel_open(
        &mut self,
        session: &mut XiaomiKcpSession,
        bindings: &SessionBindings,
        account_uid: &str,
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
        let business = crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
            self.peer_display.device_id.as_deref(), &self.peer.subject.did, session.peer_addr().ok(),
        ).map(|peer| crate::continuity::channel_rpc::ChannelBusinessContext {
            peer, service_name: self.peer_service.clone(),
            authenticated_account: crate::continuity::session::confirmation_liveness::verified_same_account(&self.peer.subject, account_uid).unwrap_or_default().into(),
            stop: bindings.p2p.stop.clone(),
            medium: interconnect_core::sdk::MediumKind::Wlan,
        });
        self.channel_server
            .as_mut()
            .expect("channel_server checked above")
            .start_socket_worker_for(bindings.socket_worker.clone(), business)?;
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

    pub(super) fn handle_protocol_frame(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        local_device_info: &TrustedDeviceInfoFrame,
        identity: &DeviceIdentity,
        bindings: &SessionBindings,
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
                    self.send_root_channel_open(session, bindings, &identity.uid)?;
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
                    self.send_root_channel_open(session, bindings, &identity.uid)?;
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
                    self.send_root_channel_open(session, bindings, &identity.uid)?;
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
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        if !self.connected {
            bail!("Xiaomi application payload arrived before logical connection acceptance");
        }
        if self.channel_server.is_some() && !self.channel_server_opened {
            self.send_root_channel_open(session, bindings, &identity.uid)?;
        }
        // 目标字节位于 D2D 加密外层；由于完整的 DeviceAuth 回退会为反向路由分配独立密钥对，
        // 必须在用根密钥解密前优先分派反向路由。
        if let Some(destination) = bytes.first().copied() {
            if let Some(index) = self
                .client_clipboard_routes
                .iter()
                .position(|route| route.local_id == destination)
            {
                let svc = self.client_clipboard_routes[index].service_name.clone();
                let source_dev_id = self.client_clipboard_routes[index].source_device_id.clone();
                let trust_level = self.client_clipboard_routes[index].trust_level;
                if let Err(error) = self.client_clipboard_routes[index].handle_connected_payload(
                    trans_data_type,
                    bytes,
                    &self.keys,
                    bindings,
                ) {
                    tracing::warn!(%svc, dev_id = %source_dev_id, ?error, "入站子路由处理数据载荷失败");
                    self.client_clipboard_routes.remove(index);
                    if self.route_orchestrator.manages_service(&svc) {
                        self.route_orchestrator.on_route_failed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                            None,
                            &error.to_string(),
                        );
                    } else {
                        bindings.events.emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(&error));
                    }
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
            let is_mishare = matches!(
                self.peer_clipboard_routes[route_idx].service,
                SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
            );
            if let Ok(Some(new_server)) =
                crate::continuity::channel_rpc::ChannelRpcServer::from_channel_protocol_request(
                    &plaintext,
                    is_mishare,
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
                route.send_clipboard_channel_open(session, &self.keys, bindings)?;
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
            let inline_registered = bindings.inline_business.contains(&self.peer_clipboard_routes[route_idx].service_name);
            let reply = {
                let route = &self.peer_clipboard_routes[route_idx];
                let account = route.business_account.as_deref().filter(|account| *account == identity.uid);
                bindings.inline_business.dispatch(
                    crate::continuity::session::inline_business::InlineRouteContext {
                        service_name: &route.service_name,
                        peer: route.business_peer.as_ref(),
                        authenticated_account: account,
                        channel_id: route.logi_conn_id,
                        medium: interconnect_core::sdk::MediumKind::Wlan,
                    },
                    &payload_to_handle,
                    || crate::continuity::session::confirmation_liveness::route_alive(
                            session, route.derived_keys.as_ref().unwrap_or(&self.keys),
                            route.local_id, route.logi_conn_id, &bindings.p2p.stop,
                    ),
                )
            };
            if let Some(resp_packet) = reply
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
            if inline_registered {
                return Ok(());
            }
            if matches!(
                self.peer_clipboard_routes[route_idx].service,
                SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase
            ) {
                let route_svc = self.peer_clipboard_routes[route_idx].service_name.clone();
                let peer_key = self.peer_display.canonical_short_id(&self.peer);
                if let Ok(addr) = session.peer_addr() {
                bindings.dispatch.observe_endpoint(&peer_key, &addr.ip().to_string());
                }
                let replies = bindings.dispatch.dispatch(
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

            return Ok(());
        }
        let is_mishare_root = matches!(
            self.service,
            SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
        );
        if let Ok(Some(new_server)) =
            crate::continuity::channel_rpc::ChannelRpcServer::from_channel_protocol_request(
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
            self.send_root_channel_open(session, bindings, &identity.uid)?;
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
        ) && !bindings.inline_business.contains(&self.peer_service) {
            let replies = bindings.dispatch.dispatch(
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
        if bindings.inline_business.contains(&self.peer_service) {
            // 根剪贴板历史线路只接受已解密代理数据；旧入站子路由保留其直接载荷兼容。
            let proxy_only = self.service == SupportedLogicalService::UniversalClipboard;
            if proxy_only && !is_proxy_external_data {
                return Ok(());
            }
            let account = crate::continuity::session::confirmation_liveness::verified_same_account(&self.peer.subject, &identity.uid);
            let peer = crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                self.peer_display.device_id.as_deref(), &self.peer.subject.did, session.peer_addr().ok(),
            );
            if let Some(resp_packet) =
                bindings.inline_business.dispatch(
                    crate::continuity::session::inline_business::InlineRouteContext {
                        service_name: &self.peer_service,
                        peer: peer.as_ref(),
                        authenticated_account: account,
                        channel_id: self.logi_conn_id,
                        medium: interconnect_core::sdk::MediumKind::Wlan,
                    },
                    &payload_to_handle,
                    || crate::continuity::session::confirmation_liveness::route_alive(
                        session, &self.keys, self.local_id, self.logi_conn_id, &bindings.p2p.stop,
                    ),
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
                if proxy_only {
                    return Ok(());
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
                                        bindings.events.emit_xiaomi_service_diagnostic("adv_key_received");
                                    }
                                }
                            }
                            self.peer_display.update_from_trusted(&device);
                            bindings.events.emit_xiaomi_service_device_metadata(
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
                                bindings.events.emit_xiaomi_service_diagnostic("device_info_accepted");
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
                                            bindings.events.emit_xiaomi_service_diagnostic("adv_key_received");
                                        }
                                    }
                                }
                                self.peer_display.update_from_trusted(&device);
                                bindings.events.emit_xiaomi_service_device_metadata(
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
                                bindings.events.emit_xiaomi_service_diagnostic("adv_key_received");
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
                        crate::continuity::wire::sync_frame::ParsedChangeNotification::ScreenState { state } => {
                            tracing::info!(screen_state = state, "Peer screen state updated via ChangeNotify");
                            bindings.events.emit_xiaomi_service_screen_state(
                                self.peer_display.device_id.as_deref().unwrap_or(&self.peer.subject.did),
                                state,
                            );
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
                                        bindings.events.emit_xiaomi_service_diagnostic("adv_key_received");
                                    }
                                }
                            }
                            observation.local_device_info_accepted = true;
                            self.peer_display.update_from_trusted(&device);
                            bindings.events.emit_xiaomi_service_device_metadata(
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
                use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind, TopicRouteContext};
                use interconnect_core::sdk::topic::{decode_compatible_topic_sync_records, TopicRecord};
                // 旧 WLAN 线路保留已验证的 plaintext-v2 兼容行为；调用点必须来自已经开通的证书认证主线路。
                let peer = crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                    self.peer_display.device_id.as_deref(), &self.peer.subject.did, session.peer_addr().ok(),
                );
                let route = peer.map(|peer| TopicRouteContext { peer, medium: MediumKind::Wlan, direction: ChannelDirection::Inbound,
                        trust: if self.peer.subject.matches_account(&identity.uid) { AuthenticatedTrust::SameAccount } else { AuthenticatedTrust::D2d },
                        channel_id: self.logi_conn_id });
                let active = || self.connected && bindings.sessions.is_active() && bindings.p2p.stop.check().is_ok();
                if let (Some(route), Ok(records)) = (route.as_ref(), decode_compatible_topic_sync_records(body)) {
                    let dst_ids = vec![route.peer.short_id.to_string()];
                    for record in records {
                        if let TopicRecord::Dynamic(record) = record {
                            let replies = bindings.dispatch_named_topic(route, record, active);
                            match replies {
                                Ok(replies) => for reply in replies {
                                    if let Ok(sync_out) = reply.encode_sync(&local_device_info.device_id, &dst_ids) {
                                        let _ = self.send_connected_module(session, PayloadModule::MessageCenter, &sync_out);
                                    }
                                },
                                Err(error) => tracing::debug!(%error, "MessageCenter 命名主题未处理"),
                            }
                        }
                    }
                }
                if let Some(file) = handle_message_center_payload(
                    body,
                    observation,
                    &self.peer,
                    &self.peer_display,
                    bindings,
                    route.as_ref(),
                    &active,
                )? {
                    if let Err(error) = self.open_client_clipboard_route(
                        session,
                        identity,
                        file,
                        stores,
                        local_device_info,
                        bindings,
                    ) {
                        bindings.events.emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(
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
    bindings: &SessionBindings,
    route: Option<&interconnect_core::sdk::TopicRouteContext>,
    active: &dyn Fn() -> bool,
) -> anyhow::Result<Option<ClipboardFetchTarget>> {
    observation.message_center_payload_messages = observation
        .message_center_payload_messages
        .saturating_add(1);
    // 仅启用线路诊断时记录解密正文，区分正文解析和线路生命周期问题，常规日志不记录剪贴板文本。
    capture_observed(observation, "message_center_body", body);
    let Some(route) = route else { return Ok(None); };
    match bindings.clipboard.dispatch_topic(&bindings.topics, route, body, active) {
        Ok(Some(action)) => {
            observation.clipboard_messages = observation.clipboard_messages.saturating_add(1);
            match action {
                ClipboardTopicAction::InlineText { text, .. } => {
                    // 宿主通过事件写入系统剪贴板，会话不直接访问宿主能力。
                    emit_service_clipboard_event(&text, peer, peer_display, bindings)?;
                    observation.clipboard_text_messages = observation.clipboard_text_messages.saturating_add(1);
                    tracing::info!("已接收小米设备剪贴板文本（UTF-8 {} 字节）。", text.len());
                }
                ClipboardTopicAction::Fetch(target) => {
                    return Ok(Some(target));
                }
                ClipboardTopicAction::Unsupported { .. } => {
                    bindings.events.emit_xiaomi_service_diagnostic("clipboard_mime_unsupported");
                }
            }
        }
        Ok(None) => {}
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
    bindings: &SessionBindings,
) -> anyhow::Result<()> {
    bindings.events.mark_wlan_clipboard_delivery();
    let source_name = peer_display.source_name(peer);
    bindings.events.emit_xiaomi_clipboard_event(
        text,
        &peer.subject.did,
        &source_name,
        peer_display.source_type(peer),
    )
}
