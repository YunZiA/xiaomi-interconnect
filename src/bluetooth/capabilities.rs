//! 应用保留的经典蓝牙声明与 SDK 的能力快照。

pub use interconnect_core::driver_api::{BleCapabilities, BleStatus};

/// 本进程是否提供经典蓝牙 RFCOMM 服务。
///
/// 历史上实现过一份 BlueZ `Profile1` 服务端，但从未被任何代码启动，已彻底删除；
/// Windows 侧从来没有对应实现。能力协商（`support_rfcomm`）与诊断页都从这里取值，
/// 避免再次出现“宣称支持但无人监听”。
pub const CLASSIC_RFCOMM_SUPPORTED: bool = false;
