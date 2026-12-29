//! 小米澎湃互联妙享投屏 / 跨屏协同服务（`com.milink.service` / `com.xiaomi.mirror` / `com.xiaomi.miplay`）。
//!
//! 子模块职责：
//! - `lyra_adv`：Lyra `00070727` 广播 22 字节位打包结构与 `wlanMac` JSON 扩展
//! - `signaling`：`com.milink.service:miplayService` 信令协议与状态机
//! - `rtsp_sink`：Wi-Fi Display (WFD) + 小米 MiPlay RTSP 1.0 Sink 客户端
//! - `rtp_receiver`：RTP + MPEG-2 TS（PAT/PMT/PES）与 RFC 6184 NALU 解复用器
//! - `protocol`：`com.xiaomi.mirror:mirror_cast` 控制通道帧与 Protobuf 编解码
//! - `session`：投屏协议选择、`MiPlayCastSink` 接收器与会话生命周期管理
//! - `audio_sink`：桌面端低延迟音频解码（ADTS AAC / 小米 LPCM）与系统声卡播放
//! - `touch_injector`：反向多指触控、鼠标、按键与 `ControlMessage` 事件编码器

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod audio_sink;
pub(crate) mod lan;
pub mod lyra_adv;
mod media;
pub mod protocol;
pub mod rtp_receiver;
pub mod rtsp_sink;
pub mod session;
pub mod signaling;
pub mod touch_injector;
pub mod wgpu_window;
pub(crate) mod ble_gatt;
pub(crate) mod channel_adapter;
pub(crate) mod recent_apps;
pub(crate) mod window_ipc;
