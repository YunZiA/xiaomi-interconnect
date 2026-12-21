//! Synergy cross-screen input sharing protocol and evdev/Android mapping.
//!
//! Service: `com.xiaomi.mirror:synergy`
//! Implements low-latency pointer motion, button clicks, key injection, and edge crossing RPC.

use anyhow::{Context, Result};
use prost::Message;


/// Android KeyEvent action codes from <android/keycodes.h>.
pub mod android_action {
    pub const ACTION_DOWN: i32 = 0;
    pub const ACTION_UP: i32 = 1;
    pub const ACTION_MULTIPLE: i32 = 2;
}

/// Common Android KeyEvent codes.
pub mod android_keycode {
    pub const KEYCODE_UNKNOWN: i32 = 0;
    pub const KEYCODE_HOME: i32 = 3;
    pub const KEYCODE_BACK: i32 = 4;
    pub const KEYCODE_A: i32 = 29;
    pub const KEYCODE_B: i32 = 30;
    pub const KEYCODE_C: i32 = 31;
    pub const KEYCODE_D: i32 = 32;
    pub const KEYCODE_E: i32 = 33;
    pub const KEYCODE_F: i32 = 34;
    pub const KEYCODE_G: i32 = 35;
    pub const KEYCODE_H: i32 = 36;
    pub const KEYCODE_I: i32 = 37;
    pub const KEYCODE_J: i32 = 38;
    pub const KEYCODE_K: i32 = 39;
    pub const KEYCODE_L: i32 = 40;
    pub const KEYCODE_M: i32 = 41;
    pub const KEYCODE_N: i32 = 42;
    pub const KEYCODE_O: i32 = 43;
    pub const KEYCODE_P: i32 = 44;
    pub const KEYCODE_Q: i32 = 45;
    pub const KEYCODE_R: i32 = 46;
    pub const KEYCODE_S: i32 = 47;
    pub const KEYCODE_T: i32 = 48;
    pub const KEYCODE_U: i32 = 49;
    pub const KEYCODE_V: i32 = 50;
    pub const KEYCODE_W: i32 = 51;
    pub const KEYCODE_X: i32 = 52;
    pub const KEYCODE_Y: i32 = 53;
    pub const KEYCODE_Z: i32 = 54;
    pub const KEYCODE_SPACE: i32 = 62;
    pub const KEYCODE_ENTER: i32 = 66;
    pub const KEYCODE_DEL: i32 = 67; // Backspace
    pub const KEYCODE_ESCAPE: i32 = 111;
    pub const KEYCODE_FORWARD_DEL: i32 = 112; // Delete
    pub const KEYCODE_CTRL_LEFT: i32 = 113;
    pub const KEYCODE_CTRL_RIGHT: i32 = 114;
    pub const KEYCODE_CAPS_LOCK: i32 = 115;
    pub const KEYCODE_SCROLL_LOCK: i32 = 116;
    pub const KEYCODE_META_LEFT: i32 = 117; // Super/Windows key
    pub const KEYCODE_META_RIGHT: i32 = 118;
}

