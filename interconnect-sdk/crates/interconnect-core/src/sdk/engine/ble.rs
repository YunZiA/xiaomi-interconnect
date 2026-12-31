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
    wire::{
        logical_channel::{encode_connected_module_payload_v2, encode_typed_module_payload, PayloadModule},
        netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        sync_frame::TrustedDeviceInfoFrame,
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Notify};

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

/// 事件驱动等待 BLE 入站 GATT 报文、控制面唤醒通知、停止信号或下一次维护截止时间。
/// 在注册 `Notify` 后复核唤醒序号，防止在状态读取与睡眠之间的竞态丢唤醒。
fn wait_ble_event(
    inbound: &mut mpsc::Receiver<InboundGattPacket>,
    wake_seq: &AtomicU64,
    wake_notify: &Notify,
    seen_wake: u64,
    wait_duration: Duration,
    stop: &StopToken,
) -> Option<InboundGattPacket> {
    crate::util::async_rt::block_on_borrowed(async {
        let notified = wake_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if wake_seq.load(Ordering::Acquire) != seen_wake {
            return None;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            packet = async {
                if let Some(packet) = inbound.recv().await {
                    return packet;
                }
                std::future::pending::<InboundGattPacket>().await
            } => Some(packet),
            _ = notified => None,
            _ = tokio::time::sleep(wait_duration) => None,
        }
    })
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
        if self.host.wlan_only_identity() {
            return Ok(None);
        }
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
        let mut first = None;
        while active() {
            #[cfg(test)]
            self.ble_wake_count.fetch_add(1, Ordering::Relaxed);
            let seen_wake = self.ble_wake_seq.load(Ordering::Acquire);
            let Ok(snapshot) = self.host_snapshot.lock().map(|host| host.clone()) else { break; };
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
                let Ok(local_info) = context.published.lock().map(|published| published.1.clone()) else { break; };
                let output = {
                    let Ok(mut stores) = context.stores.lock() else { break; };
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
                let Ok(local_info) = context.published.lock().map(|published| published.1.clone()) else { break; };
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
            if !active() { break; }
            let until_next_device_info = next_device_info.saturating_duration_since(Instant::now());
            if until_next_device_info.is_zero() {
                continue;
            }
            // 无活跃 BLE 连接时仅按 5 秒设备信息刷新周期兜底；存在连接或握手时缩短兜底至 100ms 以便及时收敛断链与过期。
            let wait_duration = if seen_connections.is_empty() && registered.is_empty() {
                until_next_device_info
            } else {
                until_next_device_info.min(Duration::from_millis(100))
            };
            first = wait_ble_event(
                &mut inbound,
                &self.ble_wake_seq,
                &self.ble_worker_notify,
                seen_wake,
                wait_duration,
                &stop,
            );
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
            authenticated.stores.lock()?.record_authenticated_adv_key(&authenticated.identity, &verified, key)?;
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

#[cfg(test)]
mod wake_tests {
    use super::*;
    use crate::{
        ble_proto::XiaomiBleAdvertisement,
        driver_api::{
            BleAdapterInfo, BleAddress, BleAddressKind, BleAdvConfig, BleAdvertiseSession,
            BleCapabilities, BleDriver, BleEndpoint, BleEndpointScope, BleScanConfig,
            BleScanSession, BoxFuture, ConnectionAdmission, GattConnection, GattConnectionId,
            GattConnector, GattNotification, GattPeripheralLifetime, GattPeripheralNotifier,
            GattPeripheralSession, GattResult, GattWriteContext, GattWriteKind,
            encode_ble_0x55aa_fragments,
        },
        identity::{
            bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority,
            profile::account_hash_for_uid,
        },
        netbus::peer::ShortDeviceId,
        sdk::{
            engine::{tests::TestIdentity, DriverSet, InterconnectEngine},
            host_adapter::{
                AccountIdentity, HostAdapter, LocalCapabilities, LocalDeviceDescriptor,
                LocalInterfaceInfo, LocalNetworkIdentity,
            },
            EngineConfig,
        },
        wire::ble_constants::{GATT_CHAR_FCC0_WRITE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0},
    };
    use std::sync::{atomic::AtomicBool, Mutex};

    struct MutableHost {
        snapshot: Mutex<HostSnapshot>,
    }

    impl HostAdapter for MutableHost {
        fn snapshot(&self) -> HostSnapshot {
            self.snapshot.lock().unwrap().clone()
        }
        fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
            ["fixture", "fixture", "fixture", "fixture"].map(String::from).into()
        }
        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> { Vec::new() }
        fn local_network_identity(&self) -> LocalNetworkIdentity { Default::default() }
    }

    struct IdleMockPeripheral {
        lifetime: GattPeripheralLifetime,
        config: GattServiceConfig,
    }

    struct IdlePeripheralSession(Arc<IdleMockPeripheral>);
    impl GattPeripheralNotifier for IdlePeripheralSession {
        fn supports_connection_target(&self) -> bool { true }
        fn connection_active(&self, id: &GattConnectionId) -> bool {
            self.0.lifetime.connection_endpoint(id).is_some()
        }
        fn queue_notifications(&self, _: Vec<GattNotification>) -> GattResult<()> { Ok(()) }
    }
    impl GattPeripheralSession for IdlePeripheralSession {
        fn deactivate(&self) { self.0.lifetime.invalidate(); }
        fn stop(&mut self) -> BoxFuture<'_, ()> { Box::pin(async { self.deactivate(); }) }
    }

    struct IdleMockAdvertiser {
        adv_config: Arc<Mutex<Option<BleAdvConfig>>>,
        stopped: Arc<AtomicBool>,
    }
    impl BleAdvertiseSession for IdleMockAdvertiser {
        fn extended_supported(&self) -> bool { true }
        fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                *self.adv_config.lock().unwrap() = Some(config);
                Ok(())
            })
        }
        fn stop(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async { self.stopped.store(true, Ordering::Release); })
        }
    }

    struct IdleMockDriver {
        scope: BleEndpointScope,
        peripheral: Mutex<Option<Arc<IdleMockPeripheral>>>,
        adv_config: Arc<Mutex<Option<BleAdvConfig>>>,
        advertiser_stopped: Arc<AtomicBool>,
    }

    impl GattConnector for IdleMockDriver {
        fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
            Some(self.scope.address_endpoint(address, BleAddressKind::Unknown))
        }
        fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
            self.scope.native_id(endpoint).is_some()
        }
        fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn open<'a>(
            &'a self,
            _: BleEndpoint,
            _: ConnectionAdmission<'a>,
            _: &'a dyn crate::driver_api::BlePeerPolicy,
        ) -> BoxFuture<'a, Result<GattConnection>> {
            Box::pin(async { anyhow::bail!("测试仅使用外设和广播角色") })
        }
    }

    impl BleDriver for IdleMockDriver {
        fn capabilities(&self) -> BleCapabilities {
            BleCapabilities {
                serve: true,
                advertise_manufacturer: true,
                advertise_connectable: true,
                ..Default::default()
            }
        }
        fn local_adapter_info(&self) -> Option<BleAdapterInfo> { None }
        fn start_scanner(&self, _: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
            Box::pin(async { anyhow::bail!("测试仅使用外设和广播角色") })
        }
        fn start_advertiser(&self, config: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
            Box::pin(async move {
                *self.adv_config.lock().unwrap() = Some(config);
                self.advertiser_stopped.store(false, Ordering::Release);
                Ok(Box::new(IdleMockAdvertiser {
                    adv_config: self.adv_config.clone(),
                    stopped: self.advertiser_stopped.clone(),
                }) as Box<dyn BleAdvertiseSession>)
            })
        }
        fn start_peripheral(&self, config: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
            Box::pin(async move {
                config.validate()?;
                let state = Arc::new(IdleMockPeripheral {
                    lifetime: GattPeripheralLifetime::default(),
                    config,
                });
                *self.peripheral.lock().unwrap() = Some(state.clone());
                Ok(Box::new(IdlePeripheralSession(state)) as Box<dyn GattPeripheralSession>)
            })
        }
    }

    #[test]
    fn ble_worker_idle_zero_spurious_wakes_and_immediate_event_wakeup() {
        let authority = TestAuthority::new();
        let (profile, identity) = authority.identity("fixture-ble-wake-account");
        let root = std::env::temp_dir().join(format!("sdk-ble-wake-{}", uuid::Uuid::new_v4()));
        profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
        let short_id = ShortDeviceId::from_cert_did(&identity.did).unwrap();
        let account_hash = account_hash_for_uid(&identity.uid);
        let host = Arc::new(MutableHost {
            snapshot: Mutex::new(HostSnapshot {
                revision: 1,
                identity_revision: 1,
                local_device: LocalDeviceDescriptor {
                    device_id: profile.did().into(),
                    device_name: "fixture-initial".into(),
                    device_type: identity.device_type,
                    local_ble_short_id: short_id,
                    model_name: "fixture".into(),
                    capabilities: LocalCapabilities {
                        business_services: vec![],
                        mdns_extensions: vec![],
                    },
                },
                account: Some(AccountIdentity {
                    user_id: identity.uid.clone(),
                    account_hash,
                }),
            }),
        });
        let driver = Arc::new(IdleMockDriver {
            scope: BleEndpointScope::default(),
            peripheral: Mutex::new(None),
            adv_config: Arc::new(Mutex::new(None)),
            advertiser_stopped: Arc::new(AtomicBool::new(false)),
        });
        let mut config = EngineConfig::new(root.clone());
        config.network.discovery_enabled = false;
        config.network.manage_wlan = false;
        config.shutdown_timeout = Duration::from_secs(2);
        let engine = InterconnectEngine::new(
            config,
            host.clone(),
            Arc::new(TestIdentity(identity)),
            DriverSet {
                ble: Some(driver.clone()),
                wifi_p2p: None,
            },
        )
        .unwrap();

        engine.start().unwrap();
        // 等待工作线程完成首轮初始化并进入睡眠。
        let init_deadline = Instant::now() + Duration::from_secs(1);
        while engine.inner.ble_wake_count.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < init_deadline, "BLE 工作线程未进入首轮循环");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(30));

        // 1. 无连接空闲窗口（250ms）内不得再每 10ms 空醒。
        let before_idle = engine.inner.ble_wake_count.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(250));
        let after_idle = engine.inner.ble_wake_count.load(Ordering::Relaxed);
        assert_eq!(
            after_idle, before_idle,
            "BLE 工作线程在无连接空闲窗口内不应空醒"
        );

        // 2. 宿主快照变更应立即唤醒刷新广播，而非等待 5 秒。
        {
            let mut snapshot = host.snapshot.lock().unwrap();
            snapshot.revision += 1;
            snapshot.local_device.device_name = "fixture-renamed".into();
        }
        let host_wake_start = Instant::now();
        engine.notify_host_changed().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let encoded = driver
                .adv_config
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .extended_service_data
                .as_ref()
                .unwrap()
                .1
                .clone();
            if encoded.windows(b"fixture-renamed".len()).any(|w| w == b"fixture-renamed") {
                break;
            }
            assert!(Instant::now() < deadline, "宿主改名未及时唤醒 BLE 线程刷新广播");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(host_wake_start.elapsed() < Duration::from_millis(500));

        // 3. A2 广播载荷变更应立即唤醒刷新广播。
        let publisher = engine.ble_advertisement_publisher().unwrap();
        let a2_payload = vec![0xAA, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4];
        let a2_start = Instant::now();
        publisher.publish_a2(a2_payload.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let bytes = driver
                .adv_config
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .extended_service_data
                .as_ref()
                .unwrap()
                .1
                .clone();
            let parsed = XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes).unwrap();
            if parsed.fcc0_a2_payload.as_ref() == Some(&a2_payload) {
                break;
            }
            assert!(Instant::now() < deadline, "A2 载荷更新未及时唤醒 BLE 线程刷新广播");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(a2_start.elapsed() < Duration::from_millis(500));

        // 4. 入站 GATT 报文应立即唤醒 BLE 线程。
        let before_inbound = engine.inner.ble_wake_count.load(Ordering::Relaxed);
        let peripheral = driver.peripheral.lock().unwrap().clone().unwrap();
        let service = peripheral
            .config
            .services
            .iter()
            .find(|def| def.uuid == XIAOMI_BLE_SERVICE_UUID_FCC0.as_u128())
            .unwrap();
        let conn = peripheral
            .lifetime
            .observe_connection(
                driver.scope.issue(b"fixture-inbound-peer".to_vec(), None, BleAddressKind::Unknown),
                service.handler.clone(),
            )
            .unwrap()
            .0;
        let write_ctx = GattWriteContext {
            connection: conn.clone(),
            service_uuid: service.uuid,
            characteristic_uuid: GATT_CHAR_FCC0_WRITE_UUID.as_u128(),
            kind: GattWriteKind::WithResponse,
            offset: 0,
            notifier: peripheral.lifetime.notifier(&conn.id),
        };
        let inbound_start = Instant::now();
        for fragment in encode_ble_0x55aa_fragments(&[0x01, 0x02, 0x03, 0x04], 1, 40) {
            crate::util::async_rt::block_on_borrowed(
                peripheral.lifetime.write(service.handler.as_ref(), &write_ctx, &fragment),
            )
            .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while engine.inner.ble_wake_count.load(Ordering::Relaxed) <= before_inbound {
            assert!(Instant::now() < deadline, "入站 GATT 报文未及时唤醒 BLE 线程");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(inbound_start.elapsed() < Duration::from_millis(500));

        // 5. 停止信号应立即退出，不等待 5 秒定时器。
        let stop_start = Instant::now();
        engine.stop().unwrap();
        assert!(stop_start.elapsed() < Duration::from_millis(500));
        assert!(driver.advertiser_stopped.load(Ordering::Acquire));
        let _ = std::fs::remove_dir_all(root);
    }
}
