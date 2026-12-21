//! BlueZ 广播观察与 D-Bus 属性流转换。

use anyhow::Result;
use bluer::{Adapter, AdapterEvent, DiscoveryFilter, DiscoveryTransport};
use interconnect_core::driver_api::{BleAddress as Address, BleAddressKind, BleEndpointScope, BleScanConfig, BleScanMode, BleScanSession, BoxFuture};
use interconnect_core::driver_api::ble_constants::{XIAOMI_MANUFACTURER_ID, XIAOMI_BLE_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0};
use interconnect_core::sdk::ble::XiaomiBleAdvertisement;
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_stream::StreamExt;
use tracing::{debug, info, warn};

fn fallback_poll_due(last_poll: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(last_poll) >= std::time::Duration::from_secs(10)
}

#[cfg(test)]
mod scanner_tests {
    use super::*;

    #[test]
    fn fallback_property_reads_remain_throttled_after_each_attempt() {
        let start = std::time::Instant::now();
        let interval = std::time::Duration::from_secs(10);
        assert!(!fallback_poll_due(start, start + interval - std::time::Duration::from_millis(1)));
        let attempted = start + interval;
        assert!(fallback_poll_due(start, attempted));
        // 上次查询的结果不参与判断，包括非小米设备和失败的查询。
        assert!(!fallback_poll_due(attempted, attempted + std::time::Duration::from_secs(1)));
        assert!(fallback_poll_due(attempted, attempted + interval));
    }
}

/// 持有 BlueZ LE 观察任务及停止信号。
pub struct BleScanner {
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    worker_handle: Option<JoinHandle<()>>,
}

impl BleScanner {
    /// 低功耗模式去重；前台模式保留对端重复广播。
    pub async fn start(adapter: Arc<Adapter>, config: BleScanConfig, endpoints: BleEndpointScope) -> Result<Self> {
        let BleScanConfig { mode: scan_mode, observations: device_tx } = config;
        let filter = DiscoveryFilter {
            transport: DiscoveryTransport::Le,
            duplicate_data: !matches!(scan_mode, BleScanMode::LowPower),
            ..Default::default()
        };

        debug!("Configuring BlueZ LE discovery filter");
        let _ = adapter.set_discovery_filter(filter).await;

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);

