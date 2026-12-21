//! SDK 引擎运行配置与网络参数。

use std::{path::PathBuf, time::Duration};
use super::context::QueueLimits;
use crate::transport::p2p::P2pPreference;

/// 引擎网络监听、发现及并发工作线程配置。
#[derive(Clone, Debug)]
pub struct NetworkConfig {
    /// KCP/WLAN 入站监听 UDP 端口；默认使用协议固定端口 `FIXED_INBOUND_KCP_PORT`。
    pub bind_port: u16,
    /// 单次入站 `accept` 轮询超时，同时决定停止信号检查粒度；不得为零。
    pub accept_timeout: Duration,
    /// 无硬件回环测试可关闭 mDNS 浏览；生产保持启用。
    pub discovery_enabled: bool,
    /// 由 SDK 直接拥有 WLAN 监听与逻辑 RPC。关闭 WLAN 不会禁用注入的原生 BLE 驱动或其认证。
    pub manage_wlan: bool,
    /// 当前运行代次允许的最大并发工作线程数；引擎要求至少为 4。
    pub max_workers: usize,
    /// Wi-Fi Direct 介质协商优先级策略。
    pub p2p_preference: P2pPreference,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bind_port: crate::discovery::mdns::FIXED_INBOUND_KCP_PORT,
            accept_timeout: Duration::from_secs(1),
            discovery_enabled: true,
            manage_wlan: true,
            max_workers: 128,
            p2p_preference: P2pPreference::Auto,
        }
    }
}

/// 引擎实例配置，数据目录与关闭超时等参数由宿主显式指定。
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// 实例持久化数据目录（设备画像、凭据与密钥存储位置）；不能为空路径。
    pub data_dir: PathBuf,
    pub network: NetworkConfig,
    /// 单条出站邮箱队列的消息条数与总字节数上限；两者均须大于 0。
    pub queue_limits: QueueLimits,
    /// `InterconnectEngine::stop` 等待运行代次清理完成的最大时长；不得为零。
    pub shutdown_timeout: Duration,
}

impl EngineConfig {
    /// 以指定数据目录构造默认引擎配置（默认关闭超时为 10 秒）。
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            network: NetworkConfig::default(),
            queue_limits: QueueLimits::default(),
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}
