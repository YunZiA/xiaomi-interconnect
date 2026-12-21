//! BLE 中心角色的同账号 MessageCenter 真正认证与单消费者通知循环。
//!
//! 不进入专用业务逻辑通道；物理连接及展示设备信息均不构成认证证据。

use super::{
    ble_auth::{decode_ble_payload_header, open_ble_payload_body},
    client_auth::ClientAuthSession,
    constants::HEARTBEAT_INTERVAL,
    identity::IdentityStores,
    quick_auth::{validate_expected_peer, OutboundQuick, QuickProgress},
    ble_topic::{dispatch_ble_module, BleModuleReply},
    protocol::unix_timestamp_ms,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    ble_proto::{BleSessionManager, GattClient, GattFrameReassembler},
    driver_api::{BleEndpoint, GattNotifications, StopToken},
    identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer},
    message_center::{TopicEnvelope, TopicRegistry, TopicRouteContext},
    netbus::peer::{PeerIdentity, ShortDeviceId},
    session::ble_business::{message_center_request, BlePhysicalBootstrap},
    domain::{channel::{AuthenticatedTrust, ChannelDirection, MediumKind}, metadata::PeerMetadata},
    transport::p2p::P2pPolicy,
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_connected_module_payload_v2,
            encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule},
        netbus_frame::{build_miconnect_physical_disconnect_response, build_miconnect_physical_keep_alive_request,
            build_miconnect_physical_keep_alive_response, decode_miconnect_frame, logi_conn_inner_frame::Frame, phys_conn_frame, LogiConnFrame,
            PhysConnKeepAliveRequestFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL},
        sync_frame::{build_device_info_sync, TrustedDeviceInfoFrame},
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use anyhow::{bail, ensure, Context, Result};
use std::{future::Future, time::{Duration, Instant}};
use tokio::sync::OwnedMutexGuard;

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(35);
const NETWORKING_INTERVAL: Duration = Duration::from_secs(60);
const RECEIVE_WAIT: Duration = Duration::from_millis(25);

/// 对能够让出执行权的驱动操作同时施加总时限及代次检查。
/// 原生平台若在操作中同步阻塞，仍需平台调用返回后才能完成释放。
async fn cancellable_step<T>(stop: &StopToken, timeout: Duration, operation: &'static str,
    future: impl Future<Output = Result<T>>) -> Result<T> {
    let deadline = Instant::now() + timeout;
    tokio::pin!(future);
    loop {
        stop.check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{operation}超时")));
        tokio::select! {
            biased;
            result = &mut future => return result,
            _ = tokio::time::sleep(remaining.min(Duration::from_millis(50))) => {}
        }
    }
}

struct BleTransport {
    client: GattClient,
    notifications: GattNotifications,
    assembler: GattFrameReassembler,
}

impl Drop for BleTransport {
    fn drop(&mut self) { self.client.invalidate_link(); }
}

impl BleTransport {
    async fn send(&self, packet: &[u8], stop: &StopToken, timeout: Duration) -> Result<()> {
        cancellable_step(stop, timeout, "BLE 写入", self.client.write_payload(packet)).await?;
        stop.check()
    }

    /// 单一通知接收器保留未完成的 ATT 分片，有限等待也不会丢弃重组状态。
    async fn receive(&mut self, wait: Duration, stop: &StopToken) -> Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + wait;
        loop {
            stop.check()?;
            ensure!(self.client.is_active(), "BLE 运行代次已结束");
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { return Ok(None); }
            match tokio::time::timeout(remaining.min(Duration::from_millis(100)), self.notifications.recv()).await {
                Ok(Some(fragment)) => {
                    if let Some(packet) = self.assembler.feed(&fragment) { return Ok(Some(packet)); }
                }
                Ok(None) => bail!("BLE 通知链路已关闭"),
                Err(_) => {}
            }
        }
    }
}

struct RouteMaterial {
    peer: VerifiedXiaomiPeer,
    keys: DirectionalD2dKeys,
    ids: (u8, u8, u32),
    key_indices: (u32, u32),
}

