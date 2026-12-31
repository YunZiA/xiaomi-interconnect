//! 桌面身份、单源网络直连设置与两阶段无线自检值对象。身份选择不改变应用账号、历史记录或下载目录。

pub use interconnect_core::driver_api::wifi_p2p::{NetworkAdvancedSettings, WifiDirectMode};
use serde::{Deserialize, Serialize};

mod identity_plan;
pub use identity_plan::{Business, IdentityPlan};

/// 只传递渲染结果及本轮展示的校验值。日志不得包含二维码、账号摘要或局域网地址。
#[derive(Serialize, Deserialize)]
pub(crate) struct DeviceJoinCode {
    pub png: Vec<u8>,
    pub scope: [u8; 32],
}

impl std::fmt::Debug for DeviceJoinCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceJoinCode").finish_non_exhaustive()
    }
}

/// 平板沿用电脑证书。MacBook 和其他电脑分别按账号保存独立档案。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceMode {
    #[default]
    XiaomiPc,
    #[serde(rename = "macbook")]
    MacBook,
    XiaomiPad,
    /// 与小米电脑的局域网接收端共用类型 21 档案，两种角色不能同时运行。
    OtherPc,
}

impl DeviceMode {
    /// 仅互传通道采用此平台值。投屏角色和远程文件等协议独立协商。
    pub fn mishare(self) -> MiShareProfile {
        const MOBILE: &str = "com.miui.mishare.connectivity";
        match self {
            Self::OtherPc => MiShareProfile {
                app_id: MOBILE,
                platform_type: 2,
                target: "com.miui.mishare.connectivity:miLyraShareTransfer",
            },
            Self::MacBook => MiShareProfile {
                app_id: "com.xiaomi.hyperConnect",
                platform_type: 5,
                target: "com.miui.mishare.connectivity:miLyraShareTransfer",
            },
            Self::XiaomiPc | Self::XiaomiPad => MiShareProfile {
                app_id: MOBILE,
                platform_type: 2,
                target: "com.miui.mishare.connectivity:miShareBasic",
            },
        }
    }

    /// 出站互传在已认证 WLAN 上优先使用的服务线路。
    ///
    /// 手机只在 `com.miui.mishare.connectivity:miLyraShareTransfer` 通道上先交付
    /// MiExpress TCP 多通道邀请（`TlvHandshake { port, lanes, key }`）；`miShareBasic`
    /// 是历史原生 KCP 线路，手机按旧协议直接回文件流，无法获得多通道加速。
    /// 小米电脑/平板身份保持对外宣告与直连策略不变，仅把出站 WLAN 线路切到该服务；
    /// MacBook / OtherPc 的默认目标本来就是它。
    pub fn mishare_wlan_send_target(self) -> &'static str {
        match self {
            Self::XiaomiPc | Self::XiaomiPad => "com.miui.mishare.connectivity:miLyraShareTransfer",
            _ => self.mishare().target,
        }
    }

    pub fn os_type(self) -> i32 {
        match self {
            Self::MacBook => 5,
            _ => 0,
        }
    }

    /// 独立档案必须由用户确认签发，启动和切换只能读取已有证书。
    pub fn is_independent(self) -> bool {
        matches!(self, Self::MacBook | Self::OtherPc)
    }

    /// 当前本机身份是否支持跨设备解锁手机：
    /// - `MacBook`（14）与 `XiaomiPad`（2）位于手机端妙享官方兼容白名单内，走严格 `compatibility == 0` 流程；
    /// - `XiaomiPc`（4）复用同一 `mitrustservice` 通道，并在投屏状态机内仅针对该身份放行手机端返回的纯 `compatibility == 4`（`remote not tested`）；
    /// - `OtherPc`（21）不启用 `mitrustservice` 与解锁入口。
    pub const fn supports_phone_unlock(self) -> bool {
        matches!(self, Self::XiaomiPc | Self::MacBook | Self::XiaomiPad)
    }

    pub const fn device_type(self) -> u32 {
        match self {
            Self::XiaomiPc => 4,
            Self::MacBook => 14,
            Self::XiaomiPad => 2,
            Self::OtherPc => 21,
        }
    }

    pub fn certificate_type(self) -> u32 {
        match self {
            Self::XiaomiPad => Self::XiaomiPc.device_type(),
            _ => self.device_type(),
        }
    }

    pub fn from_device_type(value: u32) -> Option<Self> {
        [Self::XiaomiPc, Self::MacBook, Self::XiaomiPad, Self::OtherPc]
            .into_iter()
            .find(|mode| mode.device_type() == value)
    }
}

