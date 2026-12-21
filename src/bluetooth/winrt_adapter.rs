//! WinRT 版的 `Adapter` / `Device` / `Address` 类型。
//!
//! `Address` 与 BlueZ 的同名类型形状一致（高位在前的 6 字节 MAC），
//! 这样 `ble_inbound`、协议层与 UI 层不需要任何平台分支。

use anyhow::Result;
use std::fmt;
use std::str::FromStr;

use windows::Devices::Bluetooth::BluetoothAdapter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Address(pub [u8; 6]);

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

impl FromStr for Address {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() != 6 {
            anyhow::bail!("invalid MAC address: {s}");
        }
        let mut bytes = [0u8; 6];
        for (i, part) in parts.iter().enumerate() {
            bytes[i] = u8::from_str_radix(part, 16)?;
        }
        Ok(Self(bytes))
    }
}

/// 一个远端 BLE 设备的轻量句柄。
#[derive(Debug, Clone, Copy, Default)]
pub struct Device {
    pub addr: Address,
}

impl Device {
    /// 只查询缓存句柄的连接状态，不发起新连接（广告风暴下不能每条广播都建链）。
    pub async fn is_connected(&self) -> Result<bool> {
        Ok(crate::bluetooth::winrt::cached_connection_status(self.addr))
    }
}

/// 本机默认 BLE 适配器。
#[derive(Clone)]
pub struct Adapter {
    pub(crate) inner: BluetoothAdapter,
}

impl Adapter {
    pub fn device(&self, addr: Address) -> Result<Device> {
        Ok(Device { addr })
    }

    pub(crate) fn winrt(&self) -> &BluetoothAdapter {
        &self.inner
    }
}
