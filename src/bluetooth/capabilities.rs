//! 平台蓝牙能力探测与运行时状态。
//!
//! 这里只回答「这台机器 / 这次运行能做什么」，不承载任何协议逻辑。
//! 语义约定（供 UI 与业务层依赖）：
//!
//! * `BleCapabilities` 的每个标志表示**该角色在本平台可实际使用**，而不是「代码里存在」；
//!   未启动运行时（例如 Windows 现阶段）时状态是 [`BleStatus::NotStarted`]。
//! * 平台不支持是 [`BleStatus::Unsupported`]，不是错误；只有启动过程真的失败才是
//!   [`BleStatus::Failed`]。业务层应据此决定「走 LAN」而不是当成异常。
//!
//! 已知限制：Windows 侧不启用 `Devices_Radios` 特性，因此无法区分「没有硬件」与
//! 「射频被关闭」，两者都归入 `Unsupported` 并在 reason 里写明。

use serde::Serialize;

/// 本进程是否提供经典蓝牙 RFCOMM 服务。
///
/// 历史上实现过一份 BlueZ `Profile1` 服务端，但从未被任何代码启动，已彻底删除；
/// Windows 侧从来没有对应实现。能力协商（`support_rfcomm`）与诊断页都从这里取值，
/// 避免再次出现“宣称支持但无人监听”。
pub const CLASSIC_RFCOMM_SUPPORTED: bool = false;

/// 单个平台在本次运行中可用的 BLE 角色。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BleCapabilities {
    /// 能扫描小米 0x038F 厂商广播。
    pub observe: bool,
    /// 能作为 GATT central 连接对端。
    pub connect: bool,
    /// 能作为 GATT peripheral 接受手机写入。
    pub serve: bool,
    /// 能广播自定义厂商数据（0x038F）。
    pub advertise_manufacturer: bool,
    /// 能广播可连接广告（让手机连回来）。
    pub advertise_connectable: bool,
    /// 支持 LE 扩展广播（长厂商数据 / >31 字节）。
    pub extended_advertising: bool,
    /// 栈协商得到的 MTU 提示值；仅作展示，不代表可设置。
    pub mtu_hint: Option<u16>,
}

impl BleCapabilities {
    /// 全部能力为 false 的空集合。
    pub fn none() -> Self {
        Self::default()
    }
}

/// BLE 运行时的状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BleStatus {
    /// 平台或硬件不具备 BLE（含「无适配器 / 射频关闭」）。
    Unsupported { reason: String },
    /// 硬件可用，但当前构建还没有接入 BLE 运行时（Windows 现阶段）。
    NotStarted { capabilities: BleCapabilities },
    /// 已启动；`capabilities` 是实际启动成功的角色集合。
    Running {
        capabilities: BleCapabilities,
        adapter: Option<String>,
    },
    /// 启动过程中失败（区别于「不支持」）。
    Failed { error: String },
}

impl Default for BleStatus {
    fn default() -> Self {
        Self::NotStarted {
            capabilities: BleCapabilities::none(),
        }
    }
}

/// 本平台本次运行是否真的能用扩展广播（由广告器在注册后实测写入）。
pub async fn extended_advertising_supported() -> bool {
    crate::bluetooth::ble_advertiser::extended_advertisement_supported_runtime()
}
