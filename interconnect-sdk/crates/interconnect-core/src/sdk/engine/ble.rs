//! 原生 Engine 的 BLE 角色与已认证 MessageCenter 数据路由。
//!
//! 角色资源归 BleRoles 所有，只有本代次的工作线程消费重组后的 GATT 报文。

use super::{authenticated::AuthenticatedGeneration, EngineInner, HostSnapshot};
use crate::{
    ble_proto::{build_fcc0_service_data_for_type, continuity_gatt_services, BleSessionManager, XiaomiAdvPayloadBuilder},
    driver_api::{BleStatus, GattServiceConfig, InboundGattPacket, StopToken},
    message_center::{TopicEnvelope, TopicRouteContext},
    netbus::{peer::PeerIdentity, session_registry::{SessionHandle, SessionRegistration}},
    sdk::{AuthenticatedTrust, ChannelDirection, EngineEvent, MediumKind, PeerMetadata},
    session::{ble_auth::{AuthorizedRoute, GattAuthSession}, ble_topic::{dispatch_ble_module, BleModuleReply}},
    util::lock_policy::lock_required,
    wire::{
        logical_channel::{encode_connected_module_payload_v2, encode_typed_module_payload, PayloadModule},
        netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        sync_frame::TrustedDeviceInfoFrame,
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{ensure, Context, Result};
use std::{collections::{HashMap, HashSet}, sync::Arc, time::{Duration, Instant}};
use tokio::sync::mpsc;

mod central;

#[cfg(test)]
mod tests;

pub(super) struct BlePrepared {
    pub(super) observer: Option<(Arc<BleSessionManager>, mpsc::Receiver<crate::driver_api::BleScanObservation>)>,
    pub(super) inbound: Option<mpsc::Receiver<InboundGattPacket>>,
    pub(super) usable: bool,
}

fn wait_start_role<T>(stop: &StopToken, operation: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    crate::util::async_rt::block_on_borrowed(async {
        tokio::select! {
            biased;
            _ = stop.cancelled() => Err(crate::driver_api::StopRequested.into()),
            result = operation => result,
        }
    })
}

fn advertisement(snapshot: &HostSnapshot, a2_payload: &[u8]) -> Result<XiaomiAdvPayloadBuilder> {
    let local = &snapshot.local_device;
    let device_type = u8::try_from(local.device_type).context("BLE 设备类型超出线路宽度")?;
    let short_id = local.local_ble_short_id.to_bytes();
    let mut builder = XiaomiAdvPayloadBuilder::new(device_type, short_id).with_device_name(&local.device_name);
    if let Some(account) = snapshot.account.as_ref() {
        builder = builder.with_uid_hash(account.account_hash).with_fcc0_service_data(
            build_fcc0_service_data_for_type(device_type, short_id, account.account_hash, &local.device_name, a2_payload),
        );
    }
    Ok(builder)
}

struct RegisteredRoute {
    identity: PeerIdentity,
    route: AuthorizedRoute,
    registration: SessionRegistration,
}

impl EngineInner {
    /// 缺少单个可选角色不会阻止 WLAN；若驱动角色启动失败，发布实际状态而非伪造能力。
    pub(super) fn prepare_ble(&self, generation: u64, snapshot: &HostSnapshot, stop: &StopToken) -> Result<Option<BlePrepared>> {
        stop.check()?;
        let fixed_driver = self.drivers.ble.clone();
        let factory = self.ble_extensions.driver_factory();
        if fixed_driver.is_none() && factory.is_none() { return Ok(None); }
        crate::util::async_rt::block_on(self.ble.begin(generation).stop());
        stop.check()?;
        self.ble_extensions.begin(generation, snapshot.identity_revision);
        let driver = match fixed_driver {
            Some(driver) => driver,
            None => {
                let factory = factory.expect("已检查 BLE 驱动工厂");
                match wait_start_role(stop, factory.open()) {
                    Ok(driver) => driver,
                    Err(error) => {
                        stop.check()?;
                        let status = BleStatus::Unsupported { reason: error.to_string() };
                        self.ble.set_failure(generation, status.clone());
                        self.events.publish(EngineEvent::DriverStatusChanged { status });
                        return Ok(None);
                    }
                }
            }
        };
        stop.check()?;
        let capabilities = driver.capabilities();
        let Some(manager) = self.ble.install_driver(generation, driver.clone()) else { return Ok(None); };
        let mut observer = None;
        let mut inbound = None;
        let mut failed = Vec::new();
        let mut usable = capabilities.connect;
        if capabilities.observe {
            let (tx, rx) = mpsc::channel(64);
            let roles = self.ble.clone();
            match wait_start_role(stop, roles.observe(generation, tx)) {
                Ok(()) => { observer = Some((manager, rx)); usable = true; }
                Err(error) => failed.push(format!("扫描：{error:#}")),
            }
            stop.check()?;
        }
        if capabilities.serve {
            let (tx, rx) = mpsc::channel(32);
            let mut services = continuity_gatt_services(tx);
            services.extend(self.ble_extensions.peripheral_services());
            let config = GattServiceConfig { services };
            let roles = self.ble.clone();
            let result = config.validate().and_then(|()| wait_start_role(stop, roles.peripheral(generation, config)));
            match result {
                Ok(()) => { inbound = Some(rx); usable = true; }
                Err(error) => failed.push(format!("外设：{error:#}")),
            }
            stop.check()?;
        }
        if capabilities.advertise_manufacturer {
            let roles = self.ble.clone();
            let result = advertisement(snapshot, &[]).and_then(|builder| {
                wait_start_role(stop, roles.advertise(generation, &builder))
            });
            match result { Ok(()) => usable = true, Err(error) => failed.push(format!("广播：{error:#}")) }
            stop.check()?;
            // 即使驱动只有广播角色，工作线程仍负责宿主快照变更后刷新广播。
            if inbound.is_none() {
                let (_, receiver) = mpsc::channel(1);
                inbound = Some(receiver);
            }
        }
        if !failed.is_empty() {
            self.ble.set_failure(generation, BleStatus::Failed { error: failed.join("；") });
        }
        self.events.publish(EngineEvent::DriverStatusChanged { status: self.ble.snapshot().0 });
        Ok(Some(BlePrepared { observer, inbound, usable }))
    }

    pub(super) fn run_ble_worker(
        self: Arc<Self>, generation: u64, stop: StopToken, mut inbound: mpsc::Receiver<InboundGattPacket>,
        sessions: SessionHandle, authenticated: Option<Arc<AuthenticatedGeneration>>,
        initial_revision: u64, identity_revision: u64,
    ) {
        let mut auth = GattAuthSession::new(generation);
        let mut registered = HashMap::<String, RegisteredRoute>::new();
        let mut seen_connections = HashSet::<String>::new();
        // 广播实际使用的是启动准备时的版本，不是线程首次运行时读取的最新版本。
        let mut revision = initial_revision;
        let advertise = self.ble.manufacturer_supported(generation);
        let mut next_device_info = Instant::now() + Duration::from_secs(5);
        let mut advertisement_revision = 1;
        let active = || !stop.is_stopped() && sessions.is_active()
            && self.ble.generation() == Some(generation)
            && self.host_snapshot.lock().is_ok_and(|host| host.identity_revision == identity_revision)
            && authenticated.as_ref().is_none_or(|context| !context.stores.is_poisoned() && !context.published.is_poisoned());
        while active() {
            let mut first = super::recv_or_tick(Some(&mut inbound), &stop, Duration::from_millis(10));
            if !active() { break; }
            let Ok(snapshot) = lock_required(&self.host_snapshot, "宿主身份快照").map(|host| host.clone()) else { break; };
            if Instant::now() >= next_device_info {
                if let Some(context) = authenticated.as_ref() {
                    if context.refresh_version(&stop).is_err() { break; }
                }
                next_device_info = Instant::now() + Duration::from_secs(5);
            }
            let (payload_revision, a2_payload) = self.ble_extensions.advertisement_payload(generation, identity_revision).unwrap_or_default();
            if advertise && (revision != snapshot.revision || advertisement_revision != payload_revision) {
                let roles = self.ble.clone();
                if let Err(error) = advertisement(&snapshot, &a2_payload).and_then(|builder| {
                    crate::util::async_rt::block_on(async move { roles.advertise(generation, &builder).await })
                }) {
                    self.ble.set_failure(generation, BleStatus::Failed { error: error.to_string() });
                }
                revision = snapshot.revision;
                advertisement_revision = payload_revision;
                self.events.publish(EngineEvent::DriverStatusChanged { status: self.ble.snapshot().0 });
            }
            auth.expire();
            seen_connections.retain(|source| {
                let connected = self.ble.accepts_connection(generation, source);
                if !connected { auth.revoke_connection(source); }
                connected
            });
            registered.retain(|source, registered| {
                let current = self.ble.accepts_connection(generation, source) && auth.is_current(source, &registered.route)
                    && authenticated.as_ref().is_some_and(|context| {
                        context.stores.lock().is_ok_and(|stores| stores.trusted_peers.get(&registered.route.peer.credential.did) == Some(&registered.route.peer.credential))
                    });
                if !current {
                    // 同一物理连接上正进行的新认证可能已经撤销旧逻辑绑定；
                    // 移除旧业务注册时不能把新握手状态一并删除。
                    self.events.message_center_closed(generation, &registered.identity, MediumKind::Ble);
                    self.events.publish(EngineEvent::PeerDisconnected { peer: registered.identity.clone() });
                }
                current
            });
            for _ in 0..32 {
                let Some(packet) = first.take().or_else(|| inbound.try_recv().ok()) else { break; };
                if !active() { break; }
                if !self.ble.accepts_connection(generation, &packet.peer) {
                    auth.revoke_connection(&packet.peer);
                    continue;
                }
                seen_connections.insert(packet.peer.clone());
                let Some(context) = authenticated.as_ref() else { continue; };
                let Ok(local_info) = lock_required(&context.published, "运行代次身份属性").map(|published| published.1.clone()) else { break; };
                let output = {
                    let Ok(mut stores) = lock_required(&context.stores, "运行代次可信存储") else { break; };
                    auth.process(&packet.peer, &packet.payload, &context.identity, &local_info,
                        &mut stores, &self.p2p, &stop)
                };
                let is_auth_transition = output.as_ref().is_ok_and(|output| output.authenticated.is_some());
                let result = output.and_then(|output| -> Result<()> {
                    let accepted = if let Some(route) = output.authenticated {
                        let peer = route.peer.identity().context("BLE 认证未提供可路由身份")?;
                        ensure!(self.host.allow_peer_connect(&peer), "宿主拒绝 BLE 已认证对端");
                        Some((peer, route))
                    } else { None };
                    for (notification, reset) in output.notifications {
                        ensure!(active(), "BLE 运行代次已经失效");
                        self.ble.try_notify(generation, &packet.peer, &notification, reset)
                            .map_err(|error| anyhow::anyhow!("BLE 认证通知未发送：{error:?}"))?;
                    }
                    if let Some((peer, route)) = accepted {
                        // 逻辑接受应答已进入有效外设队列，随后才注册可供业务发布的线路。
                        ensure!(active() && self.ble.accepts_connection(generation, &packet.peer), "BLE 认证线路已失效");
                        let registration = sessions.register_topic_session(&peer)?;
                        if let Some(previous) = registered.insert(packet.peer.clone(), RegisteredRoute {
                            identity: peer.clone(), route, registration,
                        }) {
                            self.events.message_center_closed(generation, &previous.identity, MediumKind::Ble);
                            self.events.publish(EngineEvent::PeerDisconnected { peer: previous.identity });
                        }
                        self.events.publish(EngineEvent::PeerAuthenticated { peer: peer.clone() });
                        self.events.message_center_ready(generation, peer, MediumKind::Ble);
                    }
                    if let Some((route, clear)) = output.payload {
                        let Some(registered) = registered.get(&packet.peer) else { return Ok(()); };
                        let route_active = || active() && self.ble.accepts_connection(generation, &packet.peer)
                            && auth.is_current(&packet.peer, &route) && auth.is_current(&packet.peer, &registered.route)
                            && context.stores.lock().is_ok_and(|stores| stores.trusted_peers.get(&route.peer.credential.did) == Some(&route.peer.credential));
                        self.dispatch_ble_payload(generation, &packet.peer, &route, &registered.identity, &local_info, &clear, context, route_active)?;
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    tracing::debug!(%error, "BLE 报文未处理");
                    if is_auth_transition {
                        auth.revoke_connection(&packet.peer);
                        if let Some(previous) = registered.remove(&packet.peer) {
                            self.events.message_center_closed(generation, &previous.identity, MediumKind::Ble);
                            self.events.publish(EngineEvent::PeerDisconnected { peer: previous.identity });
                        }
                    }
                }
            }
            if let Some(context) = authenticated.as_ref() {
                let Ok(local_info) = lock_required(&context.published, "运行代次身份属性").map(|published| published.1.clone()) else { break; };
                for (source, registered) in &registered {
                    if !active() || !auth.is_current(source, &registered.route) || !self.ble.accepts_connection(generation, source) { continue; }
                    for publication in registered.registration.claim_topics() {
                        if !active() || !self.topics.is_enabled(&publication.payload().key) || !auth.is_current(source, &registered.route) { continue; }
                        if !context.stores.lock().is_ok_and(|stores| stores.trusted_peers.get(&registered.route.peer.credential.did) == Some(&registered.route.peer.credential)) { break; }
                        if let Err(error) = publication.submit_with(|publication| self.send_ble_topic(generation, source, &registered.route, &registered.identity, &local_info, publication)) {
                            tracing::debug!(%error, "BLE 主题发布结果未知");
                        }
                    }
                }
            }
        }
        for (_, registered) in registered.drain() {
            self.events.message_center_closed(generation, &registered.identity, MediumKind::Ble);
            self.events.publish(EngineEvent::PeerDisconnected { peer: registered.identity });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_ble_payload(&self, generation: u64, source: &str, route: &AuthorizedRoute, peer: &PeerIdentity,
        local_info: &TrustedDeviceInfoFrame, clear: &[u8], authenticated: &AuthenticatedGeneration, active: impl Fn() -> bool) -> Result<()> {
        let context = TopicRouteContext { peer: peer.clone(), medium: MediumKind::Ble,
            direction: ChannelDirection::Inbound, trust: AuthenticatedTrust::SameAccount, channel_id: route.conn_id };
        let outcome = dispatch_ble_module(&context, local_info, clear, &self.topics, true, &active)?;
        if let Some(key) = outcome.adv_key.filter(|_| active()) {
            let verified = crate::identity::x509::VerifiedXiaomiPeer {
                subject: route.peer.credential.subject()?,
                public_key: route.peer.credential.public_key_bytes()?,
            };
            lock_required(&authenticated.stores, "运行代次可信存储")?.record_authenticated_adv_key(&authenticated.identity, &verified, key)?;
        }
        if let Some(metadata) = outcome.metadata.as_ref().filter(|_| active()) {
            self.events.peer_metadata_updated(generation, peer.clone(), MediumKind::Ble,
                PeerMetadata::from_device_info(route.peer.credential.device_type, metadata));
        }
        for reply in outcome.replies {
            if !active() { break; }
            match reply {
                BleModuleReply::Networking(body) => self.send_ble_module(generation, source, route, PayloadModule::Networking, &body)?,
                BleModuleReply::Topic(reply) if self.topics.is_enabled(&reply.payload().key) => reply.submit_with(|envelope|
                    self.send_ble_topic(generation, source, route, peer, local_info, envelope))?,
                BleModuleReply::Topic(_) => {}
            }
        }
        Ok(())
    }

    fn send_ble_module(&self, generation: u64, source: &str, route: &AuthorizedRoute,
        module: PayloadModule, body: &[u8]) -> Result<()> {
        let module = encode_typed_module_payload(module, body)?;
        let frame = encode_connected_module_payload_v2(route.peer_id, &module, &route.keys)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &frame)?;
        self.ble.try_notify(generation, source, &packet, false)
            .map_err(|error| anyhow::anyhow!("GATT 通知未发送：{error:?}"))
    }

    fn send_ble_topic(&self, generation: u64, source: &str, route: &AuthorizedRoute, peer: &PeerIdentity,
        local_info: &TrustedDeviceInfoFrame, publication: &TopicEnvelope) -> Result<()> {
        let body = publication.encode_sync(&local_info.device_id, &[peer.short_id.to_string()])?;
        self.send_ble_module(generation, source, route, PayloadModule::MessageCenter, &body)
    }
}