/// 线路本机应用、平台与远端完整服务名。文件正文的 pkg_name 按业务协议独立处理。
pub struct MiShareProfile {
    pub app_id: &'static str,
    pub platform_type: u32,
    pub target: &'static str,
}

/// 仅用于本批出站文件，不写入网络设置。直连授权绑定用户选择时的设备身份。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MiShareSendMode {
    #[default]
    Auto,
    /// 允许临时切离主 Wi-Fi 加入手机直连组，文件正文只能走 P2P。
    P2pOnly { device_mode: DeviceMode, account_generation: u64 },
}

/// 禁止切网优先于异网许可。电脑和平板未设置时沿用旧版自动协商策略。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TransferPreferences {
    pub prefer_lan: bool,
    pub prevent_wifi_switch: bool,
    pub allow_cross_network: bool,
}

impl TransferPreferences {
    /// macOS 单无线网卡切入手机临时 P2P 组会断开当前路由器与外网，故默认优先使用局域网；
    /// 用户显式调整偏好后，同网与异网均严格遵循已保存开关。
    pub fn defaults(mode: DeviceMode) -> Self {
        let lan_default = mode.is_independent();
        Self {
            prefer_lan: lan_default || cfg!(target_os = "macos"),
            prevent_wifi_switch: lan_default,
            allow_cross_network: !lan_default,
        }
    }

    pub fn permits_p2p(self) -> bool {
        self.allow_cross_network && !self.prevent_wifi_switch
    }
}

/// 判断当前路径是否允许启用 P2P 直连。
/// 非破坏性路径（`!switches_primary_wifi`，例如有线联网且 Wi-Fi 空闲或独立虚拟网卡）
/// 仅受 `allow_cross_network` 约束，不被 `prevent_wifi_switch` 拦截；
/// 破坏性主 Wi-Fi 切换路径则必须同时满足 `allow_cross_network && !prevent_wifi_switch`。
pub fn permits_p2p_for_path(
    preferences: TransferPreferences,
    switches_primary_wifi: bool,
) -> bool {
    if switches_primary_wifi {
        preferences.permits_p2p()
    } else {
        preferences.allow_cross_network
    }
}

/// 判断入组前是否需要弹出阻塞式切网确认。
/// 非破坏性路径不会断开主网络，永不弹窗；
/// 破坏性路径下，若用户已显式保存偏好且允许 P2P（`permits_p2p()`），视为已在设置中明确授权切网，
/// 不再于每次 `ServerAvailable` 冷启动确认弹窗以免错过手机 GO 窗口。
pub fn requires_network_switch_confirmation(
    mode: DeviceMode,
    explicit: Option<TransferPreferences>,
    switches_primary_wifi: bool,
) -> bool {
    if !switches_primary_wifi {
        return false;
    }
    if explicit.is_some_and(TransferPreferences::permits_p2p) {
        return false;
    }
    mode == DeviceMode::MacBook && explicit.is_none()
}

/// 按身份保存显式偏好，避免电脑的兼容默认值在切换后自动授权 Mac 切网。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct TransferSettings {
    #[serde(deserialize_with = "read_preferences")]
    pc: Option<TransferPreferences>,
    #[serde(deserialize_with = "read_preferences")]
    macbook: Option<TransferPreferences>,
    #[serde(deserialize_with = "read_preferences")]
    pad: Option<TransferPreferences>,
}

fn read_preferences<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TransferPreferences>, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw.map(|value| serde_json::from_value(value)
        .unwrap_or_else(|_| TransferPreferences::defaults(DeviceMode::MacBook))))
}

/// 仅反映本地材料是否齐全，未激活的档案必须在切换事务中再次验证。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IdentityCredentials {
    #[default]
    SignedOut,
    Missing,
    Present,
    Invalid,
    Ready,
}

/// 局域网副接收端开关按账号保存。选择其他电脑作为主身份时暂停副实例，保留开关。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LanReceiverState {
    #[default]
    SignedOut,
    Missing,
    Disabled,
    /// 已启用，等待主身份认证、跨设备流转或切回小米电脑。
    Waiting,
    Listening,
    /// 启动失败时保留启用意图，允许关闭后重试。
    Failed,
    Invalid,
}

