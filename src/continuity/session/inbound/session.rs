//! 小米入站服务的逻辑会话状态机与快速认证切换。
use super::authentication::LogicalAuthSession;
use super::connected::ConnectedLogicalSession;
use super::identity::lock_identity_stores;
use super::identity::PeerDisplayInfo;
use super::identity::SharedIdentityStores;
use super::physical::Observation;
use super::protocol::InitialLogicalSync;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::netbus_frame::decode_miconnect_frame;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::session::bindings::SessionBindings;
use anyhow::bail;
use anyhow::Context;

/// 逻辑会话状态从 DeviceAuth 永久切换为已加密的 MessageCenter 连接路由。
/// 刻意不实现 `Debug`，因为两个变体均可能持有临时或持久化 D2D 密钥。
pub(super) enum InboundLogicalSession {
    Authenticating(LogicalAuthSession),
    Connected(ConnectedLogicalSession),
}

impl InboundLogicalSession {
    pub(super) fn from_initial_sync(
        private_data: &[u8],
        peer_did_candidates: &[String],
        peer_display: PeerDisplayInfo,
        identity: DeviceIdentity,
        stores: &SharedIdentityStores,
    ) -> anyhow::Result<Self> {
        let initial = InitialLogicalSync::decode(private_data, &identity, |name| {
            crate::continuity::netbus::service::supported_logical_service(name).is_some()
        })?;
        let mut stores = lock_identity_stores(stores)?;
        stores.reload_from_disk(&identity)?;
        use interconnect_core::sdk::protocol::session::server_auth::{prepare_inbound_authentication, PreparedInboundAuthentication};
        let preparation = prepare_inbound_authentication(
            initial, peer_did_candidates, peer_display, identity, &stores,
            super::protocol::decode_authenticated_request,
            |initial, resolved| {
                use crate::continuity::netbus::service::{supported_logical_service, SupportedLogicalService};
                let initial_name = &initial.sync_info.service_name;
                let requested_name = &resolved.request.service_name;
                let initial_kind = supported_logical_service(initial_name);
                let requested_kind = supported_logical_service(requested_name);
                let initial_bare = initial_name.rsplit(':').next();
                let requested_bare = requested_name.rsplit(':').next();
                // 注册的通用插件不能凭共同类别跨服务认证；特殊历史服务保留已明确的别名归类。
                anyhow::ensure!(
                    initial_kind == requested_kind
                        && (initial_kind != Some(SupportedLogicalService::Plugin) || initial_bare == requested_bare),
                    "快速请求的服务与认证引导不匹配"
                );
                Ok(())
            },
        )?;
        match preparation {
            PreparedInboundAuthentication::DeviceAuth(authentication) => Ok(Self::Authenticating(LogicalAuthSession::from_core(authentication))),
            PreparedInboundAuthentication::Quick(context) => Ok(Self::Connected(ConnectedLogicalSession::from_quick(context)?)),
        }
    }

    pub(super) fn activate_after_physical_response(
        &mut self,
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        match self {
            Self::Authenticating(auth) => auth.send_initial_flights(session, account_uid),
            Self::Connected(route) => {
                // 对等 SyncInfo 使手机能够装载复用的 D2D 上下文；其快速认证路径随后直接跳至 RemoteConfirm，
                // 并等待内嵌在原 SyncInfo 中 Request 的加密 Response。
                // KCP 保证消息有序，因此紧接在对等帧之后立即发送该待决 Response，而不必等待不会触发的 DeviceAuth 回退。
                route.send_reciprocal_sync(session, account_uid, local_device_info)?;
                route.accept_pending_request(session, local_device_info)?;
                println!("已发送快速连接应答并接受逻辑连接请求。");
                Ok(())
            }
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        matches!(self, Self::Connected(route) if route.connected)
    }

    pub(super) fn peer_identity(&self, endpoint: Option<std::net::SocketAddr>) -> Option<crate::continuity::netbus::peer::PeerIdentity> {
        let Self::Connected(route) = self else { return None; };
        crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
            route.peer_display.device_id.as_deref(), &route.peer.subject.did, endpoint,
        )
    }

    /// 通用插件通道与既有子路由共享握手；后续数据由邮箱直接复用该通道。
    pub(super) fn open_plugin_channel(
        &mut self,
        session: &mut XiaomiKcpSession,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        pending: crate::continuity::netbus::session_registry::PendingPluginChannel,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let Self::Connected(route) = self else { bail!("Xiaomi MessageCenter route is still authenticating"); };
        let stores = lock_identity_stores(stores)?;
        route.open_shared_channel_route(
            session, identity, &stores, local_device_info, Vec::new(), &pending.service_name, 0x10, bindings,
        )?;
        if let Some(subroute) = route.client_clipboard_routes.last_mut() {
            subroute.plugin_sender = Some(pending.sender);
        }
        Ok(())
    }

