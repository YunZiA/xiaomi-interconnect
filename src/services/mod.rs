//! 上层分布式互联业务实现集合。
//!
//! 主要模块：
//! - 通用剪贴板（`clipboard`）
//! - 文件互传 / MiShare（`file_transfer`）
//! - 屏幕镜像与投屏（`mirror`）
//! - 跨端远程文件与 MiDFS/SMB（`remote_file`）
//! - 跨设备通知流转（`notify_trans`）与消息总线（`messenger`）
//! - 应用接续（`handoff`）、一键手机热点（`hotspot`）与 AIoT 动作端点（`aiot_action`）
//! - 共享通道复用（`shared_channel`）、响铃查找（`ringfind`）、设备电量信息（`deviceprofile`）与 KV 同步（`kv_sync`）
//! - 跨屏键鼠协同（`synergy`）与小米云服务/登录态（`micloud`）
//! - 内部通道适配（`channel_socket`、`rpc_adapters`）

pub mod clipboard;
pub(crate) mod channel_socket;
pub mod file_transfer;
pub mod micloud;
pub mod mirror;
pub mod messenger;
pub mod notify_trans;
pub mod ringfind;
pub mod shared_channel;
pub mod synergy;
pub mod aiot_action;
pub mod deviceprofile;
pub mod handoff;
pub mod hotspot;
pub mod kv_sync;
pub mod remote_file;
pub(crate) mod trust_service;
pub(crate) mod upgrade_continuity;
pub(crate) mod rpc_adapters;

/// 官方辅助线路统一允许的 WLAN 线路信任等级集合（覆盖 `0x10`、`0x28`、`0x30`）。
pub(crate) const OFFICIAL_AUXILIARY_WIRE_TRUST_LEVELS: &[u32] = &[0x10, 0x28, 0x30];

/// 对外宣告且严格不入组（禁止触发 Wi-Fi P2P 切网）的官方辅助线路规范名清单。
#[cfg(test)]
pub(crate) const OFFICIAL_AUXILIARY_SERVICES: &[&str] = &[
    upgrade_continuity::SERVICE,
    notify_trans::rpc_handler::SERVICE,
    trust_service::SERVICE,
    "com.milink.service:universalClipboard",
    messenger::channel_adapter::SERVICE_NAME,
    "com.milink.service:DistDatabaseService",
    "com.milink.service:shared_channel",
    "com.xiaomi.hyperConnect:LyraAccountApService",
    "com.milink.service:miplayService",
    "com.xiaomi.mirror:RecentApps",
];

/// 构造官方辅助线路的统一 WLAN 兼容配置（严格不入组）。
///
/// 所有不涉及 P2P 切网的官方辅助线路均应由此唯一出口派生 `WlanChannelProfile`，
/// 避免漏配而回落到仅放行 `0x10` 的默认值或误开启 `allow_p2p_upgrade`。
pub(crate) fn auxiliary_wlan_profile(
    default_wire_trust: u32,
    allow_unwrapped_rpc: bool,
) -> interconnect_core::sdk::WlanChannelProfile {
    interconnect_core::sdk::WlanChannelProfile {
        allowed_wire_trust_levels: OFFICIAL_AUXILIARY_WIRE_TRUST_LEVELS.to_vec(),
        default_wire_trust,
        compatible_socket_response: true,
        allow_unwrapped_rpc,
        allow_p2p_upgrade: false,
        accept_p2p_upgrade_fallback: false,
        lan_fallback_wire_service: None,
        lan_fallback_probe_wire_service: None,
        ..Default::default()
    }
}

/// 各业务能力位掩码（按固定位分配，用于对外宣告与会话能力聚合）。
pub mod service_mask {
    pub const FILE_TRANSFER: u32 = 1 << 1; // MiShare / CrossFileShare 文件互传
    pub const MIRROR: u32 = 1 << 3; // 屏幕镜像与投屏（miplayService）
    pub const SHARED_CHANNEL: u32 = 1 << 5; // shared_channel 通用共享通道
    pub const DEVICE_PROFILE: u32 = 1 << 6; // deviceprofile 设备信息同步
    pub const NOTIFY_TRANS: u32 = 1 << 7; // notifi_trans 通知流转主题
    pub const MESSENGER: u32 = 1 << 8; // CrossDeviceMessenger 跨设备消息
    pub const HANDOFF: u32 = 1 << 9; // app handoff / 应用接续
    pub const AIOT_ACTION: u32 = 1 << 10; // aiot-spec AI 动作端点
    pub const HOTSPOT: u32 = 1 << 11; // LyraAccountApService 一键手机热点
    pub const REMOTE_FILE: u32 = 1 << 12; // DistributedFile + MiDFS/SMB + Mirror 65538 远程文件
}

/// 每个互联业务插件实现的模块化契约。
pub trait InterconnectService: Send + Sync {
    /// 业务唯一服务名标识（例如 `"universalClipboard"`、`"CrossFileShare"`）。
    fn service_name(&self) -> &'static str;

    /// 表示该业务能力的服务位掩码。
    fn service_mask(&self) -> u32;

}

/// 承载已有业务队列的服务必须能够恢复 SDK 背压时未接受的报文。
pub(crate) trait PeerOutboundService: InterconnectService {
    fn take_peer_outbound(&self, peer_id: &str) -> Vec<Vec<u8>>;
    fn restore_peer_outbound(&self, peer_id: &str, packets: Vec<Vec<u8>>);
}