impl LanReceiverState {
    pub fn enabled(self) -> bool {
        matches!(self, Self::Listening | Self::Waiting | Self::Failed)
    }
}

/// 将旧版 `TransferPreferences` 无损迁移至单一事实源 `(WifiDirectMode, NetworkAdvancedSettings)`。
///
/// 映射规则：
/// - `None`（未显式配置过）→ `(ConcurrentOnly, default)`（全平台默认不断网）；
/// - `Some(p)` 且 `!p.allow_cross_network` → `(LanOnly, prefer_lan_when_concurrent = p.prefer_lan)`；
/// - `Some(p)` 且 `p.allow_cross_network && p.prevent_wifi_switch` → `(ConcurrentOnly, prefer_lan_when_concurrent = p.prefer_lan)`；
/// - `Some(p)` 且 `p.allow_cross_network && !p.prevent_wifi_switch` → `(AllowSwitch, prefer_lan_when_concurrent = p.prefer_lan)`。
pub fn migrate_legacy_preferences(
    explicit: Option<TransferPreferences>,
) -> (WifiDirectMode, NetworkAdvancedSettings) {
    let Some(preferences) = explicit else {
        return (WifiDirectMode::ConcurrentOnly, NetworkAdvancedSettings::default());
    };
    let mode = if !preferences.allow_cross_network {
        WifiDirectMode::LanOnly
    } else if preferences.prevent_wifi_switch {
        WifiDirectMode::ConcurrentOnly
    } else {
        WifiDirectMode::AllowSwitch
    };
    let advanced = NetworkAdvancedSettings {
        prefer_lan_when_concurrent: preferences.prefer_lan,
        ..NetworkAdvancedSettings::default()
    };
    (mode, advanced)
}

/// 由单一事实源 `(WifiDirectMode, NetworkAdvancedSettings)` 纯单向派生旧版 `TransferPreferences` 视图。
/// 绝不保存双份可变状态，仅用于兼容既有控制面与前端只读投影。
pub fn derive_legacy_preferences(
    mode: WifiDirectMode,
    advanced: NetworkAdvancedSettings,
) -> TransferPreferences {
    match mode {
        WifiDirectMode::LanOnly => TransferPreferences {
            prefer_lan: advanced.prefer_lan_when_concurrent,
            prevent_wifi_switch: true,
            allow_cross_network: false,
        },
        WifiDirectMode::ConcurrentOnly => TransferPreferences {
            prefer_lan: advanced.prefer_lan_when_concurrent,
            prevent_wifi_switch: true,
            allow_cross_network: true,
        },
        WifiDirectMode::AllowSwitch => TransferPreferences {
            prefer_lan: advanced.prefer_lan_when_concurrent,
            prevent_wifi_switch: false,
            allow_cross_network: true,
        },
    }
}

/// 按单个设备身份持久化的单源网络与直连配置。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct IdentityNetworkSettings {
    pub wifi_direct_mode: WifiDirectMode,
    pub network_advanced: NetworkAdvancedSettings,
}

fn read_identity_network_settings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<IdentityNetworkSettings>, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw.map(|value| {
        serde_json::from_value(value).unwrap_or(IdentityNetworkSettings {
            wifi_direct_mode: WifiDirectMode::LanOnly,
            network_advanced: NetworkAdvancedSettings::default(),
        })
    }))
}

/// 按设备身份保存的单源网络直连设置（替代旧版 `TransferSettings` 持久化结构）。
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkDirectSettings {
    #[serde(deserialize_with = "read_identity_network_settings")]
    pc: Option<IdentityNetworkSettings>,
    #[serde(deserialize_with = "read_identity_network_settings")]
    macbook: Option<IdentityNetworkSettings>,
    #[serde(deserialize_with = "read_identity_network_settings")]
    pad: Option<IdentityNetworkSettings>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "read_identity_network_settings")]
    other_pc: Option<IdentityNetworkSettings>,
}