/// 已完成证书或可信 D2D 认证、并得到加密 MessageCenter 接受应答的中心角色连接。
/// 在整个连接期间独占端点锁、链路及通知消费权，释放或停止即撤销该物理连接。
pub struct AuthenticatedBle {
    transport: BleTransport,
    route: RouteMaterial,
    // 先释放物理资源，再释放设备锁，避免下一次连接与旧原生链路清理发生竞态。
    _endpoint_guard: OwnedMutexGuard<()>,
    stop: StopToken,
    next_heartbeat: Instant,
    next_networking: Instant,
    last_activity: Instant,
    pending_adv_key: Option<[u8; 32]>,
}

impl AuthenticatedBle {
    pub fn peer(&self) -> &VerifiedXiaomiPeer { &self.route.peer }
    pub fn peer_identity(&self) -> Option<PeerIdentity> { PeerIdentity::from_authenticated(None, &self.route.peer.subject.did, None) }
    pub fn route_ids(&self) -> (u8, u8, u32) { self.route.ids }
    pub fn key_indices(&self) -> (u32, u32) { self.route.key_indices }
    pub fn is_active(&self) -> bool { !self.stop.is_stopped() && self.transport.client.is_active() }

    // 仅供同代次 Engine 认证存储消费，不通过宿主设备元数据暴露密钥。
    pub(crate) fn take_authenticated_adv_key(&mut self) -> Option<[u8; 32]> {
        self.pending_adv_key.take()
    }

