//! 运行时配置与协议身份之间的一致快照。

use crate::domain::{peer::{PeerIdentity, ShortDeviceId}, hardware::HardwareDescriptor, service::BusinessServiceInfo};
pub use crate::driver_api::network::{LocalInterfaceInfo, NetworkInterfaceInfo};
use crate::driver_api::wifi_p2p::{
    AdapterCompatibilityRecord, NetworkAdvancedSettings, P2pAction, WifiDirectMode,
};

/// 本机业务能力与 mDNS 广播扩展声明。
#[derive(Clone, PartialEq)]
pub struct LocalCapabilities {
    pub business_services: Vec<BusinessServiceInfo>,
    /// 业务声明的 mDNS 扩展记录，发现层仅编码标签、长度和字节。
    pub mdns_extensions: Vec<(u8, Vec<u8>)>,
}

/// 宿主提供的本机设备标识与展示属性。
#[derive(Clone, PartialEq)]
pub struct LocalDeviceDescriptor {
    pub device_id: String,
    pub device_name: String,
    pub device_type: u32,
    pub local_ble_short_id: ShortDeviceId,
    pub model_name: String,
    pub capabilities: LocalCapabilities,
}

/// 宿主当前的账号身份摘要。
#[derive(Clone, PartialEq, Eq)]
pub struct AccountIdentity {
    pub user_id: String,
    /// 仅用于发现阶段初筛，不能用于认证。
    pub account_hash: [u8; 2],
}

/// 宿主运行时配置与协议身份的一致性快照。
///
/// 版本代次不变量（由 `InterconnectEngine::notify_host_changed` 强制校验）：
/// - `revision` 与 `identity_revision` 均必须单调不减。
/// - 只要 `local_device`、`account` 或 `identity_revision` 任意字段发生变化，`revision` 必须严格递增。
/// - 只要 `account`、`device_id`、`device_type` 或 `local_ble_short_id` 发生变化，`identity_revision` 必须严格递增。
///
/// 若宿主违反上述一致性契约，引擎将拒绝更新；涉及身份冲突时还会主动停止当前运行代次以撤销旧认证会话。
#[derive(Clone)]
pub struct HostSnapshot {
    /// 普通快照版本号，任意设备或能力字段变更时必须递增。
    pub revision: u64,
    /// 身份版本代次；设备类型、设备标识、BLE 短标识或账号发生变化时必须递增，消费者分别观察。
    pub identity_revision: u64,
    pub local_device: LocalDeviceDescriptor,
    /// 当前登录账号；未登录或未就绪时为 `None`。
    pub account: Option<AccountIdentity>,
}

/// 当前本地介质供线路身份同步使用的属性；未知属性为空串。
#[derive(Default)]
pub struct LocalNetworkIdentity {
    pub bluetooth_mac: String,
    pub wifi_mac: String,
    pub ip: String,
    pub ssid: String,
}