impl NetworkDirectSettings {
    /// 读取指定身份生效的单源网络直连配置；未显式配置时返回全平台默认不断网基线。
    pub fn get(&self, mode: DeviceMode) -> IdentityNetworkSettings {
        let mut settings = self.explicit(mode).unwrap_or_default();
        // 类型 21 的主、副身份都只走现有 WLAN，旧配置或外部写入也不能开启直连。
        if mode == DeviceMode::OtherPc {
            settings.wifi_direct_mode = WifiDirectMode::LanOnly;
            settings.network_advanced.prefer_lan_when_concurrent = true;
        }
        settings
    }

    /// 读取指定身份已显式保存的配置；未设置时返回 `None`。
    pub fn explicit(&self, mode: DeviceMode) -> Option<IdentityNetworkSettings> {
        match mode {
            DeviceMode::OtherPc => self.other_pc,
            DeviceMode::XiaomiPc => self.pc,
            DeviceMode::MacBook => self.macbook,
            DeviceMode::XiaomiPad => self.pad,
        }
    }

    pub fn wifi_direct_mode(&self, mode: DeviceMode) -> WifiDirectMode {
        self.get(mode).wifi_direct_mode
    }

    pub fn network_advanced(&self, mode: DeviceMode) -> NetworkAdvancedSettings {
        self.get(mode).network_advanced
    }

    fn slot_mut(&mut self, mode: DeviceMode) -> &mut Option<IdentityNetworkSettings> {
        match mode {
            DeviceMode::OtherPc => &mut self.other_pc,
            DeviceMode::XiaomiPc => &mut self.pc,
            DeviceMode::MacBook => &mut self.macbook,
            DeviceMode::XiaomiPad => &mut self.pad,
        }
    }

    pub fn set_wifi_direct_mode(&mut self, mode: DeviceMode, direct_mode: WifiDirectMode) {
        let mut current = self.get(mode);
        current.wifi_direct_mode = direct_mode;
        *self.slot_mut(mode) = Some(current);
    }

    pub fn set_network_advanced(&mut self, mode: DeviceMode, advanced: NetworkAdvancedSettings) {
        let mut current = self.get(mode);
        current.network_advanced = advanced;
        *self.slot_mut(mode) = Some(current);
    }

    /// 兼容旧版 v1 `TransferPreferences` 写入：映射到单源直连模式并保留正交高级开关。
    pub fn set_from_legacy_preferences(
        &mut self,
        mode: DeviceMode,
        preferences: TransferPreferences,
    ) {
        let existing = self.get(mode);
        let (direct_mode, migrated_adv) = migrate_legacy_preferences(Some(preferences));
        *self.slot_mut(mode) = Some(IdentityNetworkSettings {
            wifi_direct_mode: direct_mode,
            network_advanced: NetworkAdvancedSettings {
                prefer_lan_when_concurrent: migrated_adv.prefer_lan_when_concurrent,
                adaptive_rate_limit: existing.network_advanced.adaptive_rate_limit,
                prioritize_mirror: existing.network_advanced.prioritize_mirror,
            },
        });
    }

    /// 由单源配置单向派生旧版 `TransferPreferences` 只读视图。
    pub fn derived_preferences(&self, mode: DeviceMode) -> TransferPreferences {
        let current = self.get(mode);
        derive_legacy_preferences(current.wifi_direct_mode, current.network_advanced)
    }

    /// 从旧版 `TransferSettings` 无损迁移全部已显式配置的设备身份。
    pub fn migrate_from_legacy(legacy: &TransferSettings) -> Self {
        let mut next = Self::default();
        for mode in [DeviceMode::XiaomiPc, DeviceMode::MacBook, DeviceMode::XiaomiPad] {
            if let Some(explicit) = legacy.explicit(mode) {
                let (wifi_direct_mode, network_advanced) =
                    migrate_legacy_preferences(Some(explicit));
                *next.slot_mut(mode) = Some(IdentityNetworkSettings {
                    wifi_direct_mode,
                    network_advanced,
                });
            }
        }
        next
    }

    /// 构造全部身份均回落至 `LanOnly` 的保守配置（用于旧配置文件字段损坏时的安全降级）。
    pub fn all_lan_only_fallback() -> Self {
        let safe = IdentityNetworkSettings {
            wifi_direct_mode: WifiDirectMode::LanOnly,
            network_advanced: NetworkAdvancedSettings::default(),
        };
        Self {
            pc: Some(safe),
            macbook: Some(safe),
            pad: Some(safe),
            other_pc: None,
        }
    }
}

