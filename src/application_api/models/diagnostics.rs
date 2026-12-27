//! 蓝牙与 P2P 诊断。

use super::*;
use crate::host::device_profile::{WifiDirectMode, WifiSelfTestPhase, WifiSelfTestReport};

/// 一个被 BLE 扫描观测到的设备（诊断页「绑定」用）。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BleObservedDevice {
    pub device_id: String,
    pub address: String,
}

/// 诊断页使用的 BLE 状态视图：由 `service.snapshot` 的 `ble` 对象与三个计数派生。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BleView {
    pub state: String,
    pub reason: String,
    pub adapter: Option<String>,
    /// 适配器 MAC（WinRT/BlueZ 读到的本机地址，读不到时为空）。
    pub adapter_address: String,
    /// 蓝牙无线电是否打开；`None` 表示平台没有上报适配器信息（真未知）。
    pub radio_on: Option<bool>,
    pub discoverable: bool,
    pub pairable: bool,
    pub observe: bool,
    pub connect: bool,
    pub serve: bool,
    pub advertise_manufacturer: bool,
    pub advertise_connectable: bool,
    pub extended_advertising: bool,
    pub mtu_hint: Option<u16>,
    pub observed_devices: usize,
    pub authenticated_peers: usize,
    pub clipboard_ready: bool,
    /// 针对已广播序号连续两次 GATT 拉取仍未取得正文的计数。
    pub long_text_refusals: u64,
    /// 通过 WLAN/MessageCenter 成功投递的剪贴板次数。
    pub wlan_deliveries: u64,
    /// 扫描到的 BLE 设备（device_id + 当前地址）。
    pub observed: Vec<BleObservedDevice>,
}