        let worker_adapter = Arc::clone(&adapter);
        let worker_handle = tokio::spawn(async move {
            info!("Starting BLE device discovery stream");
            while !*stop_rx.borrow() {
                info!("Calling worker_adapter.discover_devices()...");
                match worker_adapter.discover_devices().await {
                    Ok(stream) => {
                        info!("worker_adapter.discover_devices() succeeded! Listening for events...");
                        tokio::pin!(stream);
                        let mut closed = false;
                        let mut watched_devices = std::collections::HashSet::new();
                        let mut property_tasks = tokio::task::JoinSet::new();
                        while !closed && !*stop_rx.borrow() {
                            tokio::select! {
                                res = stop_rx.changed() => {
                                    if res.is_err() || *stop_rx.borrow() {
                                        info!("BLE scanner received stop signal");
                                        break;
                                    }
                                }
                                event = stream.next() => {
                                    match event {
                                        Some(AdapterEvent::DeviceAdded(addr)) => {
                                            if let Ok(device) = worker_adapter.device(addr) {
                                                tokio::select! {
                                                    _ = stop_rx.changed() => break,
                                                    _ = Self::poll_device_adv(&device, addr, &device_tx, &endpoints) => {}
                                                }
                                                if watched_devices.insert(addr) {
                                                    let tx = device_tx.clone();
                                                    let endpoints = endpoints.clone();
                                                    let mut dev_stop_rx = stop_rx.clone();
                                                    property_tasks.spawn(async move {
                                                        let mut last_poll = std::time::Instant::now();
                                                        if let Ok(events) = device.events().await {
                                                            tokio::pin!(events);
                                                            loop {
                                                                tokio::select! {
                                                                    res = dev_stop_rx.changed() => {
                                                                        if res.is_err() || *dev_stop_rx.borrow() {
                                                                            break;
                                                                        }
                                                                    }
                                                                    ev = events.next() => {
                                                                        match ev {
                                                                            Some(bluer::DeviceEvent::PropertyChanged(
                                                                                bluer::DeviceProperty::ServiceData(_)
                                                                                | bluer::DeviceProperty::ManufacturerData(_),
                                                                            )) => {
                                                                                Self::poll_device_adv(&device, addr, &tx, &endpoints).await;
                                                                                last_poll = std::time::Instant::now();
                                                                            }
                                                                            Some(bluer::DeviceEvent::PropertyChanged(
                                                                                bluer::DeviceProperty::Rssi(_)
                                                                                | bluer::DeviceProperty::Connected(_),
                                                                            )) => {
                                                                                // RSSI 与连接状态只是兜底触发，所有设备都按同一间隔限制属性查询。
                                                                                if fallback_poll_due(last_poll, std::time::Instant::now())
                                                                                {
                                                                                    Self::poll_device_adv(&device, addr, &tx, &endpoints).await;
                                                                                    last_poll = std::time::Instant::now();
                                                                                }
                                                                            }
                                                                            Some(_) => {}
                                                                            None => break,
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    });
                                                }
                                            }
                                        }
                                        Some(other) => {
                                            debug!(?other, "Discovery stream emitted non-DeviceAdded event");
                                        }
                                        None => {
                                            warn!("BLE discovery stream closed; will re-initiate in 2 seconds...");
                                            closed = true;
                                        }
                                    }
                                }
                                // 回收已结束任务，避免长生命周期的观察会话积累任务结果。
                                _ = property_tasks.join_next(), if !property_tasks.is_empty() => {}
                            }
                        }
                        // 重启发现流前取消本轮所有属性监听，停止时同样等待它们退出。
                        property_tasks.shutdown().await;
                    }
                    Err(err) => {
                        warn!(?err, "Failed to initiate BlueZ device discovery, retrying in 2 seconds...");
                    }
                }

                if *stop_rx.borrow() {
                    break;
                }

                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!("BLE scanner received stop signal");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                }
            }
        });

        Ok(Self {
            stop_tx: Some(stop_tx),
            worker_handle: Some(worker_handle),
        })
    }



    async fn poll_device_adv(
        device: &bluer::Device,
        addr: bluer::Address,
        tx: &mpsc::Sender<XiaomiBleAdvertisement>,
        endpoints: &BleEndpointScope,
    ) -> bool {
        let rssi = device.rssi().await.ok().flatten();
        let is_connected = device.is_connected().await.unwrap_or(false);
        if rssi.is_none() && !is_connected {
            return false;
        }
        let dev_name = device
            .name()
            .await
            .ok()
            .flatten()
            .or(device.alias().await.ok())
            .filter(|n| {
                let b = n.trim().as_bytes();
                !(b.len() == 17
                    && (b[2] == b'-' || b[2] == b':')
                    && (b[5] == b'-' || b[5] == b':')
                    && (b[8] == b'-' || b[8] == b':')
                    && (b[11] == b'-' || b[11] == b':')
                    && (b[14] == b'-' || b[14] == b':'))
            });
        // 优先使用 0xFCC0 扩展广播的服务数据。
        if let Ok(Some(sdata)) = device.service_data().await {
            if let Some(bytes) = sdata.get(&XIAOMI_BLE_SERVICE_UUID_FCC0) {
                if let Some(mut adv) = XiaomiBleAdvertisement::parse_fcc0(Address(addr.0), rssi, bytes) {
                    adv.endpoint = endpoint_for_observation(device, adv.address, endpoints).await;
                    if adv.name.is_none() {
                        adv.name = dev_name.clone();
                    }
                    debug!(%addr, ?adv.name, "Observed Xiaomi 0xFCC0 BLE device update");
                    let _ = tx.send(adv).await;
                    return true;
                }
            }
        }

        // 不包含 FCC0 时回退到厂商数据与 FDAA 服务数据。
        let mut full_bytes = Vec::new();
        if let Ok(Some(mdata)) = device.manufacturer_data().await {
            if let Some(bytes) = mdata.get(&XIAOMI_MANUFACTURER_ID) {
                full_bytes.extend_from_slice(bytes);
            }
        }
        if let Ok(Some(sdata)) = device.service_data().await {
            if let Some(bytes) = sdata.get(&XIAOMI_BLE_SERVICE_UUID) {
                full_bytes.extend_from_slice(bytes);
            }
        }
        if !full_bytes.is_empty() {
            if let Some(mut adv) = XiaomiBleAdvertisement::parse(Address(addr.0), rssi, &full_bytes) {
                adv.endpoint = endpoint_for_observation(device, adv.address, endpoints).await;
                if adv.name.is_none() {
                    adv.name = dev_name;
                }
                debug!(%addr, ?adv.name, "Observed Xiaomi legacy BLE device update");
                let _ = tx.send(adv).await;
                return true;
            }
        }
        false
    }

    /// 停止观察及所有派生属性任务。
    pub async fn stop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(true);
        }
        if let Some(handle) = self.worker_handle.take() {
            let mut handle = handle;
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle).await.is_err() {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
}

impl Drop for BleScanner {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(true);
        }
    }
}

async fn endpoint_for_observation(
    device: &bluer::Device,
    address: Address,
    endpoints: &BleEndpointScope,
) -> Option<interconnect_core::driver_api::BleEndpoint> {
    if address == Address::default() { return None; }
    let kind = match device.address_type().await {
        Ok(bluer::AddressType::LePublic) => BleAddressKind::Public,
        Ok(bluer::AddressType::LeRandom) => BleAddressKind::Random,
        _ => BleAddressKind::Unknown,
    };
    Some(endpoints.address_endpoint(address, kind))
}
impl BleScanSession for BleScanner {
    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(BleScanner::stop(self))
    }
}
