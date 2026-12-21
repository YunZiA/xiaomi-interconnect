//! 小米互联互通（Xiaomi Continuity）Linux 与 Windows 互操作适配层。
//!
//! 核心协议栈（认证、身份、设备模型、BLE/P2P/KCP 传输及 SDK 引擎）已下沉至
//! `interconnect-core` crate；本目录仅保留桌面端的过渡会话适配器与重导出，主要包括：
//! * `_lyra-mdns._udp.local.` 局域网发现与 PC 端 Lyra 广播；
//! * 小米账号引导与 P-256 CSR/证书签发，以及基于 KeyAgree 与同账号证书的 `AccountPair`；
//! * KCP 传输、NetBus 物理通道与 MessageCenter 逻辑通道帧编解码，支撑手机入站服务与 PC 出站实时会话；
//! * 双向信任广播密钥交换与 `universalClipboard`（`baseData` / `extendData`）载荷收发。
//!
//! 手机端发布的剪贴板载荷仅允许通过已认证的同账号逻辑通道写入本机剪贴板；
//! 原始 TCP 载荷绝不会被解释或作为剪贴板数据发送。

pub use interconnect_core::sdk::protocol::{auth, identity, device_type};
pub mod channel_rpc;
pub mod discovery;
pub mod netbus;
pub mod networking;
pub mod session;
pub use interconnect_core::sdk;
pub mod transport;
pub mod wire;

