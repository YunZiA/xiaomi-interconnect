//! 平台无关的驱动契约。BLE 地址是线路值，而不是原生设备句柄或认证身份。

use anyhow::{Result, ensure};
use std::{fmt, future::Future, pin::Pin, str::FromStr};
use tokio::{sync::{mpsc, watch}, task::JoinHandle};

mod lifecycle;
pub use lifecycle::{StopRequested, StopToken, StopWakeGuard};
pub mod wifi_p2p;
pub mod network;
mod gatt_peripheral;
pub use gatt_peripheral::*;
mod gatt_lifetime;
pub use gatt_lifetime::{GattNotifier, GattPeripheralLifetime};
mod ble;
pub use ble::*;
mod ble_endpoint;
pub use ble_endpoint::*;

/// 高位在前的六字节蓝牙地址。它可能在同一对端的不同观察之间变化。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct BleAddress(pub [u8; 6]);

impl fmt::Display for BleAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5])
    }
}

impl FromStr for BleAddress {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut bytes = [0; 6];
        let mut parts = s.split(':');
        for byte in &mut bytes {
            let part = parts.next().ok_or_else(|| anyhow::anyhow!("invalid BLE address"))?;
            ensure!(part.len() == 2, "invalid BLE address");
            *byte = u8::from_str_radix(part, 16)?;
        }
        ensure!(parts.next().is_none(), "invalid BLE address");
        Ok(Self(bytes))
    }
}

/// 在异步 trait 方法中统一返回的装箱 `Send` Future 别名。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 连接准入在设备锁等待、原生连接及重试期间均可能被撤销。
pub type ConnectionAdmission<'a> = &'a (dyn Fn() -> bool + Send + Sync);

/// 原生建连仍在进行，本轮业务应让路，不得重新提交连接或将其当成对端拒绝。
#[derive(Debug)]
pub struct GattConnectPending;

impl fmt::Display for GattConnectPending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BLE 物理连接仍在进行")
    }
}

impl std::error::Error for GattConnectPending {}

/// 已定位写特征与通知特征的物理链路，不代表业务认证已完成。
pub trait GattLink: Send + Sync {
    /// 根据平台 ATT 能力及上层给出的帧封装开销计算有效载荷容量（字节）。
    fn frame_payload_capacity(&self, requested: usize, overhead: usize) -> usize;
    /// 返回不含额外帧封装的最大写片段长度（字节）。
    fn fragment_capacity(&self, requested: usize) -> usize;
    /// 立即使当前底层链路或句柄缓存失效，不再复用。
    fn invalidate(&self);
    /// 向写特征发送单个 ATT 片段；`with_response` 为 `true` 时等待对端 ATT Write Response。
    fn write_fragment<'a>(&'a self, chunk: &'a [u8], with_response: bool)
        -> BoxFuture<'a, Result<()>>;
    /// 订阅通知特征并启用 CCCD，返回异步通知接收流。
    fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>>;
    /// 消耗链路所有权，释放属于该连接的原生资源。
    fn close(self: Box<Self>) {}
}

// 平台驱动使用相同的入站分帧原语，不重复实现线路编码。
pub use crate::gatt_wire::ingress::{
    compute_notification_capacity, encode_ble_0x55aa_fragments, InboundGattPacket,
    PeerReassemblers,
};

/// 由驱动返回的连接结果；实际地址可能与观察地址不同（例如手机 RPA 轮换或同设备兄弟端点）。
pub struct GattConnection {
    pub endpoint: BleEndpoint,
    /// 在调用方提供的候选特征组中的索引。
    pub profile_index: usize,
    pub link: Box<dyn GattLink>,
}

/// 当前 BLE 中心角色的公共入口，停止后不能打开新链路。
pub trait GattConnector: Send + Sync {
    /// 旧的地址型调用方只可通过当前驱动实例换取物理端点，不自行构造原生标识。
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint>;
    /// 判断给定端点是否由当前驱动实例签发且有效。
    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool;
    /// 查询目标端点当前是否仍处于物理已连接状态。
    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool>;
    /// 打开或复用至目标端点的 GATT 链路；执行过程中若 `admission` 返回 `false` 须立即中止并失效资源。
    fn open<'a>(&'a self, endpoint: BleEndpoint, admission: ConnectionAdmission<'a>, policy: &'a dyn BlePeerPolicy)
        -> BoxFuture<'a, Result<GattConnection>>;
}

/// 通知接收流及其可选转发任务；释放时取消属于该流的后台转发。
pub struct GattNotifications {
    rx: mpsc::Receiver<Vec<u8>>,
    forwarder: Option<JoinHandle<()>>,
    stopped: Option<watch::Receiver<bool>>,
}

impl GattNotifications {
    /// 由原生通知通道与可选的后台转发任务句柄构造接收流。
    pub fn new(rx: mpsc::Receiver<Vec<u8>>, forwarder: Option<JoinHandle<()>>) -> Self {
        Self { rx, forwarder, stopped: None }
    }

    pub(crate) fn bind_generation(&mut self, stopped: watch::Receiver<bool>) {
        self.stopped = Some(stopped);
    }

    /// 接收下一包原始通知载荷；所属运行代次停止或底层流关闭时返回 `None`。
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        if let Some(stopped) = self.stopped.as_mut() {
            tokio::select! {
                biased;
                _ = stopped.wait_for(|value| *value) => None,
                value = self.rx.recv() => value,
            }
        } else {
            self.rx.recv().await
        }
    }

    /// 主动中止并等待后台通知转发任务退出。
    pub async fn stop_forwarder(&mut self) {
        if let Some(handle) = self.forwarder.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for GattNotifications {
    fn drop(&mut self) {
        if let Some(handle) = self.forwarder.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_is_a_canonical_six_byte_value() {
        let address: BleAddress = "02:00:00:00:00:ab".parse().unwrap();
        assert_eq!(address.0, [2, 0, 0, 0, 0, 0xab]);
        assert_eq!(address.to_string(), "02:00:00:00:00:AB");
        for invalid in ["02:00:00:00:00", "02:00:00:00:00:00:01", "2:00:00:00:00:00", "02:00:00:00:00:gg"] {
            assert!(invalid.parse::<BleAddress>().is_err());
        }
    }
}
