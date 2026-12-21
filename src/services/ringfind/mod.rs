//! 响铃查找服务（`com.miui.circulate.ringfind`）：远程触发设备响铃。
//!
//! - `packet` 实现字节级线缆编解码（对应 `e.java` / `g.java` / `k.java`）；
//! - `service` 承载状态机（对应 `RingFindServiceImpl4Sharechannel`）以及
//!   `InterconnectService` / `SharedChannelHandler` 适配。

pub mod packet;
pub mod service;

pub(crate) mod ble_gatt;
pub(crate) mod channel_adapter;
#[cfg(test)]
mod wire_tests;
