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
use tokio::sync::mpsc;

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
        while !stop.is_stopped() {
            let mut first = super::recv_or_tick(ble.as_mut().map(|(_, receiver)| receiver), &stop, Duration::from_millis(100));
            if stop.is_stopped() { break; }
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
        }
    }
}
