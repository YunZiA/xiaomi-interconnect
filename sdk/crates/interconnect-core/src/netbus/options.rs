//! NetBus 对端状态帧携带的运行状态枚举。
//!
//! 对应 `com.xiaomi.continuity.netbus.ScreenState`。

pub mod screen_state {
    pub const ON: i32 = 1;
    pub const OFF: i32 = 2;
    pub const UNLOCK: i32 = 3;
}
