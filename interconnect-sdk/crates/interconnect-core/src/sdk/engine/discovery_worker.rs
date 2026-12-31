//! 将 mDNS 与原生 BLE 观察统一送入单次运行的发现实例。

use super::EngineInner;
use crate::{
    ble_proto::{BleSessionManager, XiaomiBleAdvertisement},
    discovery::mdns::{ContinuityDiscovery, DiscoveredXiaomiDevice},
    driver_api::{BleEndpoint, StopToken},
    netbus::peer::ShortDeviceId,
    sdk::EngineEvent,
    util::lock_policy::CacheMutex,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Notify};

/// 发现端点只是连接候选，不能作为认证凭据。每运行代次拥有独立且有限的观察缓存。
pub(super) struct BleEndpointCache(CacheMutex<HashMap<ShortDeviceId, (BleEndpoint, [u8; 2], Instant)>>);

impl Default for BleEndpointCache {
    fn default() -> Self {
        Self(CacheMutex::new_default("BLE 发现候选"))
    }
}

impl BleEndpointCache {
    fn record(&self, peer: ShortDeviceId, endpoint: BleEndpoint, hash: [u8; 2]) {
        let mut entries = self.0.lock();
        entries.retain(|_, (_, _, observed)| observed.elapsed() <= Duration::from_secs(60));
        if entries.len() >= 1024 && !entries.contains_key(&peer) {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, _, time))| *time)
                .map(|(peer, _)| *peer)
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(peer, (endpoint, hash, Instant::now()));
    }

    pub(super) fn get(&self, peer: ShortDeviceId, account_hash: [u8; 2]) -> Option<BleEndpoint> {
        self.0
            .lock()
            .get(&peer)
            .filter(|(_, hash, observed)| {
                *hash == account_hash && observed.elapsed() <= Duration::from_secs(60)
            })
            .map(|(endpoint, _, _)| endpoint.clone())
    }
}

/// 事件驱动等待 BLE 扫描观察、发现缓存变更通知、最近 BLE 到期时钟或停止信号。
/// 在注册 `Notify` 后复核 `change_seq`，避免扫描/变更与入睡之间的竞态丢唤醒。
fn wait_discovery_event(
    receiver: Option<&mut mpsc::Receiver<crate::driver_api::BleScanObservation>>,
    discovery: &ContinuityDiscovery,
    notifier: &Notify,
    seen_seq: u64,
    expiry_wait: Option<Duration>,
    stop: &StopToken,
) -> Option<crate::driver_api::BleScanObservation> {
    crate::util::async_rt::block_on_borrowed(async {
        let notified = notifier.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if discovery.change_seq() != seen_seq {
            return None;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            observation = async {
                if let Some(receiver) = receiver {
                    if let Some(observation) = receiver.recv().await {
                        return observation;
                    }
                }
                std::future::pending::<crate::driver_api::BleScanObservation>().await
            } => Some(observation),
            _ = notified => None,
            _ = async {
                match expiry_wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending::<()>().await,
                }
            } => None,
        }
    })
}