/// 两阶段无线网卡自检单个步骤的执行状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfTestStepStatus {
    #[default]
    Pending,
    Running,
    Passed,
    Warning,
    Failed,
    Skipped,
}

/// 两阶段无线网卡自检单个步骤的结构化输出。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiSelfTestStep {
    pub index: u8,
    pub title: String,
    pub status: SelfTestStepStatus,
    pub detail: String,
}

/// 两阶段无线网卡自检整体运行阶段。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiSelfTestPhase {
    #[default]
    Idle,
    RunningStage1,
    Stage1Ready,
    RunningStage2,
    Completed,
    Cancelled,
    Failed,
}

/// 两阶段无线网卡自检验证分级（运行时写入、脱敏过滤、应用模型与界面展示共用单一事实源）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WifiSelfTestGrade {
    #[default]
    Unverified,
    Stage1Ready,
    LocalGoVerified,
    Verified,
    Unstable,
    Unsupported,
    Cancelled,
    Failed,
}

impl WifiSelfTestGrade {
    /// 返回规范的序列化/传输标识符（PascalCase，与既有诊断契约保持一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "Unverified",
            Self::Stage1Ready => "Stage1Ready",
            Self::LocalGoVerified => "LocalGoVerified",
            Self::Verified => "Verified",
            Self::Unstable => "Unstable",
            Self::Unsupported => "Unsupported",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
        }
    }

    /// 兼容解析 PascalCase 与 snake_case 分级字符串。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "unverified" => Some(Self::Unverified),
            "stage1ready" | "stage1_ready" => Some(Self::Stage1Ready),
            "localgoverified" | "local_go_verified" => Some(Self::LocalGoVerified),
            "verified" => Some(Self::Verified),
            "unstable" => Some(Self::Unstable),
            "unsupported" => Some(Self::Unsupported),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// 返回面向诊断界面的统一双语标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => crate::i18n::tr(
                "完整业务实测通过 (Verified)",
                "End-to-End Verified (Verified)",
            ),
            Self::LocalGoVerified => crate::i18n::tr(
                "本机并发建组就绪 (LocalGoVerified)",
                "Local Concurrent GO Ready (LocalGoVerified)",
            ),
            Self::Stage1Ready => crate::i18n::tr("静态环境检查通过", "Stage 1 Check Passed"),
            Self::Unstable => {
                crate::i18n::tr("主网异常已降级 (Unstable)", "Degraded Due to Primary Network (Unstable)")
            }
            Self::Unsupported => crate::i18n::tr(
                "硬件或平台不支持并发建组",
                "Concurrent Direct Unsupported",
            ),
            Self::Cancelled => crate::i18n::tr("已取消", "Cancelled"),
            Self::Failed => crate::i18n::tr("检测未通过", "Check Failed"),
            Self::Unverified => crate::i18n::tr("未执行实测", "Not Tested"),
        }
    }
}

/// 诊断快照中的当前通信路径枚举（运行时、脱敏层与界面展示共用单一事实源）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveDiagnosticPath {
    #[default]
    Idle,
    Lan,
    StaGo,
    StaGc,
    LegacySwitch,
    WifiP2p,
    Ble,
}

impl ActiveDiagnosticPath {
    /// 返回规范的小写路径标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Lan => "lan",
            Self::StaGo => "sta_go",
            Self::StaGc => "sta_gc",
            Self::LegacySwitch => "legacy_switch",
            Self::WifiP2p => "wifi_p2p",
            Self::Ble => "ble",
        }
    }

    /// 兼容解析运行时、历史快照与脱敏层输入的路径字符串。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "idle" | "none" => Some(Self::Idle),
            "lan" | "wlan" | "lan_wlan" => Some(Self::Lan),
            "sta_go" | "virtual_go" | "concurrent_go" => Some(Self::StaGo),
            "sta_gc" | "concurrent_gc" => Some(Self::StaGc),
            "legacy_switch" | "switch_wifi" => Some(Self::LegacySwitch),
            "wifi_p2p" | "p2p" => Some(Self::WifiP2p),
            "ble" | "ble_gatt" => Some(Self::Ble),
            _ => None,
        }
    }

    /// 返回面向诊断界面的统一双语标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => crate::i18n::tr("空闲", "Idle"),
            Self::Lan => crate::i18n::tr("局域网", "LAN"),
            Self::StaGo => crate::i18n::tr("并发直连 (STA + GO)", "Concurrent Direct (STA + GO)"),
            Self::StaGc => crate::i18n::tr("并发直连 (STA + GC)", "Concurrent Direct (STA + GC)"),
            Self::LegacySwitch => crate::i18n::tr("切网直连", "Switched Direct"),
            Self::WifiP2p => crate::i18n::tr("Wi-Fi 直连", "Wi-Fi Direct"),
            Self::Ble => crate::i18n::tr("蓝牙", "Bluetooth"),
        }
    }
}

