//! CoreBluetooth 广播会话：仅发布受支持的可连接服务 UUID 与可选本地名。
//!
//! Apple CoreBluetooth 明确禁止第三方应用在 `startAdvertising:` 中设置
//! `CBAdvertisementDataManufacturerDataKey`，因此本驱动绝不发送厂商广播字段，
//! 也不支持扩展广播（`extended_supported() == false`）。

use super::gatt_server::PeripheralManagerContext;
use anyhow::Result;
use interconnect_core::driver_api::{BleAdvConfig, BleAdvertiseSession, BoxFuture};
use std::sync::Arc;

/// 基于共享 `CBPeripheralManager` 的 macOS BLE 可连接广播会话。
pub(crate) struct MacosBleAdvertiseSession {
    pm: Arc<PeripheralManagerContext>,
    active: bool,
}

impl MacosBleAdvertiseSession {
    /// 启动可连接服务 UUID 广播（忽略厂商数据与扩展广播载荷）。
    pub(crate) async fn start(
        pm: Arc<PeripheralManagerContext>,
        config: BleAdvConfig,
    ) -> Result<Self> {
        pm.wait_powered_on().await?;
        let local_name = config
            .local_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        pm.start_advertising(&[config.legacy_service_uuid], local_name)
            .await?;
        Ok(Self { pm, active: true })
    }
}

impl BleAdvertiseSession for MacosBleAdvertiseSession {
    fn extended_supported(&self) -> bool {
        false
    }

    fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.pm.stop_advertising();
            let local_name = config
                .local_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            self.pm
                .start_advertising(&[config.legacy_service_uuid], local_name)
                .await?;
            self.active = true;
            Ok(())
        })
    }

    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if self.active {
                self.active = false;
                self.pm.stop_advertising();
            }
        })
    }
}

impl Drop for MacosBleAdvertiseSession {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.pm.stop_advertising();
        }
    }
}
