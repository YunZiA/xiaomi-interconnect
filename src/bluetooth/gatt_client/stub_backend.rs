//! 其余平台的 GATT 后端：所有操作都明确返回「不支持」。

use anyhow::Result;

use super::GattNotifications;
use crate::bluetooth::bluez_adapter::{Adapter, Address};

pub struct Link;

impl Link {
    pub async fn open(_adapter: &Adapter, addr: Address) -> Result<(Self, Address, bool)> {
        anyhow::bail!("BLE GATT is not supported on this platform ({addr})")
    }
    pub fn frame_payload_capacity(&self, requested: usize) -> usize {
        requested
    }
    pub fn fragment_capacity(&self, requested: usize) -> usize {
        requested
    }
    pub async fn write_fragment(&self, _chunk: &[u8], _with_response: bool) -> Result<()> {
        anyhow::bail!("BLE GATT is not supported on this platform")
    }
    pub async fn subscribe(&self) -> Result<GattNotifications> {
        anyhow::bail!("BLE GATT is not supported on this platform")
    }
}