/// 两阶段无线网卡兼容性自检报告（不含明文 MAC、SSID 或本地敏感路径）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiSelfTestReport {
    pub phase: WifiSelfTestPhase,
    pub stage: u8,
    pub steps: Vec<WifiSelfTestStep>,
    pub verification_grade: String,
    pub primary_interruptions: u32,
    pub summary: String,
}

impl WifiSelfTestReport {
    /// 将 `verification_grade` 规范解析为单源枚举。
    pub fn parsed_grade(&self) -> Option<WifiSelfTestGrade> {
        WifiSelfTestGrade::parse(&self.verification_grade)
    }
}

/// 提供给设置和诊断页的非敏感状态。不会回传账号、目录、设备标识或证书内容。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeviceProfileState {
    pub mode: DeviceMode,
    /// 账号、设备身份或业务分配变更都会推进此代次。0 表示尚未取得可绑定的后台快照。
    #[serde(default)]
    pub identity_revision: u64,
    pub identity_ready: bool,
    #[serde(default)]
    pub pc_credentials: IdentityCredentials,
    #[serde(default)]
    pub identity_plan: IdentityPlan,
    /// 关闭自定义时沿用原单身份或独立接收开关，不覆盖开关的历史值。
    #[serde(default)]
    pub custom_identities: bool,
    #[serde(default)]
    pub secondary_ready: bool,
    pub macbook_credentials: IdentityCredentials,
    #[serde(default)]
    pub other_pc_credentials: IdentityCredentials,
    #[serde(default)]
    pub lan_receiver: LanReceiverState,
    #[serde(default)]
    pub wifi_direct_mode: WifiDirectMode,
    #[serde(default)]
    pub network_advanced: NetworkAdvancedSettings,
    pub preferences: TransferPreferences,
    pub confirm_network_switch: bool,
}

impl Default for DeviceProfileState {
    fn default() -> Self {
        let wifi_direct_mode = WifiDirectMode::default();
        let network_advanced = NetworkAdvancedSettings::default();
        Self {
            mode: DeviceMode::default(),
            identity_revision: 0,
            identity_ready: false,
            pc_credentials: IdentityCredentials::SignedOut,
            identity_plan: IdentityPlan::default(),
            custom_identities: false,
            secondary_ready: false,
            macbook_credentials: IdentityCredentials::SignedOut,
            other_pc_credentials: IdentityCredentials::SignedOut,
            lan_receiver: LanReceiverState::SignedOut,
            wifi_direct_mode,
            network_advanced,
            preferences: derive_legacy_preferences(wifi_direct_mode, network_advanced),
            confirm_network_switch: false,
        }
    }
}

impl TransferSettings {
    pub fn get(&self, mode: DeviceMode) -> TransferPreferences {
        self.explicit(mode).unwrap_or_else(|| TransferPreferences::defaults(mode))
    }

    /// 旧版电脑和平板没有显式偏好时，沿用原来的自动协商行为。
    pub fn explicit(&self, mode: DeviceMode) -> Option<TransferPreferences> {
        match mode {
            DeviceMode::OtherPc => None,
            DeviceMode::XiaomiPc => self.pc,
            DeviceMode::MacBook => self.macbook,
            DeviceMode::XiaomiPad => self.pad,
        }
    }

    pub fn set(&mut self, mode: DeviceMode, preferences: TransferPreferences) {
        let slot = match mode {
            DeviceMode::OtherPc => return,
            DeviceMode::XiaomiPc => &mut self.pc,
            DeviceMode::MacBook => &mut self.macbook,
            DeviceMode::XiaomiPad => &mut self.pad,
        };
        *slot = Some(preferences);
    }
}