    /// 每轮消费同一 GATT 连接的通知、注册 Topic 回复、主动发布及保活。
    /// 业务回调不会直接获得链路，外部运行代次或信任检查失败后立即结束线路。
    pub async fn poll_with_topics(&mut self, local_info: &TrustedDeviceInfoFrame, topics: &TopicRegistry,
        publications: Vec<crate::sdk::ClaimedDelivery<TopicEnvelope>>, active: impl Fn() -> bool) -> Result<Option<PeerMetadata>> {
        let bound_stop = self.stop.clone();
        let stop = &bound_stop;
        stop.check()?;
        ensure!(active() && self.is_active(), "BLE 已认证线路失效");
        ensure!(self.last_activity.elapsed() < IDLE_TIMEOUT, "BLE 认证线路空闲超时");
        let now = Instant::now();
        if now >= self.next_heartbeat {
            let request = build_miconnect_physical_keep_alive_request(PhysConnKeepAliveRequestFrame {
                timestamp_ms: unix_timestamp_ms()?, heartbeat_flags: 0, reference_timestamp_ms: 0, field4_unknown: 0,
            })?;
            self.transport.send(&encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &request)?, stop, IO_TIMEOUT).await?;
            self.next_heartbeat = now + HEARTBEAT_INTERVAL;
        }
        if now >= self.next_networking {
            ensure!(active(), "BLE 已认证线路失效");
            self.send_module(PayloadModule::Networking, &build_device_info_sync(local_info.clone())?, stop).await?;
            self.next_networking = now + NETWORKING_INTERVAL;
        }
        let peer = self.peer_identity().context("BLE 已认证身份缺少路由键")?;
        for publication in publications {
            if !active() || !topics.is_enabled(&publication.payload().key) { continue; }
            let connection = &*self;
            let peer = &peer;
            publication.submit_async(|publication| async move {
                connection.send_topic(&publication, peer, local_info, stop).await
            }).await?;
        }
        let Some(packet) = self.transport.receive(RECEIVE_WAIT, stop).await? else { return Ok(None); };
        ensure!(active(), "BLE 已认证线路失效");
        let packet = decode_trans_packet(&packet)?;
        let mut metadata = None;
        match packet.data_type {
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                let frame = decode_miconnect_frame(packet.payload)?;
                if let Some(physical) = frame.frame_v0.and_then(|frame| frame.phys_conn_frame).and_then(|physical| physical.frame) {
                    match physical {
                        phys_conn_frame::Frame::KeepAliveRequest(request) => {
                            let reply = build_miconnect_physical_keep_alive_response(&request, unix_timestamp_ms()?)?;
                            self.transport.send(&encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &reply)?, stop, IO_TIMEOUT).await?;
                            self.last_activity = Instant::now();
                        }
                        phys_conn_frame::Frame::KeepAliveResponse(_) => self.last_activity = Instant::now(),
                        phys_conn_frame::Frame::DisconnectRequest(request) => {
                            let reply = build_miconnect_physical_disconnect_response(&request)?;
                            let _ = self.transport.send(&encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &reply)?, stop, IO_TIMEOUT).await;
                            bail!("BLE 对端关闭物理连接");
                        }
                        phys_conn_frame::Frame::DisconnectResponse(_) => bail!("BLE 对端关闭物理连接"),
                        _ => {}
                    }
                }
            }
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                for logical in decode_miconnect_frame(packet.payload)?.frame_v0.context("缺少 BLE 逻辑线路外层")?.logi_conn_frames {
                    if logical.logi_conn_id != self.route.ids.2 { continue; }
                    check_route_ids(&logical, self.route.ids)?;
                    let inner = decode_protocol_logical_frame(&logical, Some(&self.route.keys))?;
                    if matches!(inner.frame, Some(Frame::Disconnect(_))) { bail!("BLE 对端关闭 MessageCenter 线路"); }
                }
            }
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                let result = self.decode_payload(packet.data_type, packet.payload);
                match result {
                    Ok(Some(clear)) => {
                        self.last_activity = Instant::now();
                        let route = TopicRouteContext { peer: peer.clone(), medium: MediumKind::Ble,
                            direction: ChannelDirection::Outbound, trust: AuthenticatedTrust::SameAccount, channel_id: self.route.ids.2 };
                        match dispatch_ble_module(&route, local_info, &clear, topics, false, &active) {
                            Ok(outcome) => {
                                metadata = outcome.metadata.as_ref().map(|frame| PeerMetadata::from_device_info(self.route.peer.subject.device_type, frame));
                                if let Some(key) = outcome.adv_key.filter(|_| active()) {
                                    self.pending_adv_key = Some(key);
                                }
                                for reply in outcome.replies {
                                    ensure!(active(), "BLE 已认证线路失效");
                                    match reply {
                                        BleModuleReply::Networking(body) => self.send_module(PayloadModule::Networking, &body, stop).await?,
                                        BleModuleReply::Topic(reply) if topics.is_enabled(&reply.payload().key) => {
                                            let endpoint = &self;
                                            let peer = &peer;
                                            reply.submit_async(|envelope| async move {
                                                endpoint.send_topic(&envelope, peer, local_info, stop).await
                                            }).await?
                                        },
                                        BleModuleReply::Topic(_) => {}
                                    }
                                }
                            }
                            Err(error) => tracing::debug!(%error, "BLE 已认证主题载荷未处理"),
                        }
                    }
                    Ok(None) => {}
                    Err(error) => tracing::debug!(%error, "BLE 载荷未通过线路认证"),
                }
            }
            _ => {}
        }
        Ok(if active() { metadata } else { None })
    }

    fn decode_payload(&self, data_type: u8, bytes: &[u8]) -> Result<Option<Vec<u8>>> {
        let (destination, encrypted, body) = decode_ble_payload_header(data_type, bytes)?;
        if destination != self.route.ids.0 { return Ok(None); }
        Ok(Some(open_ble_payload_body(encrypted, body, &self.route.keys)?))
    }

    async fn send_module(&self, module: PayloadModule, body: &[u8], stop: &StopToken) -> Result<()> {
        let payload = encode_typed_module_payload(module, body)?;
        let connected = encode_connected_module_payload_v2(self.route.ids.1, &payload, &self.route.keys)?;
        self.transport.send(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)?, stop, IO_TIMEOUT).await
    }

    async fn send_topic(&self, envelope: &TopicEnvelope, peer: &PeerIdentity, local_info: &TrustedDeviceInfoFrame, stop: &StopToken) -> Result<()> {
        self.send_module(PayloadModule::MessageCenter, &envelope.encode_sync(&local_info.device_id, &[peer.short_id.to_string()])?, stop).await
    }
}