/// 宿主向 SDK 引擎供应设备身份、网卡视图与业务准入裁决的适配契约。
pub trait HostAdapter: Send + Sync + 'static {
    /// 返回当前一致的宿主快照；须保证同一返回值内字段与版本号匹配。
    fn snapshot(&self) -> HostSnapshot;
    /// 对应可信设备帧的系统类型。仅按传入快照推导，缺少系统声明时沿用 0。
    fn local_os_type(&self, _device: &LocalDeviceDescriptor) -> i32 {
        0
    }
    /// 返回用于本地设备画像与证书绑定的硬件描述符。
    fn hardware_descriptor(&self) -> HardwareDescriptor;
    /// 枚举当前可用的本地非回环 IPv4 网卡信息。
    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo>;
    /// 返回所有原生接口名及点对点标记；默认基于 `local_interfaces` 派生。
    fn network_interfaces(&self) -> Vec<NetworkInterfaceInfo> {
        self.local_interfaces().into_iter().map(|interface| NetworkInterfaceInfo {
            name: interface.name,
            point_to_point: interface.point_to_point,
        }).collect()
    }
    /// 返回当前本机蓝牙 MAC、Wi-Fi MAC、IP 与 SSID 等线路同步属性。
    fn local_network_identity(&self) -> LocalNetworkIdentity;

    /// 当前身份只使用现有 WLAN 时跳过 BLE 角色并撤销 P2P 声明。
    /// 随身份代次切换，不影响普通身份单独设置的 Wi-Fi 直连偏好。
    fn wlan_only_identity(&self) -> bool {
        false
    }

    /// 返回宿主当前生效的直连网络模式（单一事实源），默认 `ConcurrentOnly`。
    fn wifi_direct_mode(&self) -> WifiDirectMode {
        WifiDirectMode::default()
    }

    /// 返回与 `WifiDirectMode` 正交的高级网络体验调节项，默认全开启。
    fn network_advanced_settings(&self) -> NetworkAdvancedSettings {
        NetworkAdvancedSettings::default()
    }

    /// 无阻塞的业务升级判定。协商与实际入组前均检查，宿主禁令优先于介质偏好。
    fn allow_p2p_upgrade(&self, _service: &str, _peer_on_lan: bool) -> bool {
        true
    }

    /// 用户为这次出站任务明确选择了直连，并允许必要时切离主 Wi-Fi。
    /// 宿主须校验完整服务名和提交时的身份代次，未接入此授权的宿主一律拒绝。
    /// 每次动作提交前会再次调用，不能缓存结果。仅局域网模式仍禁止直连。
    fn allow_explicit_direct_send(&self, _service: &str, _identity_revision: u64) -> bool {
        false
    }

    /// 按具体 P2P 物理动作进行无阻塞准入判定；`LanOnly` 模式下强制拒绝一切 P2P 动作。
    fn allow_p2p_action(&self, service: &str, peer_on_lan: bool, _action: P2pAction) -> bool {
        if self.wifi_direct_mode() == WifiDirectMode::LanOnly {
            return false;
        }
        self.allow_p2p_upgrade(service, peer_on_lan)
    }

    /// 结合 SDK 计算（或在入组前冻结）的主 Wi-Fi 切网冲击标记执行无阻塞动作准入判定。
    ///
    /// 默认严格守住直连模式底线：`LanOnly` 拒绝一切 P2P，`ConcurrentOnly` 拒绝一切会打断主 Wi-Fi 的动作。
    fn allow_p2p_action_with_impact(
        &self,
        service: &str,
        peer_on_lan: bool,
        action: P2pAction,
        switches_primary_wifi: bool,
    ) -> bool {
        if !self.wifi_direct_mode().permits_action(switches_primary_wifi) {
            return false;
        }
        self.allow_p2p_action(service, peer_on_lan, action)
    }

    /// 仅在工作线程即将入组时调用。需确认的宿主必须在取消、超时或未获同意时拒绝。
    fn authorize_p2p_join(&self, _service: &str, _active: &dyn Fn() -> bool) -> bool {
        true
    }

    /// 按具体 P2P 物理动作在工作线程执行二次确认授权；默认转发至 `authorize_p2p_join`。
    fn authorize_p2p_action(
        &self,
        service: &str,
        _action: P2pAction,
        active: &dyn Fn() -> bool,
    ) -> bool {
        if self.wifi_direct_mode() == WifiDirectMode::LanOnly {
            return false;
        }
        self.authorize_p2p_join(service, active)
    }

    /// 结合入组前冻结的主 Wi-Fi 切网冲击标记执行工作线程二次确认授权。
    fn authorize_p2p_action_with_impact(
        &self,
        service: &str,
        action: P2pAction,
        switches_primary_wifi: bool,
        active: &dyn Fn() -> bool,
    ) -> bool {
        if !self.wifi_direct_mode().permits_action(switches_primary_wifi) {
            return false;
        }
        self.authorize_p2p_action(service, action, active)
    }

    /// 加载脱敏的本机无线网卡兼容性运行记录；不支持持久化时返回空列表。
    fn load_wifi_compatibility_records(&self) -> Vec<AdapterCompatibilityRecord> {
        Vec::new()
    }

    /// 保存脱敏的本机无线网卡兼容性运行记录；不支持持久化时为空操作。
    fn save_wifi_compatibility_records(&self, _records: &[AdapterCompatibilityRecord]) {}

    /// 在 Core 验证完整证书身份后，宿主可进一步限制允许连接的对端；返回 `false` 将拒绝会话建立。
    fn allow_peer_connect(&self, _peer: &PeerIdentity) -> bool {
        true
    }
}
