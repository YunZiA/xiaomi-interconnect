//! NetBus runtime state tables carried in peer status frames.
//!
//! Mirrors `com.xiaomi.continuity.netbus.ScreenState`.

/// `com.xiaomi.continuity.netbus.ScreenState`.
pub mod screen_state {
    pub const ON: i32 = 1;
    pub const OFF: i32 = 2;
    pub const UNLOCK: i32 = 3;
}
