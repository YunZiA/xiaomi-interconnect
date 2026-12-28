//! BlueZ 原生后端装配与共享资源生命周期契约。
//!
//! 呼叫原生绑定的适配层负责 D-Bus 资源；上层广播角色只依赖中立字段和注销租约。

use anyhow::{Context, Result};
use interconnect_core::driver_api::{BleAdapterInfo, BleAddress, BoxFuture};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

mod connect_error;
mod controller;
pub(super) use connect_error::ConnectError;
mod local;
mod local_binding;
mod remote;
mod remote_binding;
pub(super) use local::{
    LocalCharacteristic, LocalGattBackend, LocalNotify, LocalService, LocalWrite, NotificationSink,
    NotificationWriter, ReadHandler,
};
pub(super) use remote::{
    AddressType, DeviceChange, DiscoveryBackend, DiscoveryEvent, EventStream, RemoteCharacteristic,
    RemoteDevice,
};
#[cfg(test)]
pub(super) use remote::RemoteService;

#[cfg(feature = "bluer-backend")]
mod bluer_adapter;
#[cfg(feature = "zbus-backend")]
mod zbus_adapter;

/// 广播与 GATT Application 均是原生注册租约，停止时必须消费所属句柄。
pub(super) trait Registration: Send + Sync {
    fn unregister(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// 两套 D-Bus 绑定共享的广播描述，不包含任何原生句柄。
#[derive(Clone)]
pub(super) struct Advertisement {
    pub service_uuids: BTreeSet<Uuid>,
    pub service_data: BTreeMap<Uuid, Vec<u8>>,
    pub manufacturer_data: BTreeMap<u16, Vec<u8>>,
    pub discoverable: Option<bool>,
    pub local_name: Option<String>,
    pub timeout: Option<Duration>,
    pub min_interval: Option<Duration>,
    pub max_interval: Option<Duration>,
}

pub(super) trait PlatformAdapter:
    AdvertisementBackend + DiscoveryBackend + LocalGattBackend
{
    fn info(&self) -> BoxFuture<'_, Result<BleAdapterInfo>>;
    fn power_on_if_needed(&self) -> BoxFuture<'_, Result<()>>;
    fn manufacturer_advertising_supported(&self) -> BoxFuture<'_, bool>;
    fn connected(&self, address: BleAddress) -> BoxFuture<'_, bool>;
}

pub(super) trait AdvertisementBackend: Send + Sync {
    fn register_broadcast(
        &self,
        advertisement: Advertisement,
    ) -> BoxFuture<'_, Result<Box<dyn Registration>>>;
}

/// 同一驱动实例持有一个原生 Session 和默认适配器，所有角色租约从该实例建立。
pub(super) struct Backend {
    // Session 必须至少与所有驱动角色同寿命，不暴露具体 D-Bus 绑定。
    _session: Box<dyn Send + Sync>,
    adapter: Arc<dyn PlatformAdapter>,
}

impl Backend {
    pub async fn connect(kind: super::LinuxBleBackend, adapter_context: &str) -> Result<Self> {
        match kind {
            super::LinuxBleBackend::Bluer => {
                #[cfg(feature = "bluer-backend")]
                {
                    let session = bluer::Session::new()
                        .await
                        .context("连接 BlueZ D-Bus 失败")?;
                    let adapter = session
                        .default_adapter()
                        .await
                        .context(String::from(adapter_context))?;
                    Ok(Self {
                        _session: Box::new(session),
                        adapter: Arc::new(adapter),
                    })
                }
                #[cfg(not(feature = "bluer-backend"))]
                anyhow::bail!("当前 Linux BLE 构建未包含 bluer 后端")
            }
            super::LinuxBleBackend::Zbus => {
                #[cfg(feature = "zbus-backend")]
                {
                    let session = super::zbus_backend::Session::new()
                        .await
                        .context("连接 BlueZ D-Bus 失败")?;
                    let adapter = session
                        .default_adapter()
                        .await
                        .context(String::from(adapter_context))?;
                    Ok(Self {
                        _session: Box::new(session),
                        adapter: Arc::new(adapter),
                    })
                }
                #[cfg(not(feature = "zbus-backend"))]
                anyhow::bail!("当前 Linux BLE 构建未包含 zbus 后端")
            }
        }
    }

    pub fn adapter(&self) -> &Arc<dyn PlatformAdapter> {
        &self.adapter
    }
}

/// 统一停止逻辑，直接消费租约保证重复停止不会向 BlueZ 注销两次。
pub(super) async fn release_registration(registration: &mut Option<Box<dyn Registration>>) {
    if let Some(handle) = registration.take() {
        handle.unregister().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn registration_is_released_at_most_once() {
        struct FixtureRegistration(Arc<AtomicUsize>);

        impl Registration for FixtureRegistration {
            fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::Relaxed);
                })
            }
        }

        let released = Arc::new(AtomicUsize::new(0));
        let mut registration: Option<Box<dyn Registration>> =
            Some(Box::new(FixtureRegistration(released.clone())));
        release_registration(&mut registration).await;
        release_registration(&mut registration).await;
        assert_eq!(released.load(Ordering::Relaxed), 1);
        assert!(registration.is_none());
    }
}