    /// 检查 peer-initiated 子路由是否需要从失败的 P2P 升级回落到 WLAN。
    pub(super) fn poll_failed_p2p_upgrades(
        &mut self,
        session: &mut XiaomiKcpSession,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        if let Self::Connected(route) = self {
            route.poll_failed_p2p_upgrades(session, bindings)?;
        }
        Ok(())
    }

    pub(super) fn send_topic_frames(
        &self,
        session: &mut XiaomiKcpSession,
        messages: Vec<Vec<u8>>,
    ) -> anyhow::Result<()> {
        for message in messages {
            self.send_topic_sync(session, &message)?;
        }
        Ok(())
    }

    /// 发布业务已编码的 MessageCenter 同步帧，不解释具体主题。
    pub(super) fn send_topic_sync(&self, session: &mut XiaomiKcpSession, body: &[u8]) -> anyhow::Result<()> {
        let Self::Connected(route) = self else { bail!("MessageCenter 主线路尚未开通"); };
        route.send_connected_module(session, crate::continuity::wire::logical_channel::PayloadModule::MessageCenter, body)
    }

    /// 能力变化仅重推设备信息，不触发离线通知，以免销毁现有业务通道。
    pub(super) fn republish_device_info(
        &self,
        session: &mut XiaomiKcpSession,
        info: &TrustedDeviceInfoFrame,
        invalidate_identity: bool,
    ) -> anyhow::Result<()> {
        if let Self::Connected(route) = self {
            if invalidate_identity {
                let offline = crate::continuity::wire::sync_frame::build_device_offline_notify(info)?;
                route.send_connected_module(session, crate::continuity::wire::logical_channel::PayloadModule::Networking, &offline)?;
            }
            let body = crate::continuity::wire::sync_frame::build_device_info_sync(info.clone())?;
            route.send_connected_module(session, crate::continuity::wire::logical_channel::PayloadModule::Networking, &body)?;
        }
        Ok(())
    }

    pub(super) fn open_service_route(
        &mut self,
        session: &mut XiaomiKcpSession,
        target_device_id: &str,
        service_name: &str,
        trust_level: u32,
        payload: Vec<u8>,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let Self::Connected(route) = self else {
            bail!("Xiaomi MessageCenter route is still authenticating");
        };
        let matches_target = target_device_id.is_empty()
            || route.peer.subject.did.eq_ignore_ascii_case(target_device_id)
            || route.peer_display.canonical_short_id(&route.peer).eq_ignore_ascii_case(target_device_id);
        if !matches_target {
            return Ok(());
        }
        anyhow::ensure!(bindings.dispatch.service_enabled(service_name), "逻辑服务已禁用");
        let peers = vec![target_device_id.to_string(), route.peer.subject.did.clone(), route.peer_display.device_id.clone().unwrap_or_default()];
        bindings.route_opening(service_name, &peers);
        let result = lock_identity_stores(stores).and_then(|stores_guard| route.open_shared_channel_route(
            session, identity, &stores_guard, local_device_info, payload,
            service_name, trust_level, bindings,
        ));
        if result.is_err() {
            bindings.route_open_failed(service_name, &peers);
        }
        result
    }

