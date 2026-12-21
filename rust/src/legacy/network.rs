//! 局域网 P2P 同步模块 (mDNS 发现 + WebSocket)
//!
//! 用于与其他运行 clipboard-sync 的 Linux 设备直接同步。
//! 与小米设备同步使用 xiaomi_bridge 模块。

use crate::host::config::AppConfig;
use crate::legacy::crypto::{self, ClipboardPayload, EncryptedPayload, KeyManager};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PeerMessage {
    Hello {
        device_id: String,
        device_name: String,
        device_type: String,
        public_key: String,
    },
    HelloAck {
        device_id: String,
        device_name: String,
        public_key: String,
    },
    ClipboardPush {
        encrypted: EncryptedPayload,
    },
    Ping,
    Pong,
}

#[derive(Debug, Clone)]
pub struct DiscoveredDevice {
    pub device_id: String,
    pub device_name: String,
    pub ip_address: std::net::IpAddr,
    pub port: u16,
}

/// 启动 mDNS 服务发现
pub fn start_discovery(
    config: &AppConfig,
    on_discovered: impl Fn(DiscoveredDevice) + Send + 'static,
    on_lost: impl Fn(String) + Send + 'static,
) -> anyhow::Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new()?;
    let service_type = "_clipsync._tcp.local.".to_string();
    let service_name = format!("clipboard-sync-{}", &config.device_id[..8]);

    let props = [
        ("device_id", config.device_id.as_str()),
        ("device_name", config.device_name.as_str()),
    ];
    let info = ServiceInfo::new(
        &service_type,
        &service_name,
        &config.device_id,
        "",
        config.sync_port,
        &props[..],
    )?;
    daemon.register(info)?;

    let my_id = config.device_id.clone();
    let receiver = daemon.browse(&service_type)?;
    std::thread::spawn(move || {
        while let Ok(event) = receiver.recv() {
            match event {
                ServiceEvent::ServiceResolved(info) => {
                    if let Some(device_id) = info.get_property_val_str("device_id") {
                        if device_id == my_id {
                            continue;
                        }
                        let name = info
                            .get_property_val_str("device_name")
                            .unwrap_or("Unknown");
                        for addr in info.get_addresses() {
                            on_discovered(DiscoveredDevice {
                                device_id: device_id.to_string(),
                                device_name: name.to_string(),
                                ip_address: *addr,
                                port: info.get_port(),
                            });
                        }
                    }
                }
                ServiceEvent::ServiceRemoved(instance, _) => on_lost(instance),
                _ => {}
            }
        }
    });

    Ok(daemon)
}

/// 加密并打包剪贴板数据用于发送
pub fn pack_clipboard(
    km: &KeyManager,
    peer_public: &str,
    content: &str,
    mime_type: &str,
) -> anyhow::Result<EncryptedPayload> {
    crypto::encrypt(
        km,
        peer_public,
        &ClipboardPayload {
            content: content.to_string(),
            mime_type: mime_type.to_string(),
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        },
    )
}

/// 解密收到的剪贴板数据
pub fn unpack_clipboard(
    km: &KeyManager,
    enc: &EncryptedPayload,
) -> anyhow::Result<ClipboardPayload> {
    crypto::decrypt(km, enc)
}
