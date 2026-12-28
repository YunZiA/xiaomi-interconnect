//! 无线网卡并发能力画像、网络直连模式、脱敏硬件指纹与跨平台硬件/nl80211 解析原语。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 核心网络与直连连接模式（单一事实源，三选一互斥）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiDirectMode {
    /// 仅使用现有局域网：不建任何 P2P，文件互传不回退 BLE GATT；轻量蓝牙业务照常。
    LanOnly,
    /// 智能连接（默认推荐）：优先局域网，支持时启用不切主网的并发直连与 BLE，严禁自动切走主 Wi-Fi。
    #[default]
    ConcurrentOnly,
    /// 允许切换网络：局域网与并发直连均不可用时，允许临时切入手机直连网络并在结束后恢复原网。
    AllowSwitch,
}

impl WifiDirectMode {
    /// 返回供日志与配置展示的小写标识符。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LanOnly => "lan_only",
            Self::ConcurrentOnly => "concurrent_only",
            Self::AllowSwitch => "allow_switch",
        }
    }

    /// 判断当前直连模式在给定动作是否打断原主 Wi-Fi 的前提下是否允许执行该 P2P 动作。
    pub fn permits_action(self, switches_primary_wifi: bool) -> bool {
        match self {
            Self::LanOnly => false,
            Self::ConcurrentOnly => !switches_primary_wifi,
            Self::AllowSwitch => true,
        }
    }
}

/// 与 `WifiDirectMode` 严格正交的高级网络体验调节项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkAdvancedSettings {
    /// 即使硬件支持并发直连，同局域网时仍优先走现有路由器局域网（默认 `true`）。
    pub prefer_lan_when_concurrent: bool,
    /// 文件互传根据主网排队延迟与重传自动限速，保护日常上网体验（默认 `true`）。
    pub adaptive_rate_limit: bool,
    /// 投屏播放期间优先保障投屏并自动抑制文件互传与后台无线扫描（默认 `true`）。
    pub prioritize_mirror: bool,
}

impl Default for NetworkAdvancedSettings {
    fn default() -> Self {
        Self {
            prefer_lan_when_concurrent: true,
            adaptive_rate_limit: true,
            prioritize_mirror: true,
        }
    }
}

/// 具体 P2P 物理动作类别，用于动作级判断是否会打断当前主 Wi-Fi 连接。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum P2pAction {
    /// 在本机独立虚拟网卡上建立 Autonomous GO 组（不切换主 STA）。
    HostAutonomousGo,
    /// 通过独立虚拟 P2P 客户端接口加入对端 GO 组（不切换主 STA）。
    JoinConcurrentGc,
    /// 复用主无线网卡以 Legacy STA 方式切换加入手机 GO（可能中断主 Wi-Fi）。
    JoinLegacySwitchSta,
}

/// 无线网卡芯片厂商分类（由免提权 PCI/USB/SDIO Vendor ID 归类，不依赖本地化名称）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiVendor {
    Intel,
    Realtek,
    MediaTek,
    Qualcomm,
    Broadcom,
    Apple,
    #[default]
    Unknown,
}

impl WifiVendor {
    /// 返回供日志与序列化使用的小写厂商标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intel => "intel",
            Self::Realtek => "realtek",
            Self::MediaTek => "mediatek",
            Self::Qualcomm => "qualcomm",
            Self::Broadcom => "broadcom",
            Self::Apple => "apple",
            Self::Unknown => "unknown",
        }
    }

    /// 返回面向诊断界面展示的规范厂商名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Intel => "Intel",
            Self::Realtek => "Realtek",
            Self::MediaTek => "MediaTek",
            Self::Qualcomm => "Qualcomm",
            Self::Broadcom => "Broadcom",
            Self::Apple => "Apple",
            Self::Unknown => "未知厂商",
        }
    }

    /// 将 PCI / USB 标准 Vendor ID 映射为芯片厂商枚举。
    pub fn from_vendor_id(vid: u16) -> Self {
        match vid {
            0x8086 => Self::Intel,
            0x10EC | 0x0BDA => Self::Realtek,
            0x14C3 | 0x0E8D => Self::MediaTek,
            0x17CB | 0x168C | 0x05C6 => Self::Qualcomm,
            0x14E4 | 0x0A5C => Self::Broadcom,
            0x106B => Self::Apple,
            _ => Self::Unknown,
        }
    }
}

