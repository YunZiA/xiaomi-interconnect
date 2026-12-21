//! BlueZ 外设连接观察：用原生设备连接状态撤销该次物理会话。

use super::backend::{DeviceChange, DiscoveryBackend};
use interconnect_core::driver_api::{
    BleAddress, BleAddressKind, BleEndpointScope, GattConnectionContext, GattConnectionId,
    GattPeripheralHandler, GattPeripheralLifetime, GattResult,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::task::JoinSet;
use tokio_stream::StreamExt;

#[derive(Clone)]
pub(super) struct ConnectionTracker {
    adapter: Arc<dyn DiscoveryBackend>,
    endpoints: BleEndpointScope,
    lifetime: GattPeripheralLifetime,
    workers: Arc<Mutex<JoinSet<()>>>,
}

impl ConnectionTracker {
    pub(super) fn new(
        adapter: Arc<dyn DiscoveryBackend>,
        endpoints: BleEndpointScope,
        lifetime: GattPeripheralLifetime,
    ) -> Self {
        Self {
            adapter,
            endpoints,
            lifetime,
            workers: Default::default(),
        }
    }

    pub(super) fn observe(
        &self,
        address: BleAddress,
        handler: Arc<dyn GattPeripheralHandler>,
    ) -> GattResult<GattConnectionContext> {
        let endpoint = self
            .endpoints
            .address_endpoint(address, BleAddressKind::Unknown);
        let (connection, new) = self.lifetime.observe_connection(endpoint, handler)?;
        if new {
            let mut workers = self.workers.lock().unwrap();
            while workers.try_join_next().is_some() {}
            let adapter = self.adapter.clone();
            let lifetime = self.lifetime.clone();
            let id = connection.id.clone();
            workers.spawn(async move { watch_connection(adapter, address, lifetime, id).await });
        }
        Ok(connection)
    }

    pub(super) async fn shutdown(&self) {
        let mut workers = std::mem::take(&mut *self.workers.lock().unwrap());
        workers.shutdown().await;
    }
}

async fn watch_connection(
    adapter: Arc<dyn DiscoveryBackend>,
    address: BleAddress,
    lifetime: GattPeripheralLifetime,
    id: GattConnectionId,
) {
    let Ok(device) = adapter.device(address) else {
        lifetime.disconnect(&id);
        return;
    };
    if let Ok(events) = device.events().await {
        tokio::pin!(events);
        // 在首个 ATT 请求到达后才观察连接；Connected 属性可能晚于请求更新。
        // 监听明确的断开事件，不把首次探测未知状态当成断开。
        loop {
            tokio::select! {
                biased;
                _ = lifetime.stopped() => return,
                event = events.next() => match event {
                    Some(DeviceChange::Connected(false)) => {
                        lifetime.disconnect(&id);
                        return;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }
    // 属性流不可用时仅以底层确实报告 Connected=false 为断开依据。
    while lifetime.connection_endpoint(&id).is_some() {
        tokio::select! {
            biased;
            _ = lifetime.stopped() => return,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if matches!(device.is_connected().await, Ok(false)) {
                    lifetime.disconnect(&id);
                    return;
                }
            }
        }
    }
}
