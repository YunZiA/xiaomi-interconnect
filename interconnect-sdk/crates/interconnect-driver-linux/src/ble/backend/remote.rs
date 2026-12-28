//! 扫描、连接与远端 GATT 的后端中立契约。

use anyhow::Result;
use interconnect_core::driver_api::{BleAddress, BoxFuture};
use std::{collections::HashMap, pin::Pin, sync::Arc};
use tokio_stream::Stream;
use uuid::Uuid;

pub(in super::super) type EventStream<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum AddressType {
    BrEdr,
    LePublic,
    LeRandom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum DiscoveryEvent {
    Added(BleAddress),
    Removed(BleAddress),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum DeviceChange {
    Advertisement,
    Rssi,
    Connected(bool),
}

pub(in super::super) trait DiscoveryBackend: Send + Sync {
    /// 目标正在建连为 true，确认控制器已无待建 LE 连接为 false，无法确认时为 None。
    fn le_initiating(&self, address: BleAddress) -> Option<bool>;
    fn set_discovery_filter(&self, duplicate_data: bool) -> BoxFuture<'_, Result<()>>;
    fn discover_devices(&self) -> BoxFuture<'_, Result<EventStream<'_, DiscoveryEvent>>>;
    fn device_addresses(&self) -> BoxFuture<'_, Result<Vec<BleAddress>>>;
    fn device(&self, address: BleAddress) -> Result<Arc<dyn RemoteDevice>>;
    fn connect_public_le(
        &self,
        address: BleAddress,
    ) -> BoxFuture<'_, Result<Arc<dyn RemoteDevice>>>;
}

pub(in super::super) trait RemoteDevice: Send + Sync {
    fn address(&self) -> BleAddress;
    fn address_type(&self) -> BoxFuture<'_, Result<AddressType>>;
    fn is_connected(&self) -> BoxFuture<'_, Result<bool>>;
    fn connect(&self) -> BoxFuture<'_, Result<()>>;
    fn is_services_resolved(&self) -> BoxFuture<'_, Result<bool>>;
    fn rssi(&self) -> BoxFuture<'_, Result<Option<i16>>>;
    fn name(&self) -> BoxFuture<'_, Result<Option<String>>>;
    fn alias(&self) -> BoxFuture<'_, Result<String>>;
    fn service_data(&self) -> BoxFuture<'_, Result<Option<HashMap<Uuid, Vec<u8>>>>>;
    fn manufacturer_data(&self) -> BoxFuture<'_, Result<Option<HashMap<u16, Vec<u8>>>>>;
    fn events(&self) -> BoxFuture<'_, Result<EventStream<'_, DeviceChange>>>;
    fn services(&self) -> BoxFuture<'_, Result<Vec<Box<dyn RemoteService>>>>;
}

pub(in super::super) trait RemoteService: Send + Sync {
    fn uuid(&self) -> BoxFuture<'_, Result<Uuid>>;
    fn characteristics(&self) -> BoxFuture<'_, Result<Vec<Box<dyn RemoteCharacteristic>>>>;
}

pub(in super::super) trait RemoteCharacteristic: Send + Sync {
    fn uuid(&self) -> BoxFuture<'_, Result<Uuid>>;
    fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>>;
    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>>;
    fn notify(&self) -> BoxFuture<'_, Result<EventStream<'static, Vec<u8>>>>;
    fn enable_client_configuration(&self) -> BoxFuture<'_, ()>;
}