    /// 判断当前已认证入站会话是否匹配目标设备 ID（支持短 ID、完整十六进制与证书 DID）。
    pub(super) fn matches_target_device(&self, target_device_id: &str) -> bool {
        let Self::Connected(route) = self else {
            return false;
        };
        if target_device_id.trim().is_empty() {
            return true;
        }
        let target_canon =
            crate::continuity::netbus::peer::canonical_peer_key(target_device_id);
        let route_canon = route.peer_display.canonical_short_id(&route.peer);
        route.peer.subject.did.eq_ignore_ascii_case(target_device_id)
            || route_canon.eq_ignore_ascii_case(&target_canon)
            || route
                .peer_display
                .device_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(target_device_id))
    }

    /// 返回已认证对端证书 DID（供命令去重使用）。
    pub(super) fn peer_did(&self) -> Option<&str> {
        match self {
            Self::Connected(route) => Some(route.peer.subject.did.as_str()),
            Self::Authenticating(_) => None,
        }
    }

    /// 推进本物理连接上已注册业务的开通计划及超时清理。
    pub(super) fn poll_route_plans(
        &mut self,
        session: &mut XiaomiKcpSession,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let Self::Connected(route) = self else {
            return Ok(());
        };
        let stores_guard = lock_identity_stores(stores)?;
        route.poll_route_plans(session, identity, &stores_guard, local_device_info, bindings);
        Ok(())
    }

    pub(super) fn start_route_plan(
        &mut self,
        session: &mut XiaomiKcpSession,
        target_device_id: &str,
        plan_id: &str,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let Self::Connected(route) = self else {
            bail!("Xiaomi MessageCenter route is still authenticating");
        };
        let target_canon =
            crate::continuity::netbus::peer::canonical_peer_key(target_device_id);
        let dev_id = route.peer_display.canonical_short_id(&route.peer);
        let matches_target = target_device_id.trim().is_empty()
            || route.peer.subject.did.eq_ignore_ascii_case(target_device_id)
            || dev_id.eq_ignore_ascii_case(&target_canon)
            || route
                .peer_display
                .device_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(target_device_id));
        if !matches_target {
            return Ok(());
        }
        let peer_ip = session
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_default();
        let peer_name = route.peer_display.source_name(&route.peer);
        if !route.route_orchestrator.request_plan(plan_id, crate::continuity::session::route_orchestration::RoutePeerContext {
            local_device_id: &local_device_info.device_id,
            peer_id: &dev_id,
            peer_name: &peer_name,
            endpoint: &peer_ip,
        }) {
            return Ok(());
        }
        tracing::info!(%dev_id, %peer_ip, plan = %plan_id, "入站 KCP 会话启动业务开通计划");
        let stores_guard = lock_identity_stores(stores)?;
        route.poll_route_plans(session, identity, &stores_guard, local_device_info, bindings);
        Ok(())
    }

    pub(super) fn handle_logical_protocol(
        &mut self,
        session: &mut XiaomiKcpSession,
        payload: &[u8],
        observation: &mut Observation,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let outer = decode_miconnect_frame(payload).context("decode Xiaomi logical wrapper")?;
        let logical_frames = outer
            .frame_v0
            .context("Xiaomi logical wrapper is missing V0")?
            .logi_conn_frames;
        for logical in logical_frames {
            tracing::trace!(
                local_id = logical.local_id,
                remote_id = logical.remote_id,
                logi_conn_id = logical.logi_conn_id,
                encrypt = logical.encrypt,
                data_len = logical.data.len(),
                "handle_logical_protocol"
            );
            observation.logical_outer_frames = observation.logical_outer_frames.saturating_add(1);
            if logical.encrypt {
                observation.encrypted_logical_outer_frames =
                    observation.encrypted_logical_outer_frames.saturating_add(1);
            }

            if let Self::Connected(route) = self {
                let mut stores_guard = lock_identity_stores(stores)?;
                let peer_candidates = stores_guard
                    .trusted_peers
                    .credentials()
                    .cloned()
                    .collect::<Vec<_>>();
                if route.handle_peer_route_protocol(
                    session,
                    &logical,
                    &identity.uid,
                    local_device_info,
                    bindings,
                    observation,
                    identity,
                    &mut stores_guard,
                    &peer_candidates,
                )? {
                    continue;
                }
            }

            let transition = match self {
                Self::Authenticating(auth) => {
                    let mut stores = lock_identity_stores(stores)?;
                    auth.handle_frame(session, logical, identity, &mut stores, local_device_info)?
                }
                Self::Connected(route) => {
                    let fallback = route.handle_protocol_frame(
                        session,
                        logical,
                        local_device_info,
                        identity,
                        bindings,
                    )?;
                    if let Some(auth_frame) = fallback {
                        let mut auth = LogicalAuthSession::from_quick_fallback(
                            route,
                            auth_frame,
                            identity.clone(),
                        )?;
                        auth.send_initial_auth_response(session)?;
                        *self = Self::Authenticating(auth);
                    }
                    None
                }
            };
            if let Some(mut route) = transition {
                route.route_orchestrator = (bindings.route_orchestrator)();
                *self = Self::Connected(route);
            }
        }
        Ok(())
    }

    pub(super) fn handle_connected_payload(
        &mut self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        payload: &[u8],
        observation: &mut Observation,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        let Self::Connected(route) = self else {
            bail!("Xiaomi application payload arrived before logical authentication completed");
        };
        let mut stores = lock_identity_stores(stores)?;
        route.handle_connected_payload(
            session,
            trans_data_type,
            payload,
            observation,
            identity,
            &mut stores,
            local_device_info,
            bindings,
        )
    }
}