/// 无线网卡物理总线类型，用于区分内置 PCIe 网卡与外接 USB 无线适配器。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiBusType {
    Pcie,
    Usb,
    Sdio,
    Integrated,
    #[default]
    Unknown,
}

impl WifiBusType {
    /// 返回供日志与指纹计算使用的小写总线类型标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pcie => "pcie",
            Self::Usb => "usb",
            Self::Sdio => "sdio",
            Self::Integrated => "integrated",
            Self::Unknown => "unknown",
        }
    }

    /// 返回面向诊断界面展示的总线类型名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Pcie => "PCIe",
            Self::Usb => "USB",
            Self::Sdio => "SDIO",
            Self::Integrated => "内置集成",
            Self::Unknown => "未知总线",
        }
    }
}

/// 无线工作频段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiBand {
    Band24Ghz,
    Band5Ghz,
    Band6Ghz,
}

impl WifiBand {
    /// 根据中心频率（MHz）推导所属频段；未知或非法频率返回 `None`。
    pub fn from_frequency_mhz(freq: u32) -> Option<Self> {
        match freq {
            2400..=2500 => Some(Self::Band24Ghz),
            4900..=5900 => Some(Self::Band5Ghz),
            5925..=7125 => Some(Self::Band6Ghz),
            _ => None,
        }
    }

    /// 判断给定 5 GHz 中心频率是否落入 UNII-2 / UNII-2e DFS 雷达检测信道范围。
    pub fn is_dfs_frequency_mhz(freq: u32) -> bool {
        (5250..=5330).contains(&freq) || (5490..=5730).contains(&freq)
    }
}

/// 单项并发能力的五级可信状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    /// 无法确定硬件或驱动是否支持：默认优先局域网，不盲目建组。
    #[default]
    Unknown,
    /// 硬件、驱动或系统明确不支持：直接跳过该路径。
    Unsupported,
    /// 系统 API 或驱动声明支持，但尚未在本机完成真机闭环验证：允许在主网保护下受控探测。
    Advertised,
    /// 本机已实际完成并发建组、业务通信且主网络零中断：优先启用。
    Verified,
    /// 本机实测曾触发主网断开、默认路由被抢占或连续异常：短期熔断暂停。
    Unstable,
}

impl CapabilityState {
    /// 返回供日志与诊断输出的小写状态名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Unsupported => "unsupported",
            Self::Advertised => "advertised",
            Self::Verified => "verified",
            Self::Unstable => "unstable",
        }
    }

    /// 当前能力状态是否允许执行不切主网的并发直连（仅 `Advertised` 与 `Verified` 放行）。
    pub fn is_usable_for_concurrent(self) -> bool {
        matches!(self, Self::Advertised | Self::Verified)
    }
}

/// 当前物理无线网卡及驱动的并发能力画像。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiConcurrencyCapabilities {
    pub vendor: WifiVendor,
    pub vendor_id: Option<u16>,
    pub device_id: Option<u16>,
    pub bus_type: WifiBusType,
    pub driver_version: Option<String>,
    pub os_version: Option<String>,
    /// 经 SHA-256 脱敏处理的无线网卡硬件指纹，不含明文 MAC/SSID。
    pub adapter_fingerprint: String,
    pub sta_go: CapabilityState,
    pub sta_gc: CapabilityState,
    pub dual_sta: CapabilityState,
    pub same_channel: CapabilityState,
    pub multi_channel: CapabilityState,
    pub bands: Vec<WifiBand>,
    /// 驱动未公开同时工作信道上限时为 `None`。
    pub max_concurrent_channels: Option<u8>,
}

/// 本机兼容性记录的验证等级，严格区分无手机参与的本地建组自检与完整业务闭环验证。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterVerificationLevel {
    /// 尚未完成任何受控并发实测。
    #[default]
    None,
    /// 仅完成无手机参与的本机虚拟 GO 建组与主网保持自检；不得直接将能力标为 `Verified`。
    LocalGoVerified,
    /// 已与已认证对端完成直连业务通信且主网中断次数为 0。
    Verified,
}

