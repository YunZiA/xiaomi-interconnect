//! 运行时配置与协议身份之间的一致快照。

use crate::netbus::peer::ShortDeviceId;
use crate::wire::sync_frame::BusinessServiceInfoFrame;
pub use crate::driver_api::network::{LocalInterfaceInfo, NetworkInterfaceInfo};

/// 本机业务能力与 mDNS 广播扩展声明。
#[derive(Clone, PartialEq)]
pub struct LocalCapabilities {
    pub business_services: Vec<BusinessServiceInfoFrame>,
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
    /// 返回用于本地设备画像与证书绑定的硬件描述符。
    fn hardware_descriptor(&self) -> crate::identity::profile::LinuxHardwareDescriptor;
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

    /// 在 Core 验证完整证书身份后，宿主可进一步限制允许连接的对端；返回 `false` 将拒绝会话建立。
    fn allow_peer_connect(&self, _peer: &crate::netbus::peer::PeerIdentity) -> bool {
        true
    }
}

/// 同一宿主快照生成的受信设备属性与它的两个版本，避免线程读取不同代次。
#[derive(Clone)]
pub struct PublishedDeviceInfo {
    pub revision: u64,
    pub identity_revision: u64,
    pub frame: crate::wire::sync_frame::TrustedDeviceInfoFrame,
}

impl PublishedDeviceInfo {
    /// 从一致的 `HostSnapshot` 与已构造的 `TrustedDeviceInfoFrame` 创建发布记录。
    pub fn new(snapshot: &HostSnapshot, frame: crate::wire::sync_frame::TrustedDeviceInfoFrame) -> Self {
        Self { revision: snapshot.revision, identity_revision: snapshot.identity_revision, frame }
    }
}
