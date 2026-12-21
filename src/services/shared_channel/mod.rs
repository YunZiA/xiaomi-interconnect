//! `shared_channel`：对应 `com.miui.circulate.channel.SharedChannelImpl`。
//!
//! 小米在每对设备之间维护一条可信共享通道（`ServerChannelOptions(48)`），
//! 并在其上复用多种流转业务（RingFind、DeviceProfile 等）：
//! - `server` 为 `InterconnectService` 入口；
//! - `protocol` 为线缆常量与 caller 前缀编解码；
//! - `router` 为业务分派路由表。

pub mod protocol;
pub mod router;
pub mod server;

pub use router::SharedChannelHandler;
pub use server::SharedChannelService;