/// 脱敏的本机无线网卡兼容性运行记录（经 `HostAdapter` 回调持久化，不含 MAC/SSID）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterCompatibilityRecord {
    pub adapter_fingerprint: String,
    pub vendor: WifiVendor,
    pub bus_type: WifiBusType,
    pub driver_version: Option<String>,
    pub os_version: String,
    pub band: Option<WifiBand>,
    pub sta_go_state: CapabilityState,
    pub sta_gc_state: CapabilityState,
    /// GO 角色独立验证等级（与 GC 解耦）。
    pub sta_go_verification_level: AdapterVerificationLevel,
    /// GC 角色独立验证等级（与 GO 解耦）。
    pub sta_gc_verification_level: AdapterVerificationLevel,
    /// GO 角色独立连续异常次数（用于独立指数退避）。
    pub sta_go_consecutive_failures: u32,
    /// GC 角色独立连续异常次数（用于独立指数退避）。
    pub sta_gc_consecutive_failures: u32,
    /// GO 角色独立熔断冷却截止时间戳（Unix 毫秒）。
    pub sta_go_cooldown_until_unix_ms: Option<u64>,
    /// GC 角色独立熔断冷却截止时间戳（Unix 毫秒）。
    pub sta_gc_cooldown_until_unix_ms: Option<u64>,
    /// 面向展示与向后兼容的汇总验证等级（由 GO/GC 独立等级派生）。
    pub verification_level: AdapterVerificationLevel,
    pub consecutive_successes: u32,
    pub consecutive_failures: u32,
    pub primary_interruptions: u32,
    /// 面向旧版本兼容的汇总冷却截止时间戳（实际熔断恢复以各角色独立时间戳为准）。
    pub cooldown_until_unix_ms: Option<u64>,
    pub updated_at_unix_ms: u64,
}

/// 从 Windows PnP `DEVPKEY_Device_HardwareIds` 字符串列表中提取厂商、Vendor/Device ID 与总线类型。
pub fn parse_windows_pnp_hardware_ids(
    ids: &[String],
) -> (WifiVendor, Option<u16>, Option<u16>, WifiBusType) {
    let mut vendor_id: Option<u16> = None;
    let mut device_id: Option<u16> = None;
    let mut bus_type = WifiBusType::Unknown;

    for raw in ids {
        let upper = raw.trim().to_ascii_uppercase();
        if upper.is_empty() {
            continue;
        }
        let detected_bus = if upper.starts_with("PCI\\") {
            WifiBusType::Pcie
        } else if upper.starts_with("USB\\") {
            WifiBusType::Usb
        } else if upper.starts_with("SD\\") || upper.starts_with("SDIO\\") {
            WifiBusType::Sdio
        } else if upper.starts_with("ACPI\\")
            || upper.starts_with("CNVI\\")
            || upper.starts_with("SWD\\")
        {
            WifiBusType::Integrated
        } else {
            WifiBusType::Unknown
        };
        if bus_type == WifiBusType::Unknown && detected_bus != WifiBusType::Unknown {
            bus_type = detected_bus;
        }
        if vendor_id.is_none() {
            vendor_id = extract_pnp_hex_token(&upper, "VEN_")
                .or_else(|| extract_pnp_hex_token(&upper, "VID_"));
        }
        if device_id.is_none() {
            device_id = extract_pnp_hex_token(&upper, "DEV_")
                .or_else(|| extract_pnp_hex_token(&upper, "PID_"));
        }
        if vendor_id.is_some() && device_id.is_some() && bus_type != WifiBusType::Unknown {
            break;
        }
    }

    let vendor = vendor_id.map_or(WifiVendor::Unknown, WifiVendor::from_vendor_id);
    (vendor, vendor_id, device_id, bus_type)
}

fn extract_pnp_hex_token(upper: &str, prefix: &str) -> Option<u16> {
    let start = upper.find(prefix)? + prefix.len();
    let hex_part = upper.get(start..start + 4)?;
    u16::from_str_radix(hex_part, 16).ok()
}

/// 解析 Linux sysfs 中的十六进制设备标识文件（如 `"0x8086\n"`）。
pub fn parse_sysfs_hex_id(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u16::from_str_radix(stripped, 16).ok()
}

/// 将 Linux sysfs `device/subsystem` 名称（或路径）归类为物理总线类型。
pub fn classify_linux_subsystem(subsystem_name: &str) -> WifiBusType {
    let leaf = subsystem_name
        .trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match leaf.as_str() {
        "pci" | "pcie" => WifiBusType::Pcie,
        "usb" => WifiBusType::Usb,
        "sdio" | "mmc" => WifiBusType::Sdio,
        "platform" | "acpi" | "of" => WifiBusType::Integrated,
        _ => WifiBusType::Unknown,
    }
}