impl BleView {
    /// 从强类型 [`ServiceApiSnapshot`] 构造 BLE 状态视图。
    pub(crate) fn from_typed_snapshot(snapshot: &ServiceApiSnapshot) -> Self {
        use crate::bluetooth::capabilities::{BleCapabilities, BleStatus};
        let (state, reason, adapter, caps) = match &snapshot.ble {
            BleStatus::Unsupported { reason } => (
                "unsupported".to_owned(),
                reason.clone(),
                None,
                BleCapabilities::none(),
            ),
            BleStatus::NotStarted { capabilities } => {
                ("not_started".to_owned(), String::new(), None, *capabilities)
            }
            BleStatus::Running {
                capabilities,
                adapter,
            } => (
                "running".to_owned(),
                String::new(),
                adapter.clone(),
                *capabilities,
            ),
            BleStatus::Failed { error } => (
                "failed".to_owned(),
                error.clone(),
                None,
                BleCapabilities::none(),
            ),
        };
        let adapter_info = snapshot.ble_adapter_info.as_ref();
        Self {
            state,
            reason,
            adapter: adapter.or_else(|| {
                adapter_info
                    .map(|info| info.name.clone())
                    .filter(|name| !name.is_empty())
            }),
            adapter_address: adapter_info
                .map(|info| info.address.clone())
                .unwrap_or_default(),
            radio_on: adapter_info.map(|info| info.powered),
            discoverable: adapter_info.is_some_and(|info| info.discoverable),
            pairable: adapter_info.is_some_and(|info| info.pairable),
            observe: caps.observe,
            connect: caps.connect,
            serve: caps.serve,
            advertise_manufacturer: caps.advertise_manufacturer,
            advertise_connectable: caps.advertise_connectable,
            extended_advertising: caps.extended_advertising,
            mtu_hint: caps.mtu_hint,
            observed_devices: snapshot.ble_observed_devices,
            authenticated_peers: snapshot.ble_authenticated_peers,
            clipboard_ready: snapshot.ble_clipboard_ready,
            long_text_refusals: snapshot.ble_long_text_refusals,
            wlan_deliveries: snapshot.wlan_clipboard_deliveries,
            observed: snapshot
                .ble_observed
                .iter()
                .map(|row| BleObservedDevice {
                    device_id: row.device_id.clone(),
                    address: row.address.clone(),
                })
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn from_snapshot(snapshot: &Value) -> Self {
        let ble = snapshot.get("ble");
        let capabilities = ble.and_then(|value| value.get("capabilities"));
        let flag = |key: &str| {
            capabilities
                .and_then(|caps| caps.get(key))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let adapter_info = snapshot.get("ble_adapter_info");
        let info_str = |key: &str| {
            adapter_info
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let info_flag = |key: &str| {
            adapter_info
                .and_then(|value| value.get(key))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            state: ble
                .and_then(|value| value.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            reason: ble
                .and_then(|value| {
                    value
                        .get("reason")
                        .or_else(|| value.get("error"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned(),
            adapter: ble
                .and_then(|value| value.get("adapter"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let name = info_str("name");
                    (!name.is_empty()).then_some(name)
                }),
            adapter_address: info_str("address"),
            radio_on: adapter_info
                .and_then(|value| value.get("powered"))
                .and_then(Value::as_bool),
            discoverable: info_flag("discoverable"),
            pairable: info_flag("pairable"),
            observe: flag("observe"),
            connect: flag("connect"),
            serve: flag("serve"),
            advertise_manufacturer: flag("advertise_manufacturer"),
            advertise_connectable: flag("advertise_connectable"),
            extended_advertising: flag("extended_advertising"),
            mtu_hint: capabilities
                .and_then(|caps| caps.get("mtu_hint"))
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok()),
            observed_devices: snapshot
                .get("ble_observed_devices")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            authenticated_peers: snapshot
                .get("ble_authenticated_peers")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            clipboard_ready: snapshot
                .get("ble_clipboard_ready")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            long_text_refusals: snapshot
                .get("ble_long_text_refusals")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            wlan_deliveries: snapshot
                .get("wlan_clipboard_deliveries")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            observed: snapshot
                .get("ble_observed")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let device_id = row.get("device_id")?.as_str()?.to_owned();
                            let address = row.get("address")?.as_str()?.to_owned();
                            Some(BleObservedDevice { device_id, address })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// 状态的中文标签（未知状态原样返回）。
    pub fn state_label(&self) -> &str {
        match self.state.as_str() {
            "running" => "运行中",
            "not_started" => "未启动",
            "unsupported" => "平台/硬件不支持",
            "failed" => "启动失败",
            other => other,
        }
    }

    /// 供「复制诊断」使用的机器可读摘要。
    pub fn diagnostic_line(&self) -> String {
        format!(
            "ble.state={} ble.reason={} ble.adapter={} ble.adapter_address={} ble.radio_on={} \
             ble.observe={} ble.connect={} ble.serve={} \
             ble.advertise_manufacturer={} ble.advertise_connectable={} ble.extended_advertising={} \
             ble.mtu_hint={:?} ble.observed={} ble.authenticated={} ble.clipboard_ready={} \
             ble.long_text_refusals={} ble.wlan_clipboard_deliveries={}",
            self.state,
            if self.reason.is_empty() { "-" } else { &self.reason },
            self.adapter.as_deref().unwrap_or("-"),
            if self.adapter_address.is_empty() {
                "-"
            } else {
                &self.adapter_address
            },
            match self.radio_on {
                Some(true) => "on",
                Some(false) => "off",
                None => "-",
            },
            self.observe,
            self.connect,
            self.serve,
            self.advertise_manufacturer,
            self.advertise_connectable,
            self.extended_advertising,
            self.mtu_hint,
            self.observed_devices,
            self.authenticated_peers,
            self.clipboard_ready,
            self.long_text_refusals,
            self.wlan_deliveries,
        )
    }
}

/// 最近一次 P2P 加入尝试（诊断页「上次加入」行）。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct P2pJoinView {
    pub ssid: String,
    /// 结果码：`ok` / `scan_miss` / `auth_failed` / `connect_timeout` / `no_dhcp_lease` / `aborted`
    pub result: String,
    pub elapsed_ms: u64,
    pub error: String,
}

impl P2pJoinView {
    /// 从强类型 [`UiP2pLastJoin`] 构造加入结果视图。
    pub(crate) fn from_typed_snapshot(join: &UiP2pLastJoin) -> Self {
        Self {
            ssid: join.ssid.clone(),
            result: join.result.to_owned(),
            elapsed_ms: join.elapsed_ms,
            error: join.error.clone(),
        }
    }

    #[cfg(test)]
    pub fn from_json(value: &Value) -> Option<Self> {
        let value = value.as_object()?;
        Some(Self {
            ssid: value.get("ssid").and_then(Value::as_str)?.to_owned(),
            result: value
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("aborted")
                .to_owned(),
            elapsed_ms: value.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0),
            error: value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    }

    pub fn succeeded(&self) -> bool {
        self.result == "ok"
    }

    /// 结果为中文短语；`ok` 返回「成功」。
    pub fn result_label(&self) -> &'static str {
        match self.result.as_str() {
            "ok" => "成功",
            "scan_miss" => "未发现网络",
            "auth_failed" => "密钥错误",
            "connect_timeout" => "连接超时",
            "no_dhcp_lease" => "未获取地址",
            _ => "已中止",
        }
    }
}

/// Wi-Fi Direct 能力与运行时状态（诊断页与复制诊断使用）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct P2pView {
    pub state: String,
    pub reason: String,
    pub backend: String,
    pub interface: String,
    pub advertised_medium: bool,
    /// 偏好策略：`auto` / `always` / `never`
    pub preference: String,
    pub wifi_mac: String,
    pub wifi_frequency: u32,
    pub winrt_p2p: bool,
    /// 最近确认过有小米设备与本机在同一局域网（决定是否声明 medium 32）。
    pub lan_peer: bool,
    pub joins: u64,
    pub failures: u64,
    pub last_join: Option<P2pJoinView>,
    /// 无线网卡芯片厂商标识。
    pub vendor: String,
    /// 无线网卡总线类型（如 PCIe / USB）。
    pub bus_type: String,
    /// 无线网卡驱动版本号。
    pub driver_version: String,
    /// `STA + GO` 并发五态能力标识。
    pub sta_go_state: String,
    /// `STA + GC` 并发五态能力标识。
    pub sta_gc_state: String,
    /// 同信道并发（SCC）五态能力标识。
    pub same_channel_state: String,
    /// 跨信道并发（MCC）五态能力标识。
    pub multi_channel_state: String,
    /// 当前活跃通信路径标识。
    pub active_path: String,
    /// 当前生效的网络与直连模式。
    pub wifi_direct_mode: WifiDirectMode,
    /// 主网络保护守卫当前是否健康。
    pub protection_healthy: bool,
    /// 运行期观测到的主网中断次数。
    pub primary_interruptions: u64,
    /// 投屏播放期间是否处于后台无线扫描抑制态。
    pub scan_suppressed: bool,
    /// 最近一次无线网卡两阶段兼容性自检报告。
    pub self_test: WifiSelfTestReport,
}

impl Default for P2pView {
    fn default() -> Self {
        Self {
            state: "unknown".to_owned(),
            reason: String::new(),
            backend: String::new(),
            interface: String::new(),
            advertised_medium: false,
            preference: "auto".to_owned(),
            wifi_mac: String::new(),
            wifi_frequency: 0,
            winrt_p2p: false,
            lan_peer: false,
            joins: 0,
            failures: 0,
            last_join: None,
            vendor: "unknown".to_owned(),
            bus_type: "unknown".to_owned(),
            driver_version: String::new(),
            sta_go_state: "unknown".to_owned(),
            sta_gc_state: "unknown".to_owned(),
            same_channel_state: "unknown".to_owned(),
            multi_channel_state: "unknown".to_owned(),
            active_path: "idle".to_owned(),
            wifi_direct_mode: WifiDirectMode::default(),
            protection_healthy: true,
            primary_interruptions: 0,
            scan_suppressed: false,
            self_test: WifiSelfTestReport {
                phase: WifiSelfTestPhase::Idle,
                stage: 0,
                steps: Vec::new(),
                verification_grade: String::new(),
                primary_interruptions: 0,
                summary: String::new(),
            },
        }
    }
}

impl P2pView {
    /// 从强类型 [`UiP2pSnapshot`] 构造 P2P 诊断视图。
    pub(crate) fn from_typed_snapshot(p2p: &UiP2pSnapshot) -> Self {
        Self {
            state: p2p.state.to_owned(),
            reason: p2p.reason.clone(),
            backend: p2p.backend.to_owned(),
            interface: p2p.interface.clone(),
            advertised_medium: p2p.advertised_medium,
            preference: p2p.preference.to_owned(),
            wifi_mac: p2p.wifi_mac.clone(),
            wifi_frequency: p2p.wifi_frequency,
            winrt_p2p: p2p.winrt_p2p,
            lan_peer: p2p.lan_peer,
            joins: p2p.joins,
            failures: p2p.failures,
            last_join: p2p.last_join.as_ref().map(P2pJoinView::from_typed_snapshot),
            vendor: p2p.vendor.to_owned(),
            bus_type: p2p.bus_type.to_owned(),
            driver_version: p2p.driver_version.clone(),
            sta_go_state: p2p.sta_go_state.to_owned(),
            sta_gc_state: p2p.sta_gc_state.to_owned(),
            same_channel_state: p2p.same_channel_state.to_owned(),
            multi_channel_state: p2p.multi_channel_state.to_owned(),
            active_path: p2p.active_path.to_owned(),
            wifi_direct_mode: p2p.wifi_direct_mode,
            protection_healthy: p2p.protection_healthy,
            primary_interruptions: p2p.primary_interruptions,
            scan_suppressed: p2p.scan_suppressed,
            self_test: p2p.self_test.clone(),
        }
    }

    #[cfg(test)]
    pub fn from_snapshot(snapshot: &Value) -> Self {
        let Some(p2p) = snapshot.get("p2p").filter(|value| value.is_object()) else {
            // 老快照没有这一段：保持 unknown，不能显示成「不支持」。
            return Self::default();
        };
        let string = |key: &str| {
            p2p.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let string_or = |key: &str, fallback: &str| {
            p2p.get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_owned()
        };
        Self {
            state: string_or("state", "unknown"),
            reason: string("reason"),
            backend: string("backend"),
            interface: string("interface"),
            advertised_medium: p2p
                .get("advertised_medium")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            preference: string_or("preference", "auto"),
            wifi_mac: string("wifi_mac"),
            wifi_frequency: p2p
                .get("wifi_frequency")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0),
            winrt_p2p: p2p
                .get("winrt_p2p")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            lan_peer: p2p
                .get("lan_peer")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            joins: p2p.get("joins").and_then(Value::as_u64).unwrap_or(0),
            failures: p2p.get("failures").and_then(Value::as_u64).unwrap_or(0),
            last_join: p2p.get("last_join").and_then(P2pJoinView::from_json),
            vendor: string_or("vendor", "unknown"),
            bus_type: string_or("bus_type", "unknown"),
            driver_version: string("driver_version"),
            sta_go_state: string_or("sta_go_state", "unknown"),
            sta_gc_state: string_or("sta_gc_state", "unknown"),
            same_channel_state: string_or("same_channel_state", "unknown"),
            multi_channel_state: string_or("multi_channel_state", "unknown"),
            active_path: string_or("active_path", "idle"),
            wifi_direct_mode: p2p
                .get("wifi_direct_mode")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default(),
            protection_healthy: p2p
                .get("protection_healthy")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            primary_interruptions: p2p
                .get("primary_interruptions")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            scan_suppressed: p2p
                .get("scan_suppressed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            self_test: p2p
                .get("self_test")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_else(|| WifiSelfTestReport {
                    phase: WifiSelfTestPhase::Idle,
                    stage: 0,
                    steps: Vec::new(),
                    verification_grade: String::new(),
                    primary_interruptions: 0,
                    summary: String::new(),
                }),
        }
    }

    /// 五态无线并发能力中文标签。
    pub fn capability_state_label(state: &str) -> &'static str {
        match state.trim().to_ascii_lowercase().as_str() {
            "verified" => "实测可用",
            "advertised" => "驱动声明支持",
            "unstable" => "不稳定（已降级）",
            "unsupported" => "不支持",
            _ => "未探测",
        }
    }

    /// 核心网络与直连模式的中文标签。
    pub fn direct_mode_label(mode: WifiDirectMode) -> &'static str {
        match mode {
            WifiDirectMode::LanOnly => "仅使用局域网",
            WifiDirectMode::ConcurrentOnly => "智能连接（不断网）",
            WifiDirectMode::AllowSwitch => "允许切换网络",
        }
    }

    /// 芯片厂商与总线类型组合标签（如 `Intel (PCIe)`，不含中点符号）。
    pub fn vendor_bus_label(&self) -> Option<String> {
        let vendor = match self.vendor.trim().to_ascii_lowercase().as_str() {
            "" | "unknown" => None,
            "intel" => Some("Intel"),
            "realtek" => Some("Realtek"),
            "mediatek" => Some("MediaTek"),
            "qualcomm" => Some("Qualcomm"),
            "broadcom" => Some("Broadcom"),
            "apple" => Some("Apple"),
            _ => Some(self.vendor.trim()),
        };
        let bus = match self.bus_type.trim().to_ascii_lowercase().as_str() {
            "" | "unknown" => None,
            "pcie" => Some("PCIe"),
            "usb" => Some("USB"),
            "sdio" => Some("SDIO"),
            "integrated" => Some("集成"),
            _ => Some(self.bus_type.trim()),
        };
        match (vendor, bus) {
            (Some(v), Some(b)) => Some(format!("{v} ({b})")),
            (Some(v), None) => Some(v.to_owned()),
            (None, Some(b)) => Some(b.to_owned()),
            (None, None) => None,
        }
    }

    /// 当前通信路径的中文标签。
    pub fn active_path_label(&self) -> &'static str {
        match self.active_path.trim().to_ascii_lowercase().as_str() {
            "lan" | "wlan" => "局域网",
            "sta_go" | "virtual_go" | "concurrent_go" => "并发直连 (STA + GO)",
            "sta_gc" | "concurrent_gc" => "并发直连 (STA + GC)",
            "ble" => "蓝牙",
            "legacy_switch" | "switch_wifi" => "切网直连",
            _ => "空闲",
        }
    }

    /// 两阶段自检验证分级中文标签（区分 `LocalGoVerified` 与 `Verified`）。
    pub fn self_test_grade_label(&self) -> &'static str {
        match self.self_test.verification_grade.as_str() {
            "Verified" => "完整业务实测通过 (Verified)",
            "LocalGoVerified" => "本机并发建组就绪 (LocalGoVerified)",
            "Stage1Ready" => "静态环境检查通过",
            "Unstable" => "主网异常已降级 (Unstable)",
            "Cancelled" => "已取消",
            "Failed" => "检测未通过",
            _ => match self.self_test.phase {
                WifiSelfTestPhase::Idle => "未执行",
                WifiSelfTestPhase::RunningStage1 => "正在执行基础静态检测",
                WifiSelfTestPhase::Stage1Ready => "静态环境检查通过",
                WifiSelfTestPhase::RunningStage2 => "正在执行受控并发实测",
                WifiSelfTestPhase::Completed => "已完成",
                WifiSelfTestPhase::Cancelled => "已取消",
                WifiSelfTestPhase::Failed => "检测未通过",
            },
        }
    }

    pub fn state_label(&self) -> &str {
        match self.state.as_str() {
            "ready" => "后端可用",
            "unsupported" => "平台/硬件不支持",
            "failed" => "探测失败",
            _ => "未探测",
        }
    }

    pub fn is_ready(&self) -> bool {
        self.state == "ready"
    }

    pub fn backend_label(&self) -> String {
        match self.backend.as_str() {
            "wlanapi" => "wlanapi".to_owned(),
            "nmcli" => "NetworkManager".to_owned(),
            "nl80211" => "nl80211".to_owned(),
            "corewlan" => "CoreWLAN".to_owned(),
            _ => "—".to_owned(),
        }
    }

    pub fn preference_label(&self) -> &'static str {
        match self.preference.as_str() {
            "always" => "始终",
            "never" => "从不",
            _ => "自动（同网不升级）",
        }
    }

    /// 「声明 P2P 介质」行的取值，附带不声明的原因。
    pub fn advertised_medium_label(&self) -> String {
        if self.advertised_medium {
            return "是".to_owned();
        }
        match self.state.as_str() {
            _ if self.preference == "never" => "否（已禁用）".to_owned(),
            "unsupported" => "否（平台不支持）".to_owned(),
            "failed" => "否（探测失败）".to_owned(),
            "ready" if self.preference == "auto" && self.lan_peer => {
                "否（同网直连）".to_owned()
            }
            "ready" if self.preference == "auto" => "否".to_owned(),
            "ready" => "否".to_owned(),
            _ => "否（未探测）".to_owned(),
        }
    }

    /// `5 GHz（信道 149）`；未知时 `—`。
    pub fn channel_label(&self) -> String {
        let mhz = self.wifi_frequency;
        if mhz < 2400 {
            return "—".to_owned();
        }
        if mhz == 2484 {
            return "2.4 GHz（信道 14）".to_owned();
        }
        if (2412..2500).contains(&mhz) {
            let channel = (mhz - 2412) / 5 + 1;
            return format!("2.4 GHz（信道 {channel}）");
        }
        if (2400..2412).contains(&mhz) {
            return format!("2.4 GHz（{mhz} MHz）");
        }
        if (5950..7125).contains(&mhz) {
            let channel = (mhz - 5950) / 5;
            return format!("6 GHz（信道 {channel}）");
        }
        if (5000..5900).contains(&mhz) {
            let channel = (mhz - 5000) / 5;
            return format!("5 GHz（信道 {channel}）");
        }
        format!("{mhz} MHz")
    }

    /// 「上次加入」行的取值。
    pub fn last_join_label(&self) -> String {
        let Some(join) = self.last_join.as_ref() else {
            return "未发生".to_owned();
        };
        let ssid = truncate_chars(&join.ssid, 24);
        let seconds = join.elapsed_ms as f64 / 1000.0;
        if join.succeeded() {
            format!("{ssid} 成功（{seconds:.1} s）")
        } else {
            format!("{ssid} {}（{seconds:.1} s）", join.result_label())
        }
    }

    /// 「加入统计」行的取值。
    pub fn join_stats_label(&self) -> String {
        // 计数在“开始”和“结束”各写一次，正在进行的尝试不能算成功，因此报
        // 尝试/失败而不是成功/失败。
        format!("尝试 {} / 失败 {}", self.joins, self.failures)
    }

    /// 供「复制诊断」使用的机器可读摘要（单行，缺值 `-`）。
    pub fn diagnostic_line(&self) -> String {
        let last_join = match self.last_join.as_ref() {
            Some(join) => format!("{}/{}ms", join.result, join.elapsed_ms),
            None => "-".to_owned(),
        };
        let last_ssid = self
            .last_join
            .as_ref()
            .map(|join| join.ssid.as_str())
            .unwrap_or("-");
        let last_error = self
            .last_join
            .as_ref()
            .map(|join| join.error.as_str())
            .unwrap_or("")
            .trim();
        let mode = match self.wifi_direct_mode {
            WifiDirectMode::LanOnly => "lan_only",
            WifiDirectMode::ConcurrentOnly => "concurrent_only",
            WifiDirectMode::AllowSwitch => "allow_switch",
        };
        let self_test_grade = if self.self_test.verification_grade.is_empty() {
            "-"
        } else {
            self.self_test.verification_grade.as_str()
        };
        format!(
            "p2p.state={} p2p.reason=\"{}\" p2p.backend={} p2p.interface=\"{}\" p2p.advertised_medium={} \
             p2p.preference={} p2p.mode={} p2p.vendor={} p2p.bus={} p2p.sta_go={} p2p.sta_gc={} \
             p2p.scc={} p2p.mcc={} p2p.active_path={} p2p.protection_healthy={} \
             p2p.primary_interruptions={} p2p.scan_suppressed={} p2p.self_test_grade={} \
             p2p.lan_peer={} p2p.wifi_mac={} p2p.freq={} p2p.winrt_p2p={} \
             p2p.joins={} p2p.failures={} p2p.last_join={} p2p.last_ssid=\"{}\" p2p.error=\"{}\"",
            self.state,
            if self.reason.is_empty() {
                "-"
            } else {
                &self.reason
            },
            if self.backend.is_empty() {
                "-"
            } else {
                &self.backend
            },
            if self.interface.is_empty() {
                "-"
            } else {
                &self.interface
            },
            self.advertised_medium,
            self.preference,
            mode,
            if self.vendor.is_empty() {
                "-"
            } else {
                &self.vendor
            },
            if self.bus_type.is_empty() {
                "-"
            } else {
                &self.bus_type
            },
            if self.sta_go_state.is_empty() {
                "-"
            } else {
                &self.sta_go_state
            },
            if self.sta_gc_state.is_empty() {
                "-"
            } else {
                &self.sta_gc_state
            },
            if self.same_channel_state.is_empty() {
                "-"
            } else {
                &self.same_channel_state
            },
            if self.multi_channel_state.is_empty() {
                "-"
            } else {
                &self.multi_channel_state
            },
            if self.active_path.is_empty() {
                "-"
            } else {
                &self.active_path
            },
            self.protection_healthy,
            self.primary_interruptions,
            self.scan_suppressed,
            self_test_grade,
            self.lan_peer,
            if self.wifi_mac.is_empty() {
                "-"
            } else {
                &self.wifi_mac
            },
            if self.wifi_frequency == 0 {
                "-".to_owned()
            } else {
                self.wifi_frequency.to_string()
            },
            self.winrt_p2p,
            self.joins,
            self.failures,
            last_join,
            if last_ssid.is_empty() { "-" } else { last_ssid },
            if last_error.is_empty() { "-" } else { last_error },
        )
    }
}

/// 诊断页与互传页使用的 Windows 防火墙入站状态视图。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FirewallView {
    pub supported: bool,
    pub probe_ok: bool,
    pub private_allowed: bool,
    pub public_allowed: bool,
    pub summary: String,
}

impl FirewallView {
    /// 从平台层只读探测快照构造应用视图。
    pub(crate) fn from_profile(profile: crate::platform::firewall::FirewallProfileSnapshot) -> Self {
        Self {
            supported: profile.supported,
            probe_ok: profile.probe_ok,
            private_allowed: profile.private_allowed,
            public_allowed: profile.public_allowed,
            summary: profile.summary,
        }
    }

    /// 返回当前是否需要提示用户执行一键放行。
    pub fn needs_remediation(&self) -> bool {
        self.supported && self.probe_ok && (!self.private_allowed || !self.public_allowed)
    }

    /// 面向诊断页的中文状态标签。
    pub fn status_label(&self) -> &'static str {
        if !self.supported {
            "不适用"
        } else if !self.probe_ok {
            "探测失败"
        } else if self.private_allowed && self.public_allowed {
            "已放行"
        } else if !self.private_allowed && !self.public_allowed {
            "专用/公用均未放行"
        } else if !self.public_allowed {
            "公用网络未放行"
        } else {
            "专用网络未放行"
        }
    }

    /// 当存在未放行的入站配置文件时，返回面向用户的中文原因提示。
    pub fn remediation_warning(&self) -> Option<&'static str> {
        if !self.needs_remediation() {
            return None;
        }
        Some(
            "Windows 防火墙尚未放行本程序入站规则：Wi-Fi Direct 虚拟网卡默认划归「公用网络」，拦截入站端口会导致文件互传与投屏等待约 20 秒后超时",
        )
    }

    /// 供「复制诊断」使用的机器可读摘要（单行，不包含敏感路径）。
    pub fn diagnostic_line(&self) -> String {
        format!(
            "firewall.supported={} firewall.probe_ok={} firewall.private_allowed={} firewall.public_allowed={}",
            self.supported, self.probe_ok, self.private_allowed, self.public_allowed
        )
    }
}

/// 按字符（而非字节）截断，避免切坏多字节字符。
fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut truncated: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}