/// Map Linux evdev scan code (`KEY_*`) to Android `KeyEvent` code.
pub fn evdev_to_android_keycode(evdev_code: u16) -> i32 {
    match evdev_code {
        1 => android_keycode::KEYCODE_ESCAPE,
        14 => android_keycode::KEYCODE_DEL,
        15 => 61, // KEYCODE_TAB
        28 => android_keycode::KEYCODE_ENTER,
        29 => android_keycode::KEYCODE_CTRL_LEFT,
        30 => android_keycode::KEYCODE_A,
        31 => android_keycode::KEYCODE_S,
        32 => android_keycode::KEYCODE_D,
        33 => android_keycode::KEYCODE_F,
        34 => android_keycode::KEYCODE_G,
        35 => android_keycode::KEYCODE_H,
        36 => android_keycode::KEYCODE_J,
        37 => android_keycode::KEYCODE_K,
        38 => android_keycode::KEYCODE_L,
        42 => 59, // KEYCODE_SHIFT_LEFT
        44 => android_keycode::KEYCODE_Z,
        45 => android_keycode::KEYCODE_X,
        46 => android_keycode::KEYCODE_C,
        47 => android_keycode::KEYCODE_V,
        48 => android_keycode::KEYCODE_B,
        49 => android_keycode::KEYCODE_N,
        50 => android_keycode::KEYCODE_M,
        56 => 57, // KEYCODE_ALT_LEFT
        57 => android_keycode::KEYCODE_SPACE,
        58 => android_keycode::KEYCODE_CAPS_LOCK,
        102 => android_keycode::KEYCODE_HOME,
        111 => android_keycode::KEYCODE_FORWARD_DEL,
        125 => android_keycode::KEYCODE_META_LEFT,
        _ => android_keycode::KEYCODE_UNKNOWN,
    }
}

/// Map Android `KeyEvent` code back to Linux evdev scan code.
pub fn android_to_evdev_keycode(android_code: i32) -> u16 {
    match android_code {
        android_keycode::KEYCODE_ESCAPE => 1,
        android_keycode::KEYCODE_DEL => 14,
        61 => 15,
        android_keycode::KEYCODE_ENTER => 28,
        android_keycode::KEYCODE_CTRL_LEFT => 29,
        android_keycode::KEYCODE_A => 30,
        android_keycode::KEYCODE_S => 31,
        android_keycode::KEYCODE_D => 32,
        android_keycode::KEYCODE_F => 33,
        android_keycode::KEYCODE_G => 34,
        android_keycode::KEYCODE_H => 35,
        android_keycode::KEYCODE_J => 36,
        android_keycode::KEYCODE_K => 37,
        android_keycode::KEYCODE_L => 38,
        59 => 42,
        android_keycode::KEYCODE_Z => 44,
        android_keycode::KEYCODE_X => 45,
        android_keycode::KEYCODE_C => 46,
        android_keycode::KEYCODE_V => 47,
        android_keycode::KEYCODE_B => 48,
        android_keycode::KEYCODE_N => 49,
        android_keycode::KEYCODE_M => 50,
        57 => 56,
        android_keycode::KEYCODE_SPACE => 57,
        android_keycode::KEYCODE_CAPS_LOCK => 58,
        android_keycode::KEYCODE_HOME => 102,
        android_keycode::KEYCODE_FORWARD_DEL => 111,
        android_keycode::KEYCODE_META_LEFT => 125,
        _ => 0,
    }
}

/// Pointer motion and button event packet for Synergy.
#[derive(Clone, PartialEq, Message)]
pub struct SynergyPointerEvent {
    #[prost(int32, tag = "1")]
    pub dx: i32,
    #[prost(int32, tag = "2")]
    pub dy: i32,
    #[prost(float, tag = "3")]
    pub abs_x_normalized: f32, // [0.0, 1.0]
    #[prost(float, tag = "4")]
    pub abs_y_normalized: f32, // [0.0, 1.0]
    #[prost(int32, tag = "5")]
    pub buttons_mask: i32, // 1=Left, 2=Right, 4=Middle
    #[prost(float, tag = "6")]
    pub wheel_delta: f32,
}

/// Keyboard key event packet for Synergy.
#[derive(Clone, PartialEq, Message)]
pub struct SynergyKeyEvent {
    #[prost(int32, tag = "1")]
    pub android_keycode: i32,
    #[prost(int32, tag = "2")]
    pub action: i32, // 0=down, 1=up
    #[prost(int32, tag = "3")]
    pub meta_state: i32,
}

impl SynergyPointerEvent {
    pub fn new_relative(dx: i32, dy: i32, buttons_mask: i32) -> Self {
        Self {
            dx,
            dy,
            abs_x_normalized: 0.0,
            abs_y_normalized: 0.0,
            buttons_mask,
            wheel_delta: 0.0,
        }
    }