/// 通过驱动签发的端点连接并完成真实 MessageCenter 认证。指定预期身份时，快连和证书回退均绑定
/// 对端证书的短 ID 及已知完整 DID；未指定身份时必须执行完整证书认证，不从物理端点推断信任。
#[allow(clippy::too_many_arguments)]
pub async fn connect_authenticated_ble(manager: &BleSessionManager, endpoint: BleEndpoint, identity: &DeviceIdentity,
    local_info: &TrustedDeviceInfoFrame, stores: &mut IdentityStores, p2p: &P2pPolicy, stop: &StopToken,
    expected: Option<ShortDeviceId>, timeout: Duration) -> Result<AuthenticatedBle> {
    connect_authenticated_ble_tracked(manager, endpoint, identity, local_info, stores, p2p, stop, expected, timeout, &|| {}).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_authenticated_ble_tracked(manager: &BleSessionManager, endpoint: BleEndpoint, identity: &DeviceIdentity,
    local_info: &TrustedDeviceInfoFrame, stores: &mut IdentityStores, p2p: &P2pPolicy, stop: &StopToken,
    expected: Option<ShortDeviceId>, timeout: Duration, authenticating: &impl Fn()) -> Result<AuthenticatedBle> {
    stop.check()?;
    ensure!(local_info.origin_account_id.is_empty() || local_info.origin_account_id == identity.uid, "本机 BLE 属性与证书账号不一致");
    ensure!(!timeout.is_zero(), std::io::Error::new(std::io::ErrorKind::TimedOut, "BLE 认证超时"));
    let deadline = Instant::now() + timeout;
    let guard = cancellable_step(stop, timeout, "BLE 设备序列锁等待", manager.acquire_endpoint(&endpoint)).await?;
    stop.check()?;
    stores.reload_from_disk(identity)?;
    let (quick, expected_did) = OutboundQuick::select(expected, stores)?;
    let connected = if quick.is_some() {
        let quick_deadline = deadline.min(Instant::now() + Duration::from_secs(8));
        match connect_attempt(manager, endpoint.clone(), identity, local_info, stores, p2p, stop,
            quick, expected, expected_did.as_deref(), quick_deadline, authenticating).await {
            Ok(connected) => connected,
            Err(error) => {
                stop.check()?;
                if crate::ble_proto::is_gatt_peer_disconnected(&error) { return Err(error); }
                ensure!(manager.is_active(), "BLE 运行代次已结束");
                tracing::warn!(%error, "BLE 快连未完成，重新建立物理链路执行证书认证");
                connect_attempt(manager, endpoint, identity, local_info, stores, p2p, stop,
                    None, expected, expected_did.as_deref(), deadline, authenticating).await?
            }
        }
    } else {
        connect_attempt(manager, endpoint, identity, local_info, stores, p2p, stop,
            None, expected, expected_did.as_deref(), deadline, authenticating).await?
    };
    stop.check()?;
    let now = Instant::now();
    Ok(AuthenticatedBle { transport: connected.0, route: connected.1, _endpoint_guard: guard, stop: stop.clone(),
        next_heartbeat: now + HEARTBEAT_INTERVAL, next_networking: now, last_activity: now, pending_adv_key: None })
}

#[allow(clippy::too_many_arguments)]
async fn connect_attempt(manager: &BleSessionManager, endpoint: BleEndpoint, identity: &DeviceIdentity,
    local_info: &TrustedDeviceInfoFrame, stores: &mut IdentityStores, p2p: &P2pPolicy, stop: &StopToken,
    mut quick: Option<OutboundQuick>, expected: Option<ShortDeviceId>, expected_did: Option<&str>, deadline: Instant,
    authenticating: &impl Fn(),
) -> Result<(BleTransport, RouteMaterial)> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    stop.check()?;
    ensure!(!remaining().is_zero(), std::io::Error::new(std::io::ErrorKind::TimedOut, "BLE 认证超时"));
    let admitted = || !stop.is_stopped();
    let client = cancellable_step(stop, remaining(), "BLE 物理连接", manager.connect_endpoint(endpoint, &admitted)).await?;
    authenticating();
    let notifications = match cancellable_step(stop, remaining(), "BLE 通知订阅", client.subscribe_notifications()).await {
        Ok(stream) => stream,
        Err(error) => { client.invalidate_link(); return Err(error); }
    };
    let mut transport = BleTransport { client, notifications, assembler: GattFrameReassembler::new() };
    let mut auth = ClientAuthSession::new(identity, None)?;
    let request = message_center_request(false);
    let initial = match &quick {
        Some(candidate) => {
            let Some(Frame::Request(request)) = request.frame.clone() else { unreachable!("MessageCenter 请求构造") };
            candidate.initial(&auth, identity, request)?
        }
        None => auth.initial_private_data(&identity.uid)?,
    };
    let local_short_id = ShortDeviceId::from_cert_did(&identity.did).context("本机证书缺少短 ID")?;
    let bootstrap = BlePhysicalBootstrap::new(local_short_id.to_string(), &local_info.device_name, Some(&identity.uid),
        initial, false, p2p.wifi_capabilities(Some(false)));
    transport.send(&bootstrap.sync_packet()?, stop, remaining()).await?;
    let mut physical_confirmed = false;
    loop {
        ensure!(!remaining().is_zero(), std::io::Error::new(std::io::ErrorKind::TimedOut, "BLE 认证超时"));
        let packet = transport.receive(remaining(), stop).await?.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "BLE 认证超时"))?;
        let packet = decode_trans_packet(&packet)?;
        let frames = match packet.data_type {
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                let frame = decode_miconnect_frame(packet.payload)?.frame_v0.context("缺少 BLE 物理同步外层")?;
                let physical = frame.phys_conn_frame.and_then(|physical| physical.frame).context("缺少 BLE 物理同步应答")?;
                match physical {
                    phys_conn_frame::Frame::SyncDeviceInfoResponse(response) => {
                        ensure!(!physical_confirmed && response.result_code == 0 && response.local_medium_type == 2,
                            "BLE 物理同步应答不符合协商介质");
                        ensure!(response.device_info.is_some(), "BLE 物理同步应答缺少设备属性");
                        physical_confirmed = true;
                        if response.conn_private_data.is_empty() { frame.logi_conn_frames }
                        else { decode_miconnect_frame(&response.conn_private_data)?.frame_v0.context("缺少 BLE 逻辑引导")?.logi_conn_frames }
                    }
                    phys_conn_frame::Frame::DisconnectRequest(_) | phys_conn_frame::Frame::DisconnectResponse(_) => {
                        return Err(crate::ble_proto::GattPeerDisconnected.into());
                    }
                    _ => continue,
                }
            }
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                ensure!(physical_confirmed, "BLE 物理同步确认前收到逻辑认证");
                decode_miconnect_frame(packet.payload)?.frame_v0.context("缺少 BLE 逻辑认证外层")?.logi_conn_frames
            }
            // 即使原始 GATT 已连接，也绝不将协商完成前的业务载荷交给 Handler。
            _ => bail!("BLE 认证完成前收到业务载荷"),
        };
        let mut ready = None;
        for logical in frames {
            if let Some(candidate) = quick.as_mut() {
                match candidate.handle(&auth, &logical, &identity.uid)? {
                    QuickProgress::AwaitingResponse => {}
                    QuickProgress::Rejected {
                        peer_id,
                        embedded_auth,
                    } => {
                        quick = None;
                        auth.peer_id = Some(peer_id);
                        let first = auth.handshake.start()?;
                        auth.client_auth_payloads = auth.client_auth_payloads.saturating_add(1);
                        transport.send(&auth.encode_auth_payload(&first)?, stop, remaining()).await?;
                        if let Some(auth_frame) = embedded_auth {
                            let mut outgoing = Vec::new();
                            auth.handle_auth_with_sender(auth_frame, &mut |packet| {
                                outgoing.push(packet.to_vec());
                                Ok(())
                            })?;
                            for packet in outgoing {
                                transport.send(&packet, stop, remaining()).await?;
                            }
                        }
                    }
                    QuickProgress::Connected(peer_id) => {
                        let candidate = quick.take().expect("快速认证候选已校验");
                        validate_expected_peer(&candidate.peer, expected, expected_did)?;
                        stores.validate_current_d2d(identity, &candidate.peer, candidate.key.local_key_index(), candidate.key.peer_key_index(), candidate.key.keys())?;
                        ready = Some(RouteMaterial { peer: candidate.peer, keys: candidate.key.keys().clone(),
                            ids: (auth.local_id, peer_id, auth.logi_conn_id), key_indices: (candidate.key.local_key_index(), candidate.key.peer_key_index()) });
                    }
                }
            } else if !auth.is_complete() {
                ensure!(ready.is_none(), "BLE 快速认证应答后存在额外逻辑帧");
                let mut outgoing = Vec::new();
                auth.handle_logical_with_sender(logical, &identity.uid, |packet| { outgoing.push(packet.to_vec()); Ok(()) })?;
                for packet in outgoing { transport.send(&packet, stop, remaining()).await?; }
                if auth.is_complete() {
                    validate_expected_peer(auth.handshake.peer().context("BLE 证书认证未提供对端")?, expected, expected_did)?;
                    let outer = encode_protocol_miconnect_frame(auth.local_id, auth.peer_id.context("缺少 BLE 对端路由 ID")?,
                        auth.logi_conn_id, &request, auth.keys.as_ref())?;
                    transport.send(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?, stop, remaining()).await?;
                }
            } else {
                ensure!(ready.is_none(), "BLE 逻辑接受应答重复");
                let ids = (auth.local_id, auth.peer_id.context("缺少 BLE 对端路由 ID")?, auth.logi_conn_id);
                check_route_ids(&logical, ids)?;
                ensure!(logical.encrypt, "BLE MessageCenter 应答必须加密");
                let keys = auth.keys.as_ref().context("缺少 BLE 认证密钥")?;
                let inner = decode_protocol_logical_frame(&logical, Some(keys))?;
                ensure!(inner.upgrade.is_none() && matches!(inner.frame, Some(Frame::Response(response)) if response.status == 0),
                    "BLE MessageCenter 逻辑请求被拒绝");
                let peer = auth.handshake.peer().cloned().context("BLE 证书认证未提供对端")?;
                let peer_key_index = auth.peer_key_index.context("BLE 证书认证未提供密钥索引")?;
                stores.record_device_auth(identity, &peer, auth.local_key_index, peer_key_index,
                    auth.shared_session_key.context("BLE 证书认证未提供会话密钥")?)?;
                ready = Some(RouteMaterial { peer, keys: keys.clone(), ids, key_indices: (auth.local_key_index, peer_key_index) });
            }
        }
        if let Some(route) = ready {
            stop.check()?;
            ensure!(transport.client.is_active(), "BLE 已认证线路失效");
            return Ok((transport, route));
        }
    }
}

fn check_route_ids(logical: &LogiConnFrame, ids: (u8, u8, u32)) -> Result<()> {
    ensure!(logical.remote_id == u32::from(ids.0) && logical.local_id == u32::from(ids.1)
        && logical.logi_conn_id == ids.2, "BLE 逻辑路由 ID 不匹配");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stopped_generation_interrupts_pending_cooperative_gatt_step() {
        let stop = StopToken::default();
        let child = stop.clone();
        let started = Instant::now();
        let _cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            child.request_stop();
        });
        let result = cancellable_step::<()>(&stop, Duration::from_secs(8), "测试等待", std::future::pending()).await;
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
