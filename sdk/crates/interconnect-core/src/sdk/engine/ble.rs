//! 原生 Engine 的 BLE 角色与已认证 MessageCenter 数据路由。
//!
//! 角色资源归 BleRoles 所有，只有本代次的工作线程消费重组后的 GATT 报文。

use super::{wlan::WlanGeneration, EngineInner, HostSnapshot};
use crate::{
    ble_proto::{build_fcc0_service_data_for_type, continuity_gatt_services, BleSessionManager, XiaomiAdvPayloadBuilder, XiaomiBleAdvertisement},
    driver_api::{BleStatus, GattServiceConfig, InboundGattPacket, StopToken},
    message_center::{TopicEnvelope, TopicRouteContext},
    netbus::{peer::PeerIdentity, session_registry::{SessionHandle, SessionRegistration}},
    sdk::{AuthenticatedTrust, ChannelDirection, EngineEvent, MediumKind, PeerMetadata},
    session::{ble_auth::{AuthorizedRoute, GattAuthSession}, ble_topic::{dispatch_ble_module, BleModuleReply}},
    wire::{
        logical_channel::{encode_connected_module_payload_v2, encode_typed_module_payload, PayloadModule},
        netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        sync_frame::TrustedDeviceInfoFrame,
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{ensure, Context, Result};
use std::{collections::{HashMap, HashSet}, sync::Arc, time::Duration};
use tokio::sync::mpsc;

mod central;

#[cfg(test)]
mod tests;

pub(super) struct BlePrepared {
    pub(super) observer: Option<(Arc<BleSessionManager>, mpsc::Receiver<XiaomiBleAdvertisement>)>,
    pub(super) inbound: Option<mpsc::Receiver<InboundGattPacket>>,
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
    pub(super) fn prepare_ble(&self, generation: u64, snapshot: &HostSnapshot) -> Result<Option<BlePrepared>> {
        if !self.config.network.manage_wlan { return Ok(None); }
        let fixed_driver = self.drivers.ble.clone();
        let factory = self.ble_extensions.driver_factory();
        if fixed_driver.is_none() && factory.is_none() { return Ok(None); }
        crate::util::async_rt::block_on(self.ble.begin(generation).stop());
        self.ble_extensions.begin(generation, snapshot.identity_revision);
        let driver = match fixed_driver {
            Some(driver) => driver,
            None => {
                let factory = factory.expect("已检查 BLE 驱动工厂");
                match crate::util::async_rt::block_on(async move { factory.open().await }) {
                    Ok(driver) => driver,
                    Err(error) => {
                        let status = BleStatus::Unsupported { reason: error.to_string() };
                        self.ble.set_failure(generation, status.clone());
                        self.events.publish(EngineEvent::DriverStatusChanged { status });
                        return Ok(None);
                    }
                }
            }
        };
        let capabilities = driver.capabilities();
        let Some(manager) = self.ble.install_driver(generation, driver.clone()) else { return Ok(None); };
        let mut observer = None;
        let mut inbound = None;
        let mut failed = Vec::new();
        if capabilities.observe {
            let (tx, rx) = mpsc::channel(64);
            let roles = self.ble.clone();
            match crate::util::async_rt::block_on(async move { roles.observe(generation, tx).await }) {
                Ok(()) => observer = Some((manager, rx)),
                Err(error) => failed.push(format!("扫描：{error:#}")),
            }
        }
        if capabilities.serve {
            let (tx, rx) = mpsc::channel(32);
            let mut services = continuity_gatt_services(tx);
            services.extend(self.ble_extensions.peripheral_services());
            let config = GattServiceConfig { services };
            let roles = self.ble.clone();
            let result = config.validate().and_then(|()| crate::util::async_rt::block_on(async move { roles.peripheral(generation, config).await }));
            match result {
                Ok(()) => inbound = Some(rx),
                Err(error) => failed.push(format!("外设：{error:#}")),
            }
        }
        if capabilities.advertise_manufacturer {
            let roles = self.ble.clone();
            let result = advertisement(snapshot, &[]).and_then(|builder| {
                crate::util::async_rt::block_on(async move { roles.advertise(generation, &builder).await })
            });
            if let Err(error) = result { failed.push(format!("广播：{error:#}")); }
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
        Ok(Some(BlePrepared { observer, inbound }))
    }

    pub(super) fn run_ble_worker(
        self: Arc<Self>, generation: u64, stop: StopToken, mut inbound: mpsc::Receiver<InboundGattPacket>,
        sessions: SessionHandle, wlan: Option<Arc<WlanGeneration>>,
    ) {
        let mut auth = GattAuthSession::new(generation);
        let mut registered = HashMap::<String, RegisteredRoute>::new();
        let mut seen_connections = HashSet::<String>::new();
        let mut revision = self.host_snapshot.lock().unwrap().revision;
        let advertise = self.ble.manufacturer_supported(generation);
        let identity_revision = self.host_snapshot.lock().unwrap().identity_revision;
        let mut advertisement_revision = 1;
        let active = || !stop.is_stopped() && sessions.is_active()
            && self.ble.generation() == Some(generation)
            && self.host_snapshot.lock().unwrap().identity_revision == identity_revision;
        while active() {
            let snapshot = self.host_snapshot.lock().unwrap().clone();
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
                    && wlan.as_ref().is_some_and(|wlan| {
                        wlan.stores.lock().unwrap().trusted_peers.get(&registered.route.peer.credential.did) == Some(&registered.route.peer.credential)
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
                let Ok(packet) = inbound.try_recv() else { break; };
                if !active() { break; }
                if !self.ble.accepts_connection(generation, &packet.peer) {
                    auth.revoke_connection(&packet.peer);
                    continue;
                }
                seen_connections.insert(packet.peer.clone());
                let Some(wlan) = wlan.as_ref() else { continue; };
                let local_info = wlan.published.lock().unwrap().1.clone();
                let output = {
                    let mut stores = wlan.stores.lock().unwrap();
                    auth.process(&packet.peer, &packet.payload, &wlan.identity, &local_info,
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
                            && wlan.stores.lock().unwrap().trusted_peers.get(&route.peer.credential.did) == Some(&route.peer.credential);
                        self.dispatch_ble_payload(generation, &packet.peer, &route, &registered.identity, &local_info, &clear, wlan, route_active)?;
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
            if let Some(wlan) = wlan.as_ref() {
                let local_info = wlan.published.lock().unwrap().1.clone();
                for (source, registered) in &registered {
                    if !active() || !auth.is_current(source, &registered.route) || !self.ble.accepts_connection(generation, source) { continue; }
                    for publication in registered.registration.take_topics() {
                        if !active() || !self.topics.is_enabled(&publication.key) || !auth.is_current(source, &registered.route) { continue; }
                        if wlan.stores.lock().unwrap().trusted_peers.get(&registered.route.peer.credential.did) != Some(&registered.route.peer.credential) { break; }
                        if let Err(error) = self.send_ble_topic(generation, source, &registered.route, &registered.identity, &local_info, &publication) {
                            tracing::debug!(%error, "BLE 主题发布未发送");
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for (_, registered) in registered.drain() {
            self.events.message_center_closed(generation, &registered.identity, MediumKind::Ble);
            self.events.publish(EngineEvent::PeerDisconnected { peer: registered.identity });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_ble_payload(&self, generation: u64, source: &str, route: &AuthorizedRoute, peer: &PeerIdentity,
        local_info: &TrustedDeviceInfoFrame, clear: &[u8], wlan: &WlanGeneration, active: impl Fn() -> bool) -> Result<()> {
        let context = TopicRouteContext { peer: peer.clone(), medium: MediumKind::Ble,
            direction: ChannelDirection::Inbound, trust: AuthenticatedTrust::SameAccount, channel_id: route.conn_id };
        let outcome = dispatch_ble_module(&context, local_info, clear, &self.topics, true, &active)?;
        if let Some(key) = outcome.adv_key.filter(|_| active()) {
            let verified = crate::identity::x509::VerifiedXiaomiPeer {
                subject: route.peer.credential.subject()?,
                public_key: route.peer.credential.public_key_bytes()?,
            };
            wlan.stores.lock().unwrap().record_authenticated_adv_key(&wlan.identity, &verified, key)?;
        }
        if let Some(metadata) = outcome.metadata.as_ref().filter(|_| active()) {
            self.events.peer_metadata_updated(generation, peer.clone(), MediumKind::Ble,
                PeerMetadata::from_device_info(route.peer.credential.device_type, metadata));
        }
        for reply in outcome.replies {
            if !active() { break; }
            match reply {
                BleModuleReply::Networking(body) => self.send_ble_module(generation, source, route, PayloadModule::Networking, &body)?,
                BleModuleReply::Topic(reply) if self.topics.is_enabled(&reply.key) => self.send_ble_topic(generation, source, route, peer, local_info, &reply)?,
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