impl EngineInner {
    pub(super) fn run_discovery_worker(
        self: Arc<Self>,
        discovery: Arc<ContinuityDiscovery>,
        stop: StopToken,
        mut ble: Option<(
            Arc<BleSessionManager>,
            mpsc::Receiver<crate::driver_api::BleScanObservation>,
        )>,
        ble_endpoints: Arc<BleEndpointCache>,
        generation: u64,
    ) {
        let mut observed = HashMap::<String, Vec<DiscoveredXiaomiDevice>>::new();
        let mut first = None;
        let notifier = discovery.change_notifier();
        while !stop.is_stopped() {
            #[cfg(test)]
            self.discovery_wake_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some((manager, receiver)) = ble.as_mut() {
                // 限制单轮处理量，使持续广播也不会阻塞 mDNS 事件或停止检查。
                for _ in 0..64 {
                    let Some(observation) = first.take().or_else(|| receiver.try_recv().ok()) else {
                        break;
                    };
                    let Some(advertisement) = XiaomiBleAdvertisement::from_observation(observation) else { continue; };
                    if let Some(endpoint) = advertisement.endpoint.clone() {
                        if !manager.remember_endpoint(endpoint.clone()) {
                            continue;
                        }
                        if let (Some(bytes), Some(hash)) =
                            (advertisement.id_hash.as_ref(), advertisement.uid_hash)
                        {
                            if let Ok(short) = <[u8; 4]>::try_from(bytes.as_slice()) {
                                ble_endpoints.record(
                                    ShortDeviceId::from_bytes(short),
                                    endpoint,
                                    hash,
                                );
                            }
                        }
                    }
                    if let Some(device) =
                        DiscoveredXiaomiDevice::from_ble_advertisement(&advertisement)
                    {
                        discovery.record_ble_device(device);
                    }
                    self.ble_extensions.observe(generation, advertisement);
                }
            }
            // 在读取发现快照前记录变更序号，确保本次快照之后写入的变更必会触发下一次唤醒。
            let seen_seq = discovery.change_seq();
            // 事件仅携带短标识。同一短标识下的多条账号记录应整体比较，避免每轮重复更新。
            let mut current = HashMap::<String, Vec<DiscoveredXiaomiDevice>>::new();
            for mut device in discovery.get_discovered() {
                let Some(key) = crate::domain::peer::discovery_key(&device.device_id) else { continue };
                // 仅重复观察刷新时间不构成设备属性变更。
                device.observed_at_ms = 0;
                current.entry(key).or_default().push(device);
            }
            for (key, devices) in &current {
                match observed.get(key) {
                    None => self.events.publish(EngineEvent::PeerDiscovered {
                        device_id: key.clone(),
                    }),
                    Some(old) if old != devices => self.events.publish(EngineEvent::PeerUpdated {
                        device_id: key.clone(),
                    }),
                    _ => {}
                }
            }
            for lost in observed
                .keys()
                .filter(|device| !current.contains_key(*device))
            {
                self.events.publish(EngineEvent::PeerLost {
                    device_id: lost.clone(),
                });
            }
            observed = current;
            if stop.is_stopped() {
                break;
            }
            let expiry_wait = discovery.next_ble_expiry_wait();
            if expiry_wait == Some(Duration::ZERO) {
                continue;
            }
            first = wait_discovery_event(
                ble.as_mut().map(|(_, receiver)| receiver),
                &discovery,
                &notifier,
                seen_seq,
                expiry_wait,
                &stop,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        driver_api::BleAddress,
        identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority},
        sdk::{
            engine::{tests::{TestHost, TestIdentity}, DriverSet, InterconnectEngine},
            host_adapter::{HostSnapshot, LocalCapabilities, LocalDeviceDescriptor},
            EngineConfig,
        },
    };
    use std::str::FromStr;
    use std::sync::atomic::Ordering;

    fn test_engine_and_discovery() -> (std::path::PathBuf, InterconnectEngine, Arc<ContinuityDiscovery>) {
        let authority = TestAuthority::new();
        let (profile, identity) = authority.identity("fixture-discovery-account");
        let root = std::env::temp_dir().join(format!("sdk-discovery-worker-{}", uuid::Uuid::new_v4()));
        profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
        let short_id = ShortDeviceId::from_cert_did(&identity.did).unwrap();
        let host = Arc::new(TestHost(HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: profile.did().into(),
                device_name: "fixture-pc".into(),
                device_type: identity.device_type,
                local_ble_short_id: short_id,
                model_name: "fixture".into(),
                capabilities: LocalCapabilities {
                    business_services: vec![],
                    mdns_extensions: vec![],
                },
            },
            account: None,
        }));
        let mut config = EngineConfig::new(root.clone());
        config.network.discovery_enabled = false;
        config.network.manage_wlan = false;
        let engine = InterconnectEngine::new(
            config,
            host.clone(),
            Arc::new(TestIdentity(identity)),
            DriverSet::default(),
        )
        .unwrap();
        let discovery = Arc::new(ContinuityDiscovery::passive(engine.p2p_policy(), host));
        (root, engine, discovery)
    }

    fn ble_device(id_bytes: [u8; 4], name: &str, observed_at_ms: i64) -> DiscoveredXiaomiDevice {
        let adv = XiaomiBleAdvertisement {
            address: BleAddress::from_str("01:02:03:04:05:06").unwrap(),
            endpoint: None,
            rssi: None,
            version: None,
            id_hash: Some(id_bytes.to_vec()),
            device_type: Some(1),
            uid_hash: Some([0x12, 0x34]),
            name: Some(name.into()),
            apps_data: None,
            raw_data: Vec::new(),
            is_fcc0: false,
            fcc0_a2_payload: None,
        };
        let mut device = DiscoveredXiaomiDevice::from_ble_advertisement(&adv).unwrap();
        device.observed_at_ms = observed_at_ms;
        device
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[test]
    fn discovery_worker_idle_zero_wakes_and_immediate_stop() {
        let (root, engine, discovery) = test_engine_and_discovery();
        let stop = StopToken::default();
        let inner = engine.inner.clone();
        let worker_stop = stop.clone();
        let worker_discovery = discovery.clone();
        let handle = std::thread::spawn(move || {
            inner.run_discovery_worker(
                worker_discovery,
                worker_stop,
                None,
                Arc::new(BleEndpointCache::default()),
                1,
            );
        });

        let init_deadline = Instant::now() + Duration::from_secs(1);
        while engine.inner.discovery_wake_count.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < init_deadline, "发现工作线程未完成首轮循环");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(20));

        // 无设备且无变更时，300ms 空闲窗口内唤醒次数增量必须为 0。
        let before = engine.inner.discovery_wake_count.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        let after = engine.inner.discovery_wake_count.load(Ordering::Relaxed);
        assert_eq!(after, before, "无设备空闲窗口内发现线程不应空醒");

        let stop_start = Instant::now();
        stop.signal_stop();
        handle.join().unwrap();
        assert!(stop_start.elapsed() < Duration::from_millis(200), "停止信号应立即唤醒并退出发现线程");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_worker_wakes_immediately_on_metadata_change_renews_and_expires_ble() {
        let (root, engine, discovery) = test_engine_and_discovery();
        let events = engine.subscribe(64);
        let stop = StopToken::default();
        let inner = engine.inner.clone();
        let worker_stop = stop.clone();
        let worker_discovery = discovery.clone();
        let handle = std::thread::spawn(move || {
            inner.run_discovery_worker(
                worker_discovery,
                worker_stop,
                None,
                Arc::new(BleEndpointCache::default()),
                1,
            );
        });

        let init_deadline = Instant::now() + Duration::from_secs(1);
        while engine.inner.discovery_wake_count.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < init_deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // 1. 新增 BLE 设备（距过期约 150ms）应立即唤醒并发布 PeerDiscovered。
        let start = Instant::now();
        discovery.record_ble_device(ble_device([0xAA, 0xBB, 0xCC, 0xDD], "示例手机A", now_ms() - (120_000 - 150)));
        assert!(matches!(
            events.recv_timeout(Duration::from_millis(500)).unwrap(),
            EngineEvent::PeerDiscovered { device_id } if device_id == "AABBCCDD"
        ));
        assert!(start.elapsed() < Duration::from_millis(200));

        // 2. 元数据更新应立即唤醒并发布 PeerUpdated。
        let meta_start = Instant::now();
        discovery.update_device_metadata("AABBCCDD", "示例手机A-更新", "DemoModel", "DemoMarket");
        assert!(matches!(
            events.recv_timeout(Duration::from_millis(500)).unwrap(),
            EngineEvent::PeerUpdated { device_id } if device_id == "AABBCCDD"
        ));
        assert!(meta_start.elapsed() < Duration::from_millis(200));

        // 3. 重复 BLE 续期后，原 150ms 窗口过去仍不离线。
        discovery.touch_ble_device("AABBCCDD", Some([0x12, 0x34]));
        assert!(
            events.recv_timeout(Duration::from_millis(220)).is_err(),
            "续期后的 BLE 设备不应提前离线"
        );

        // 4. 写入一条仅剩约 80ms 寿命的 BLE 设备，不续期时应准时自动唤醒并发布 PeerLost。
        discovery.record_ble_device(ble_device([0x11, 0x22, 0x33, 0x44], "示例手机B", now_ms() - (120_000 - 80)));
        assert!(matches!(
            events.recv_timeout(Duration::from_millis(500)).unwrap(),
            EngineEvent::PeerDiscovered { device_id } if device_id == "11223344"
        ));
        assert!(matches!(
            events.recv_timeout(Duration::from_millis(500)).unwrap(),
            EngineEvent::PeerLost { device_id } if device_id == "11223344"
        ));

        stop.signal_stop();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