    pub fn new_wheel(wheel_delta: f32) -> Self {
        Self {
            dx: 0,
            dy: 0,
            abs_x_normalized: 0.0,
            abs_y_normalized: 0.0,
            buttons_mask: 0,
            wheel_delta,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("Failed to decode SynergyPointerEvent")
    }
}

impl SynergyKeyEvent {
    pub fn new(evdev_code: u16, pressed: bool) -> Self {
        Self {
            android_keycode: evdev_to_android_keycode(evdev_code),
            action: if pressed {
                android_action::ACTION_DOWN
            } else {
                android_action::ACTION_UP
            },
            meta_state: 0,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("Failed to decode SynergyKeyEvent")
    }
}

/// Host-side input injection for cross-screen control.
///
/// Xiaomi's Android synergy path is a Binder service
/// (`SynergyController`/`MiuiSynergySdk`) with no LAN wire format in the
/// decompiled APK, so this type is *not* an `InterconnectService`: it decodes
/// the host API's pointer/key events into `/dev/uinput`. A future real synergy
/// transport can feed these same events.
pub struct SynergyService {
    input: std::sync::RwLock<Option<crate::platform::uinput::VirtualInputDevice>>,
}

impl Default for SynergyService {
    fn default() -> Self {
        Self::new()
    }
}

impl SynergyService {
    pub fn new() -> Self {
        let device = match crate::platform::uinput::VirtualInputDevice::create(
            "Xiaomi Interconnect Synergy",
        ) {
            Ok(device) => Some(device),
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "Synergy input injection unavailable; /dev/uinput not writable"
                );
                None
            }
        };
        Self {
            input: std::sync::RwLock::new(device),
        }
    }

    /// Inject a pointer event decoded from the host API.
    pub fn handle_pointer(&self, event: &SynergyPointerEvent) {
        self.inject_pointer(event);
    }

    /// Inject a key event decoded from the host API.
    pub fn handle_key(&self, event: &SynergyKeyEvent) {
        self.inject_key(event);
    }

    /// Whether `/dev/uinput` was available at start-up.
    pub fn has_input_device(&self) -> bool {
        self.input.read().unwrap().is_some()
    }

    fn inject_pointer(&self, event: &SynergyPointerEvent) {
        let guard = self.input.read().unwrap();
        let Some(device) = guard.as_ref() else {
            return;
        };
        if event.dx != 0 || event.dy != 0 {
            if let Err(err) = device.emit_mouse_motion(event.dx, event.dy) {
                tracing::warn!(?err, "Synergy pointer motion injection failed");
            }
        }
        let buttons = [
            (crate::platform::uinput::BTN_LEFT, 1),
            (crate::platform::uinput::BTN_RIGHT, 2),
            (crate::platform::uinput::BTN_MIDDLE, 4),
        ];
        for (code, mask) in buttons {
            let pressed = event.buttons_mask & mask != 0;
            if let Err(err) = device.emit_mouse_button(code, pressed) {
                tracing::warn!(?err, "Synergy mouse button injection failed");
            }
        }
        if event.wheel_delta != 0.0 {
            let steps = event.wheel_delta.round() as i32;
            if let Err(err) =
                device.emit_event(crate::platform::uinput::EV_REL, crate::platform::uinput::REL_WHEEL, steps)
            {
                tracing::warn!(?err, "Synergy wheel injection failed");
            }
        }
    }

    fn inject_key(&self, event: &SynergyKeyEvent) {
        let guard = self.input.read().unwrap();
        let Some(device) = guard.as_ref() else {
            return;
        };
        let evdev = android_to_evdev_keycode(event.android_keycode);
        if evdev == 0 {
            return;
        }
        let pressed = event.action == android_action::ACTION_DOWN
            || event.action == android_action::ACTION_MULTIPLE;
        if let Err(err) = device.emit_key(evdev, pressed) {
            tracing::warn!(?err, "Synergy key injection failed");
        }
    }
}