/// 计算脱敏的无线网卡硬件指纹（SHA-256 十六进制摘要），不包含明文 MAC、SSID 或用户路径。
pub fn desensitized_adapter_fingerprint(
    vendor_id: Option<u16>,
    device_id: Option<u16>,
    bus_type: WifiBusType,
    interface_salt: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"xiaomi-interconnect:adapter:v1|");
    if let Some(vid) = vendor_id {
        hasher.update(format!("{vid:04x}"));
    } else {
        hasher.update(b"none");
    }
    hasher.update(b"|");
    if let Some(did) = device_id {
        hasher.update(format!("{did:04x}"));
    } else {
        hasher.update(b"none");
    }
    hasher.update(b"|");
    hasher.update(bus_type.as_str().as_bytes());
    hasher.update(b"|");
    hasher.update(interface_salt.trim().as_bytes());
    hex::encode(hasher.finalize())
}

/// 计算仅限进程内比对的 Wi-Fi 关联身份指纹（SHA-256），用于识别用户手动切换 Wi-Fi 而不暴露明文 SSID。
///
/// 仅包含接口标识与无线关联身份（如 SSID/BSSID/Profile），绝不混入默认网关等动态路由健康状态，
/// 避免 P2P 建组导致默认路由消失或变更时被误判为用户主动换网。
/// 当 `network_token` 为空（未关联或掉线瞬间丢失 SSID）时返回全零哨兵值 `[0u8; 32]`。
pub fn compute_network_fingerprint(interface: &str, network_token: &str) -> [u8; 32] {
    let token = network_token.trim();
    if token.is_empty() {
        return [0u8; 32];
    }
    let mut hasher = Sha256::new();
    hasher.update(b"xiaomi-interconnect:network:v2|");
    hasher.update(interface.trim().as_bytes());
    hasher.update(b"|");
    hasher.update(token.as_bytes());
    hasher.finalize().into()
}

/// 解析后的 Linux `nl80211` `NL80211_ATTR_INTERFACE_COMBINATIONS` 单条并发组合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Nl80211InterfaceCombination {
    pub max_interfaces: u16,
    pub num_different_channels: u8,
    /// 每条 limit 约束的 `(最大接口数, 支持接口类型位掩码)`，其中第 `iftype` 位为 `1u32 << iftype`。
    pub limits: Vec<(u16, u32)>,
}

const NLA_TYPE_MASK: u16 = 0x3FFF;
const NL80211_IFACE_COMB_LIMITS: u16 = 1;
const NL80211_IFACE_COMB_MAXNUM: u16 = 2;
const NL80211_IFACE_COMB_NUM_CHANNELS: u16 = 4;
const NL80211_IFACE_LIMIT_MAX: u16 = 1;
const NL80211_IFACE_LIMIT_TYPES: u16 = 2;

const NL80211_IFTYPE_STATION: u32 = 2;
const NL80211_IFTYPE_AP: u32 = 3;
const NL80211_IFTYPE_P2P_CLIENT: u32 = 8;
#[cfg(test)]
const NL80211_IFTYPE_P2P_GO: u32 = 9;
const NL80211_IFTYPE_P2P_DEVICE: u32 = 10;

fn iter_nlattrs(mut payload: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if payload.len() < 4 {
            return None;
        }
        let nla_len = u16::from_ne_bytes([payload[0], payload[1]]) as usize;
        let nla_type = u16::from_ne_bytes([payload[2], payload[3]]) & NLA_TYPE_MASK;
        if nla_len < 4 || nla_len > payload.len() {
            payload = &[];
            return None;
        }
        let value = &payload[4..nla_len];
        let aligned = (nla_len + 3) & !3;
        payload = if aligned <= payload.len() {
            &payload[aligned..]
        } else {
            &[]
        };
        Some((nla_type, value))
    })
}

fn parse_nla_u32(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(u32::from_ne_bytes(arr))
}

