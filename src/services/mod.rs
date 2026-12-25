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
pub(crate) mod rpc_adapters;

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
