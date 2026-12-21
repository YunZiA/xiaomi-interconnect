//! 通用 BLE 驱动、独立角色会话及能力快照。

use super::{BleAddress, BoxFuture, GattConnector, GattPeripheralNotifier, GattServiceConfig};
use crate::ble_proto::XiaomiBleAdvertisement;
use anyhow::Result;
use serde::Serialize;
use tokio::sync::mpsc;

/// 本地蓝牙适配器信息快照（用于诊断与能力展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleAdapterInfo {
    pub name: String,
    /// 操作系统未提供可用的地址时为 `None`。
    pub address: Option<BleAddress>,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
}

/// 驱动报告的本地 BLE 角色支持情况；角色能力不是对任意对端连接成功的承诺。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BleCapabilities {
    pub observe: bool,
    pub connect: bool,
    pub serve: bool,
    pub advertise_manufacturer: bool,
    pub advertise_connectable: bool,
    pub extended_advertising: bool,
    /// 栈报告的 MTU 提示值，仅用于诊断，不代表可设置。
    pub mtu_hint: Option<u16>,
}

impl BleCapabilities {
    /// 返回全部角色能力均不可用的空能力集。
    pub fn none() -> Self {
        Self::default()
    }
}

/// BLE 子系统在引擎快照中的当前运行状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BleStatus {
    Unsupported { reason: String },
    NotStarted { capabilities: BleCapabilities },
    Running { capabilities: BleCapabilities, adapter: Option<String> },
    Failed { error: String },
}

impl Default for BleStatus {
    fn default() -> Self {
        Self::NotStarted { capabilities: BleCapabilities::none() }
    }
}

/// 前台与后台的扫描模式。驱动可按平台能力选择实际扫描策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BleScanMode {
    LowPower,
    Balanced,
    #[default]
    LowLatency,
}

/// 启动 BLE 扫描观察角色的配置。
pub struct BleScanConfig {
    pub mode: BleScanMode,
    /// 解析后的小米 BLE 广播投递目标通道。
    pub observations: mpsc::Sender<XiaomiBleAdvertisement>,
}

/// BLE 广播配置；Core 负责生成协议字节，驱动只负责注册原生广播与选择扩展或 legacy 形式。
#[derive(Clone)]
pub struct BleAdvConfig {
    pub manufacturer_data: Vec<u8>,
    pub fcc0_service_data: Option<Vec<u8>>,
    pub local_name: Option<String>,
}

/// 正在运行的 BLE 扫描会话句柄。
pub trait BleScanSession: Send + Sync {
    /// 停止底层原生扫描并回收相关监听任务。
    fn stop(&mut self) -> BoxFuture<'_, ()>;
}

/// 正在运行的 BLE 广播会话句柄。
pub trait BleAdvertiseSession: Send + Sync {
    /// 本次注册实际使用扩展广播的结果，而非进程级全局探测缓存。
    fn extended_supported(&self) -> bool;
    /// 更新正在发送的广播载荷；扩展广播不可用时允许按平台策略回退为 legacy 广播。
    fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, Result<()>>;
    /// 停止并注销原生广播实例。
    fn stop(&mut self) -> BoxFuture<'_, ()>;
}

/// 正在运行的 GATT 外设（服务端）会话句柄。
pub trait GattPeripheralSession: GattPeripheralNotifier + Send + Sync {
    /// 立即撤销该外设注册的回调准入，`stop` 随后等待资源释放。
    fn deactivate(&self);
    /// 撤销准入、注销原生 GATT 服务并等待工作任务结束。
    fn stop(&mut self) -> BoxFuture<'_, ()>;
}

/// 平台 BLE 硬件驱动契约；一个驱动实例持有原生适配器并独立管理每种角色。
pub trait BleDriver: GattConnector + Send + Sync + 'static {
    /// 返回驱动静态/初始化期探测到的能力集合。
    fn capabilities(&self) -> BleCapabilities;
    /// 返回本地适配器基本信息；不可用时为 `None`。
    fn local_adapter_info(&self) -> Option<BleAdapterInfo>;
    /// 启动扫描观察会话。
    fn start_scanner(&self, config: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>>;
    /// 启动广播发布会话。
    fn start_advertiser(&self, config: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>>;
    /// 启动 GATT 外设服务端会话。
    fn start_peripheral(&self, config: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>>;
}
