//! WinRT 适配器及其独立连接缓存。

use super::winrt::DeviceCache;
use std::sync::Arc;
use windows::Devices::Bluetooth::BluetoothAdapter;

pub(super) struct Adapter {
    inner: BluetoothAdapter,
    pub cache: Arc<DeviceCache>,
}

impl Adapter {
    pub(super) fn new(inner: BluetoothAdapter) -> Self {
        Self { inner, cache: Arc::new(DeviceCache::default()) }
    }

    pub(super) fn winrt(&self) -> &BluetoothAdapter {
        &self.inner
    }
}