/// 解析原始 `NL80211_ATTR_INTERFACE_COMBINATIONS` 嵌套 Netlink 属性字节流。
pub fn parse_nl80211_interface_combinations(nla_payload: &[u8]) -> Vec<Nl80211InterfaceCombination> {
    let mut combos = Vec::new();
    for (_idx, comb_bytes) in iter_nlattrs(nla_payload) {
        let mut combo = Nl80211InterfaceCombination::default();
        for (attr_type, attr_val) in iter_nlattrs(comb_bytes) {
            match attr_type {
                NL80211_IFACE_COMB_MAXNUM => {
                    if let Some(val) = parse_nla_u32(attr_val) {
                        combo.max_interfaces = u16::try_from(val).unwrap_or(u16::MAX);
                    }
                }
                NL80211_IFACE_COMB_NUM_CHANNELS => {
                    if let Some(val) = parse_nla_u32(attr_val) {
                        combo.num_different_channels = u8::try_from(val).unwrap_or(u8::MAX);
                    }
                }
                NL80211_IFACE_COMB_LIMITS => {
                    for (_limit_idx, limit_bytes) in iter_nlattrs(attr_val) {
                        let mut limit_max: u16 = 0;
                        let mut types_mask: u32 = 0;
                        for (l_type, l_val) in iter_nlattrs(limit_bytes) {
                            match l_type {
                                NL80211_IFACE_LIMIT_MAX => {
                                    if let Some(v) = parse_nla_u32(l_val) {
                                        limit_max = u16::try_from(v).unwrap_or(u16::MAX);
                                    }
                                }
                                NL80211_IFACE_LIMIT_TYPES => {
                                    for (iftype, _) in iter_nlattrs(l_val) {
                                        if (iftype as u32) < 32 {
                                            types_mask |= 1u32 << (iftype as u32);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if limit_max > 0 && types_mask != 0 {
                            combo.limits.push((limit_max, types_mask));
                        }
                    }
                }
                _ => {}
            }
        }
        if combo.max_interfaces > 0 || !combo.limits.is_empty() {
            combos.push(combo);
        }
    }
    combos
}

impl Nl80211InterfaceCombination {
    /// 每个角色占一个接口。同一 limit 内的类型共享额度，双 managed 也要扣两次。
    fn supports(&self, roles: &[u32]) -> bool {
        if usize::from(self.max_interfaces) < roles.len() {
            return false;
        }
        let mut covered = 0;
        for &(max, types) in &self.limits {
            let used = roles.iter().filter(|&&role| types & role != 0).count();
            if used > usize::from(max) {
                return false;
            }
            covered |= types;
        }
        roles.iter().all(|&role| covered & role != 0)
    }
}

impl WifiConcurrencyCapabilities {
    /// 仅推导 Linux 驱动可执行的并发动作与信道上限，硬件标识与频段由探测端补充。
    /// `can_create_interface` 表示有权直接创建 AP 或第二个 managed 接口；原生入组独立判断。
    pub fn from_linux_combinations(
        combos: &[Nl80211InterfaceCombination],
        can_create_interface: bool,
        native_available: bool,
    ) -> Self {
        let sta = 1 << NL80211_IFTYPE_STATION;
        let ap = 1 << NL80211_IFTYPE_AP;
        let client = 1 << NL80211_IFTYPE_P2P_CLIENT;
        let device = 1 << NL80211_IFTYPE_P2P_DEVICE;
        let channels_for = |roles: &[u32]| {
            combos
                .iter()
                .filter(|combo| combo.supports(roles))
                .map(|combo| combo.num_different_channels)
                .max()
        };

        // 建组实际创建 __ap，单独的 P2P_GO 声明不能替代 AP。入组优先沿用双 managed。
        let go = can_create_interface.then(|| channels_for(&[sta, ap])).flatten();
        let managed = can_create_interface.then(|| channels_for(&[sta, sta])).flatten();
        let gc = match managed {
            None if native_available => channels_for(&[sta, client, device]),
            _ => managed,
        };
        // 信道字段由建组与入组共用，只公布各可用动作都能满足的上限。
        // 组合中的 0 表示没有给出上限，不能借用另一动作的多信道声明。
        let channels = go.into_iter().chain(gc).min();
        let advertised = |supported| {
            if supported {
                CapabilityState::Advertised
            } else {
                CapabilityState::Unsupported
            }
        };
        Self {
            sta_go: advertised(go.is_some()),
            sta_gc: advertised(gc.is_some()),
            dual_sta: advertised(managed.is_some()),
            same_channel: advertised(channels.is_some()),
            multi_channel: advertised(channels.is_some_and(|n| n >= 2)),
            max_concurrent_channels: channels.filter(|&n| n > 0),
            ..Default::default()
        }
    }
}

/// 根据 Linux `nl80211` 接口组合推导 `(sta_go, sta_gc, same_channel, multi_channel, max_concurrent_channels)`。
///
/// 保留仅使用 AP 与双 managed 的调用语义。原生入组需另用
/// [`WifiConcurrencyCapabilities::from_linux_combinations`] 提供后端就绪状态。
/// 组合列表为空时保守返回全 `Unknown` 与 `None`。
pub fn derive_linux_concurrency_from_combinations(
    combos: &[Nl80211InterfaceCombination],
) -> (
    CapabilityState,
    CapabilityState,
    CapabilityState,
    CapabilityState,
    Option<u8>,
) {
    if combos.is_empty() {
        return (
            CapabilityState::Unknown,
            CapabilityState::Unknown,
            CapabilityState::Unknown,
            CapabilityState::Unknown,
            None,
        );
    }

    let caps = WifiConcurrencyCapabilities::from_linux_combinations(combos, true, false);

    (
        caps.sta_go,
        caps.sta_gc,
        caps.same_channel,
        caps.multi_channel,
        caps.max_concurrent_channels,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_nla(nla_type: u16, payload: &[u8]) -> Vec<u8> {
        let len = (4 + payload.len()) as u16;
        let mut out = Vec::with_capacity((len as usize + 3) & !3);
        out.extend_from_slice(&len.to_ne_bytes());
        out.extend_from_slice(&nla_type.to_ne_bytes());
        out.extend_from_slice(payload);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    #[test]
    fn vendor_and_pnp_hardware_id_parsing_covers_all_major_vendors() {
        assert_eq!(WifiVendor::from_vendor_id(0x8086), WifiVendor::Intel);
        assert_eq!(WifiVendor::from_vendor_id(0x10EC), WifiVendor::Realtek);
        assert_eq!(WifiVendor::from_vendor_id(0x0BDA), WifiVendor::Realtek);
        assert_eq!(WifiVendor::from_vendor_id(0x14C3), WifiVendor::MediaTek);
        assert_eq!(WifiVendor::from_vendor_id(0x0E8D), WifiVendor::MediaTek);
        assert_eq!(WifiVendor::from_vendor_id(0x17CB), WifiVendor::Qualcomm);
        assert_eq!(WifiVendor::from_vendor_id(0x168C), WifiVendor::Qualcomm);
        assert_eq!(WifiVendor::from_vendor_id(0x05C6), WifiVendor::Qualcomm);
        assert_eq!(WifiVendor::from_vendor_id(0x14E4), WifiVendor::Broadcom);
        assert_eq!(WifiVendor::from_vendor_id(0x0A5C), WifiVendor::Broadcom);
        assert_eq!(WifiVendor::from_vendor_id(0x106B), WifiVendor::Apple);
        assert_eq!(WifiVendor::from_vendor_id(0x9999), WifiVendor::Unknown);

        let intel_ids = vec![
            "PCI\\VEN_8086&DEV_2725&SUBSYS_00248086&REV_1A".into(),
            "PCI\\VEN_8086&DEV_2725".into(),
        ];
        assert_eq!(
            parse_windows_pnp_hardware_ids(&intel_ids),
            (WifiVendor::Intel, Some(0x8086), Some(0x2725), WifiBusType::Pcie)
        );

        let usb_realtek = vec!["USB\\VID_0BDA&PID_B812&REV_0210".into()];
        assert_eq!(
            parse_windows_pnp_hardware_ids(&usb_realtek),
            (
                WifiVendor::Realtek,
                Some(0x0BDA),
                Some(0xB812),
                WifiBusType::Usb
            )
        );
    }

    #[test]
    fn sysfs_and_band_helpers_handle_boundaries() {
        assert_eq!(parse_sysfs_hex_id("0x14c3\n"), Some(0x14C3));
        assert_eq!(parse_sysfs_hex_id("0X8086"), Some(0x8086));
        assert_eq!(parse_sysfs_hex_id("invalid"), None);

        assert_eq!(classify_linux_subsystem("../../../bus/pci"), WifiBusType::Pcie);
        assert_eq!(classify_linux_subsystem("usb"), WifiBusType::Usb);
        assert_eq!(classify_linux_subsystem("sdio"), WifiBusType::Sdio);
        assert_eq!(classify_linux_subsystem("platform"), WifiBusType::Integrated);
        assert_eq!(classify_linux_subsystem("other"), WifiBusType::Unknown);

        assert_eq!(WifiBand::from_frequency_mhz(2437), Some(WifiBand::Band24Ghz));
        assert_eq!(WifiBand::from_frequency_mhz(5745), Some(WifiBand::Band5Ghz));
        assert_eq!(WifiBand::from_frequency_mhz(6115), Some(WifiBand::Band6Ghz));
        assert_eq!(WifiBand::from_frequency_mhz(0), None);

        assert!(!WifiBand::is_dfs_frequency_mhz(5180));
        assert!(!WifiBand::is_dfs_frequency_mhz(5240));
        assert!(WifiBand::is_dfs_frequency_mhz(5260));
        assert!(WifiBand::is_dfs_frequency_mhz(5500));
        assert!(WifiBand::is_dfs_frequency_mhz(5720));
        assert!(!WifiBand::is_dfs_frequency_mhz(5745));
    }

    #[test]
    fn fingerprints_are_deterministic_and_desensitized() {
        let fp1 = desensitized_adapter_fingerprint(
            Some(0x8086),
            Some(0x2725),
            WifiBusType::Pcie,
            "fixture-salt",
        );
        let fp2 = desensitized_adapter_fingerprint(
            Some(0x8086),
            Some(0x2725),
            WifiBusType::Pcie,
            "fixture-salt",
        );
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 64);
        assert!(!fp1.contains("fixture-salt"));

        let net1 = compute_network_fingerprint("wlan0", "fixture-net-a");
        let net2 = compute_network_fingerprint("wlan0", "fixture-net-b");
        assert_ne!(net1, net2);
        assert_ne!(net1, [0u8; 32]);
        assert_eq!(compute_network_fingerprint("wlan0", ""), [0u8; 32]);
        assert_eq!(compute_network_fingerprint("wlan0", "   "), [0u8; 32]);
    }

    #[test]
    fn nl80211_combinations_strictly_match_actual_managed_and_ap_iftypes() {
        // 1. 仅支持 STA(1) + P2P_GO/P2P_CLIENT(1) 但不支持 AP 与双 managed：不得误判支持 __ap/managed 并发。
        let p2p_only_combo = Nl80211InterfaceCombination {
            max_interfaces: 2,
            num_different_channels: 2,
            limits: vec![
                (1, 1u32 << NL80211_IFTYPE_STATION),
                (
                    1,
                    (1u32 << NL80211_IFTYPE_P2P_GO) | (1u32 << NL80211_IFTYPE_P2P_CLIENT),
                ),
            ],
        };
        let (sta_go, sta_gc, same_ch, multi_ch, max_ch) =
            derive_linux_concurrency_from_combinations(&[p2p_only_combo]);
        assert_eq!(sta_go, CapabilityState::Unsupported);
        assert_eq!(sta_gc, CapabilityState::Unsupported);
        assert_eq!(same_ch, CapabilityState::Unsupported);
        assert_eq!(multi_ch, CapabilityState::Unsupported);
        assert_eq!(max_ch, None);

        // 2. 明确支持双 managed（STA <= 2）：仅 sta_gc 为 Advertised。
        let dual_sta_combo = Nl80211InterfaceCombination {
            max_interfaces: 2,
            num_different_channels: 2,
            limits: vec![(2, 1u32 << NL80211_IFTYPE_STATION)],
        };
        let (sta_go, sta_gc, same_ch, multi_ch, max_ch) =
            derive_linux_concurrency_from_combinations(&[dual_sta_combo]);
        assert_eq!(sta_go, CapabilityState::Unsupported);
        assert_eq!(sta_gc, CapabilityState::Advertised);
        assert_eq!(same_ch, CapabilityState::Advertised);
        assert_eq!(multi_ch, CapabilityState::Advertised);
        assert_eq!(max_ch, Some(2));
    }

    #[test]
    fn nl80211_native_client_requires_three_slots_in_one_combination() {
        let sta = 1 << NL80211_IFTYPE_STATION;
        let client = 1 << NL80211_IFTYPE_P2P_CLIENT;
        let device = 1 << NL80211_IFTYPE_P2P_DEVICE;
        let combo = |max_interfaces, limits| Nl80211InterfaceCombination {
            max_interfaces,
            num_different_channels: 2,
            limits,
        };
        let invalid = [
            combo(2, vec![(1, sta), (1, client), (1, device)]),
            combo(3, vec![(1, sta | client), (1, device)]),
            combo(3, vec![(1, sta), (1, client | device)]),
            combo(3, vec![(1, sta | device), (1, client)]),
            combo(3, vec![(1, sta), (1, client)]),
            combo(3, vec![(1, sta), (1, device), (1, 1 << NL80211_IFTYPE_P2P_GO)]),
        ];
        let caps = WifiConcurrencyCapabilities::from_linux_combinations(&invalid, true, true);
        assert_eq!(caps.sta_gc, CapabilityState::Unsupported);
        assert_eq!(caps.sta_go, CapabilityState::Unsupported);
        assert_eq!(caps.max_concurrent_channels, None);

        let shared = combo(3, vec![(1, sta), (2, client | device)]);
        let caps = WifiConcurrencyCapabilities::from_linux_combinations(&[shared], false, true);
        assert_eq!(caps.sta_gc, CapabilityState::Advertised);
        assert_eq!(caps.dual_sta, CapabilityState::Unsupported);
        assert_eq!(caps.multi_channel, CapabilityState::Advertised);
        assert_eq!(caps.max_concurrent_channels, Some(2));
    }

    #[test]
    fn nl80211_managed_and_ap_share_only_their_common_channel_budget() {
        let sta = 1 << NL80211_IFTYPE_STATION;
        let ap = 1 << NL80211_IFTYPE_AP;
        let combos = [
            Nl80211InterfaceCombination {
                max_interfaces: 2,
                num_different_channels: 2,
                limits: vec![(1, sta), (1, ap)],
            },
            Nl80211InterfaceCombination {
                max_interfaces: 2,
                num_different_channels: 1,
                limits: vec![(2, sta)],
            },
        ];
        let (go, gc, _, mcc, max) = derive_linux_concurrency_from_combinations(&combos);
        assert_eq!((go, gc), (CapabilityState::Advertised, CapabilityState::Advertised));
        assert_eq!(mcc, CapabilityState::Unsupported);
        assert_eq!(max, Some(1));
    }

    #[test]
    fn nl80211_combinations_parser_derives_sta_go_and_scc_mcc() {
        // 构造一个支持 STA(1) + AP/P2P_GO(1)、max_interfaces=2、num_channels=1 的组合。
        let mut limit1 = Vec::new();
        limit1.extend(encode_nla(NL80211_IFACE_LIMIT_MAX, &1u32.to_ne_bytes()));
        let sta_types = encode_nla(NL80211_IFTYPE_STATION as u16, &[]);
        limit1.extend(encode_nla(NL80211_IFACE_LIMIT_TYPES | 0x8000, &sta_types));

        let mut limit2 = Vec::new();
        limit2.extend(encode_nla(NL80211_IFACE_LIMIT_MAX, &1u32.to_ne_bytes()));
        let mut ap_types = encode_nla(NL80211_IFTYPE_AP as u16, &[]);
        ap_types.extend(encode_nla(NL80211_IFTYPE_P2P_GO as u16, &[]));
        limit2.extend(encode_nla(NL80211_IFACE_LIMIT_TYPES | 0x8000, &ap_types));

        let mut limits_list = Vec::new();
        limits_list.extend(encode_nla(1 | 0x8000, &limit1));
        limits_list.extend(encode_nla(2 | 0x8000, &limit2));

        let mut comb1 = Vec::new();
        comb1.extend(encode_nla(NL80211_IFACE_COMB_MAXNUM, &2u32.to_ne_bytes()));
        comb1.extend(encode_nla(NL80211_IFACE_COMB_NUM_CHANNELS, &1u32.to_ne_bytes()));
        comb1.extend(encode_nla(NL80211_IFACE_COMB_LIMITS | 0x8000, &limits_list));

        let payload = encode_nla(1 | 0x8000, &comb1);
        let combos = parse_nl80211_interface_combinations(&payload);
        assert_eq!(combos.len(), 1);
        assert_eq!(combos[0].max_interfaces, 2);
        assert_eq!(combos[0].num_different_channels, 1);

        let (sta_go, sta_gc, same_ch, multi_ch, max_ch) =
            derive_linux_concurrency_from_combinations(&combos);
        assert_eq!(sta_go, CapabilityState::Advertised);
        assert_eq!(sta_gc, CapabilityState::Unsupported);
        assert_eq!(same_ch, CapabilityState::Advertised);
        assert_eq!(multi_ch, CapabilityState::Unsupported);
        assert_eq!(max_ch, Some(1));
    }

    #[test]
    fn wifi_direct_mode_and_advanced_settings_serde_defaults() {
        assert_eq!(WifiDirectMode::default(), WifiDirectMode::ConcurrentOnly);
        let encoded = serde_json::to_string(&WifiDirectMode::LanOnly).unwrap();
        assert_eq!(encoded, "\"lan_only\"");
        let settings: NetworkAdvancedSettings = serde_json::from_str("{}").unwrap();
        assert!(settings.prefer_lan_when_concurrent);
        assert!(settings.adaptive_rate_limit);
        assert!(settings.prioritize_mirror);
    }
}
