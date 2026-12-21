//! 其余平台（macOS / Android / iOS 等）的 BLE 桩类型。
//!
//! 这些平台没有仓库内的 BLE 传输实现，保留同形状的类型只为让上层
//! 代码按「不支持」编译通过，运行时由能力探测如实上报。

use anyhow::Result;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Address(pub [u8; 6]);

impl Address {
    pub const fn new(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }
}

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

#[derive(Debug, Clone, Default)]
pub struct Device;

impl Device {
    pub async fn is_connected(&self) -> Result<bool> {
        Ok(false)
    }
    pub async fn connect(&self) -> Result<()> {
        anyhow::bail!("Bluetooth LE is not supported on this platform")
    }
    pub async fn alias(&self) -> Result<String> {
        Ok(String::new())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Adapter;

impl Adapter {
    pub fn device(&self, _addr: Address) -> Result<Device> {
        Ok(Device)
    }
}
