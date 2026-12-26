//! 桌面身份与互传偏好的持久化值。身份选择不改变应用账号、历史记录或下载目录。

use serde::{Deserialize, Serialize};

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

/// 平板沿用电脑证书，只改变兼容声明。MacBook 独占证书及协议存储。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceMode {
    #[default]
    XiaomiPc,
    #[serde(rename = "macbook")]
    MacBook,
    XiaomiPad,
}

impl DeviceMode {
    /// 仅互传通道采用此平台值。投屏角色和远程文件等协议独立协商。
    pub fn mishare(self) -> MiShareProfile {
        const MOBILE: &str = "com.miui.mishare.connectivity";
        match self {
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

    pub fn os_type(self) -> i32 {
        match self {
            Self::MacBook => 5,
            _ => 0,
        }
    }

    pub fn device_type(self) -> u32 {
        match self {
            Self::XiaomiPc => 4,
            Self::MacBook => 14,
            Self::XiaomiPad => 2,
        }
    }

    pub fn certificate_type(self) -> u32 {
        match self {
            Self::XiaomiPad => Self::XiaomiPc.device_type(),
            _ => self.device_type(),
        }
    }

    pub fn from_device_type(value: u32) -> Option<Self> {
        [Self::XiaomiPc, Self::MacBook, Self::XiaomiPad]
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
        let mac_identity = mode == DeviceMode::MacBook;
        Self {
            prefer_lan: mac_identity || cfg!(target_os = "macos"),
            prevent_wifi_switch: mac_identity,
            allow_cross_network: !mac_identity,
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
pub enum MacBookCredentials {
    #[default]
    SignedOut,
    Missing,
    Present,
    Invalid,
    Ready,
}

/// 局域网接收是小米电脑的独立副身份，开关按账号保存，不参与主身份切换。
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

/// 提供给设置和诊断页的非敏感状态。不会回传账号、目录、设备标识或证书内容。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeviceProfileState {
    pub mode: DeviceMode,
    pub identity_ready: bool,
    pub macbook_credentials: MacBookCredentials,
    #[serde(default)]
    pub lan_receiver: LanReceiverState,
    pub preferences: TransferPreferences,
    pub confirm_network_switch: bool,
}

impl Default for DeviceProfileState {
    fn default() -> Self {
        Self {
            mode: DeviceMode::default(),
            identity_ready: false,
            macbook_credentials: MacBookCredentials::SignedOut,
            lan_receiver: LanReceiverState::SignedOut,
            preferences: TransferPreferences::defaults(DeviceMode::default()),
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
            DeviceMode::XiaomiPc => self.pc,
            DeviceMode::MacBook => self.macbook,
            DeviceMode::XiaomiPad => self.pad,
        }
    }

    pub fn set(&mut self, mode: DeviceMode, preferences: TransferPreferences) {
        let slot = match mode {
            DeviceMode::XiaomiPc => &mut self.pc,
            DeviceMode::MacBook => &mut self.macbook,
            DeviceMode::XiaomiPad => &mut self.pad,
        };
        *slot = Some(preferences);
    }
}
