//! 局域网直连同步 — 基于真实 NetBus 协议
//!
//! 流程:
//! 1. mDNS 发现设备
//! 2. TCP 连接 → NetBus 握手
//! 3. 加密 MessageData 收发剪贴板
//!
//! 优先级: 局域网 > 云端

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// 局域网设备
#[derive(Debug, Clone)]
pub struct LanDevice {
    pub device_id: String,
    pub device_name: String,
    pub device_type: String,
    pub addr: SocketAddr,
    pub connected: bool,
}

/// 局域网事件
#[derive(Debug, Clone)]
pub enum LanEvent {
    DeviceConnected(LanDevice),
    DeviceDisconnected(String),
    ClipboardReceived { text: String, from_device: String },
}

/// 局域网同步管理器
pub struct LanSync {
    devices: Arc<Mutex<HashMap<String, LanDevice>>>,
    _event_tx: mpsc::UnboundedSender<LanEvent>,
    _device_id: String,
    _device_name: String,
    port: u16,
}

impl LanSync {
    pub fn new(device_id: &str, device_name: &str) -> (Self, mpsc::UnboundedReceiver<LanEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                devices: Arc::new(Mutex::new(HashMap::new())),
                _event_tx: tx,
                _device_id: device_id.to_string(),
                _device_name: device_name.to_string(),
                port: 14929,
            },
            rx,
        )
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The old experimental listener accepted arbitrary TCP bytes as clipboard
    /// text. That is not Xiaomi NetBus and would bypass device authentication,
    /// so it now fails closed until the verified NetBus preface and handshake
    /// chain are wired to [`continuity::account_pair`].
    pub async fn start_server(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "authenticated Xiaomi NetBus listener is not enabled: connection preface is unverified"
        )
    }

    /// Refuse to transmit clipboard contents before a Xiaomi trusted channel is
    /// established. In particular, never send MessageData in a raw TCP frame.
    pub async fn connect_and_send(&self, _addr: SocketAddr, _text: &str) -> anyhow::Result<()> {
        anyhow::bail!(
            "Xiaomi clipboard send requires an authenticated MessageCenter/NetBus channel"
        )
    }

    /// 获取已连接的局域网设备
    pub fn list_devices(&self) -> Vec<LanDevice> {
        self.devices.lock().unwrap().values().cloned().collect()
    }
}
