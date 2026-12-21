//! Host-side cross-screen input injection (no APK wire protocol confirmed).

pub mod capabilities;
pub mod protocol;
pub mod session_manager;

pub use protocol::{
    android_to_evdev_keycode, evdev_to_android_keycode, SynergyKeyEvent,
    SynergyPointerEvent, SynergyService,
};
