//! Reverse touch, key, scroll, and control message encoding for Cast / Screen Mirroring.
//!
//! Supports:
//! 1. The binary `ControlMessage` wire format parsed by
//!    `com.xiaomi.miplay.client.miracast.mirror.ControlMessageReader` (`Controller.java`):
//!    - `type = 0`: Inject keycode (`[0, action:u8, keycode:i32_be, meta_state:i32_be]`, 10 bytes)
//!    - `type = 1`: Inject text (`[1, len:u16_be, utf8...]`)
//!    - `type = 2`: Inject touch (`[2, action:u8, pointer_id:i64_be, x:i32_be, y:i32_be, w:u16_be, h:u16_be, pressure_u16:u16_be, buttons:i32_be]`, 22 bytes)
//!    - `type = 3`: Inject scroll (`[3, x:i32_be, y:i32_be, w:u16_be, h:u16_be, hscroll:i32_be, vscroll:i32_be]`, 21 bytes)
//!    - `type = 4`: Back or turn screen on (`[4]`, 1 byte)
//!    - `type = 5`: Expand notification panel (`[5]`, 1 byte)
//!    - `type = 6`: Collapse panels (`[6]`, 1 byte)
//!    - `type = 7`: Request clipboard text (`[7]`, 1 byte)
//!    - `type = 8`: Set clipboard text (`[8, len:u16_be, utf8...]`)
//!    - `type = 9`: Set screen power mode (`[9, mode:u8]`, 2 bytes)
//!    - `type = 10`: Rotate device (`[10]`, 1 byte)
//! 2. Normalized `AndroidMotionEvent` protobuf representation.

use anyhow::{bail, Context, Result};
use prost::Message;

use super::protocol::{
    proto_keyboard, FingerCoord, KeyboardKeyEvent, MirrorCastMessage, ProtoCommand, ProtoFinger,
    ProtoKeyboard, ProtoMouse,
};
/// `ControlMessage.TYPE_*` constants (`Controller.java:33-67` & `ControlMessageReader.java:110-139`).
pub mod control_msg_type {
    pub const INJECT_KEYCODE: u8 = 0;
    pub const INJECT_TEXT: u8 = 1;
    pub const INJECT_TOUCH_EVENT: u8 = 2;
    pub const INJECT_SCROLL_EVENT: u8 = 3;
    pub const BACK_OR_SCREEN_ON: u8 = 4;
    pub const EXPAND_NOTIFICATION_PANEL: u8 = 5;
    pub const COLLAPSE_PANELS: u8 = 6;
    pub const GET_CLIPBOARD: u8 = 7;
    pub const SET_CLIPBOARD: u8 = 8;
    pub const SET_SCREEN_POWER_MODE: u8 = 9;
    pub const ROTATE_DEVICE: u8 = 10;
}

/// Android MotionEvent action constants from `<android/input.h>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionAction {
    Down = 0,
    Up = 1,
    Move = 2,
    Cancel = 3,
}

impl From<i32> for MotionAction {
    fn from(val: i32) -> Self {
        match val {
            0 => Self::Down,
            1 => Self::Up,
            2 => Self::Move,
            _ => Self::Cancel,
        }
    }
}

/// Screen position carrying pixel coordinates and reference screen dimensions (`Position.java`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlPosition {
    pub x: i32,
    pub y: i32,
    pub screen_width: u16,
    pub screen_height: u16,
}

/// Binary control message matching `com.xiaomi.miplay.client.miracast.mirror.ControlMessage`.
#[derive(Debug, Clone, PartialEq)]
pub enum MirrorControlMessage {
    InjectKeycode {
        action: u8,
        keycode: i32,
        meta_state: i32,
    },
    InjectText(String),
    InjectTouch {
        action: u8,
        pointer_id: i64,
        position: ControlPosition,
        pressure: f32,
        buttons: i32,
    },
    InjectScroll {
        position: ControlPosition,
        hscroll: i32,
        vscroll: i32,
    },
    BackOrScreenOn,
    ExpandNotificationPanel,
    CollapsePanels,
    GetClipboard,
    SetClipboard(String),
    SetScreenPowerMode(u8),
    RotateDevice,
}

impl MirrorControlMessage {
    /// Encode into the exact byte layout consumed by `ControlMessageReader.java`.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::InjectKeycode {
                action,
                keycode,
                meta_state,
            } => {
                let mut buf = Vec::with_capacity(10);
                buf.push(control_msg_type::INJECT_KEYCODE);
                buf.push(*action);
                buf.extend_from_slice(&keycode.to_be_bytes());
                buf.extend_from_slice(&meta_state.to_be_bytes());
                buf
            }
            Self::InjectText(text) => {
                let bytes = text.as_bytes();
                let len = bytes.len().min(300) as u16;
                let mut buf = Vec::with_capacity(3 + usize::from(len));
                buf.push(control_msg_type::INJECT_TEXT);
                buf.extend_from_slice(&len.to_be_bytes());
                buf.extend_from_slice(&bytes[..usize::from(len)]);
                buf
            }
            Self::InjectTouch {
                action,
                pointer_id,
                position,
                pressure,
                buttons,
            } => {
                let mut buf = Vec::with_capacity(22);
                buf.push(control_msg_type::INJECT_TOUCH_EVENT);
                buf.push(*action);
                buf.extend_from_slice(&pointer_id.to_be_bytes());
                buf.extend_from_slice(&position.x.to_be_bytes());
                buf.extend_from_slice(&position.y.to_be_bytes());
                buf.extend_from_slice(&position.screen_width.to_be_bytes());
                buf.extend_from_slice(&position.screen_height.to_be_bytes());
                let p_u16 = if *pressure >= 1.0 {
                    0xFFFFu16
                } else if *pressure <= 0.0 {
                    0u16
                } else {
                    (*pressure * 65536.0) as u16
                };
                buf.extend_from_slice(&p_u16.to_be_bytes());
                buf.extend_from_slice(&buttons.to_be_bytes());
                buf
            }
            Self::InjectScroll {
                position,
                hscroll,
                vscroll,
            } => {
                let mut buf = Vec::with_capacity(21);
                buf.push(control_msg_type::INJECT_SCROLL_EVENT);
                buf.extend_from_slice(&position.x.to_be_bytes());
                buf.extend_from_slice(&position.y.to_be_bytes());
                buf.extend_from_slice(&position.screen_width.to_be_bytes());
                buf.extend_from_slice(&position.screen_height.to_be_bytes());
                buf.extend_from_slice(&hscroll.to_be_bytes());
                buf.extend_from_slice(&vscroll.to_be_bytes());
                buf
            }
            Self::BackOrScreenOn => vec![control_msg_type::BACK_OR_SCREEN_ON],
            Self::ExpandNotificationPanel => vec![control_msg_type::EXPAND_NOTIFICATION_PANEL],
            Self::CollapsePanels => vec![control_msg_type::COLLAPSE_PANELS],
            Self::GetClipboard => vec![control_msg_type::GET_CLIPBOARD],
            Self::SetClipboard(text) => {
                let bytes = text.as_bytes();
                let len = bytes.len().min(4093) as u16;
                let mut buf = Vec::with_capacity(3 + usize::from(len));
                buf.push(control_msg_type::SET_CLIPBOARD);
                buf.extend_from_slice(&len.to_be_bytes());
                buf.extend_from_slice(&bytes[..usize::from(len)]);
                buf
            }
            Self::SetScreenPowerMode(mode) => vec![control_msg_type::SET_SCREEN_POWER_MODE, *mode],
            Self::RotateDevice => vec![control_msg_type::ROTATE_DEVICE],
        }
    }

    /// Decode a binary `ControlMessage` as implemented in `ControlMessageReader.java`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let Some(&msg_type) = bytes.first() else {
            bail!("Empty MirrorControlMessage buffer");
        };
        let rest = &bytes[1..];
        match msg_type {
            control_msg_type::INJECT_KEYCODE => {
                if rest.len() < 9 {
                    bail!("INJECT_KEYCODE payload too short");
                }
                let action = rest[0];
                let keycode = i32::from_be_bytes([rest[1], rest[2], rest[3], rest[4]]);
                let meta_state = i32::from_be_bytes([rest[5], rest[6], rest[7], rest[8]]);
                Ok(Self::InjectKeycode {
                    action,
                    keycode,
                    meta_state,
                })
            }
            control_msg_type::INJECT_TEXT => {
                if rest.len() < 2 {
                    bail!("INJECT_TEXT missing length");
                }
                let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                if rest.len() < 2 + len {
                    bail!("INJECT_TEXT payload truncated");
                }
                let text = std::str::from_utf8(&rest[2..2 + len])
                    .context("INJECT_TEXT invalid UTF-8")?
                    .to_string();
                Ok(Self::InjectText(text))
            }
            control_msg_type::INJECT_TOUCH_EVENT => {
                if rest.len() < 21 {
                    bail!("INJECT_TOUCH_EVENT payload too short");
                }
                let action = rest[0];
                let pointer_id = i64::from_be_bytes([
                    rest[1], rest[2], rest[3], rest[4], rest[5], rest[6], rest[7], rest[8],
                ]);
                let x = i32::from_be_bytes([rest[9], rest[10], rest[11], rest[12]]);
                let y = i32::from_be_bytes([rest[13], rest[14], rest[15], rest[16]]);
                let screen_width = u16::from_be_bytes([rest[17], rest[18]]);
                let screen_height = u16::from_be_bytes([rest[19], rest[20]]);
                let p_u16 = u16::from_be_bytes([rest[21], rest[22]]);
                let pressure = if p_u16 == 0xFFFF {
                    1.0
                } else {
                    f32::from(p_u16) / 65536.0
                };
                let buttons = i32::from_be_bytes([rest[23], rest[24], rest[25], rest[26]]);
                Ok(Self::InjectTouch {
                    action,
                    pointer_id,
                    position: ControlPosition {
                        x,
                        y,
                        screen_width,
                        screen_height,
                    },
                    pressure,
                    buttons,
                })
            }
            control_msg_type::INJECT_SCROLL_EVENT => {
                if rest.len() < 20 {
                    bail!("INJECT_SCROLL_EVENT payload too short");
                }
                let x = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
                let y = i32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
                let screen_width = u16::from_be_bytes([rest[8], rest[9]]);
                let screen_height = u16::from_be_bytes([rest[10], rest[11]]);
                let hscroll = i32::from_be_bytes([rest[12], rest[13], rest[14], rest[15]]);
                let vscroll = i32::from_be_bytes([rest[16], rest[17], rest[18], rest[19]]);
                Ok(Self::InjectScroll {
                    position: ControlPosition {
                        x,
                        y,
                        screen_width,
                        screen_height,
                    },
                    hscroll,
                    vscroll,
                })
            }
            control_msg_type::BACK_OR_SCREEN_ON => Ok(Self::BackOrScreenOn),
            control_msg_type::EXPAND_NOTIFICATION_PANEL => Ok(Self::ExpandNotificationPanel),
            control_msg_type::COLLAPSE_PANELS => Ok(Self::CollapsePanels),
            control_msg_type::GET_CLIPBOARD => Ok(Self::GetClipboard),
            control_msg_type::SET_CLIPBOARD => {
                if rest.len() < 2 {
                    bail!("SET_CLIPBOARD missing length");
                }
                let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                if rest.len() < 2 + len {
                    bail!("SET_CLIPBOARD payload truncated");
                }
                let text = std::str::from_utf8(&rest[2..2 + len])
                    .context("SET_CLIPBOARD invalid UTF-8")?
                    .to_string();
                Ok(Self::SetClipboard(text))
            }
            control_msg_type::SET_SCREEN_POWER_MODE => {
                if rest.is_empty() {
                    bail!("SET_SCREEN_POWER_MODE missing mode");
                }
                Ok(Self::SetScreenPowerMode(rest[0]))
            }
            control_msg_type::ROTATE_DEVICE => Ok(Self::RotateDevice),
            other => bail!("Unknown MirrorControlMessage type: {other}"),
        }
    }
}

/// Reverse touch event packet sent from PC to phone.
#[derive(Clone, PartialEq, Message)]
pub struct AndroidMotionEvent {
    #[prost(int32, tag = "1")]
    pub action: i32,
    #[prost(float, tag = "2")]
    pub x_normalized: f32, // [0.0, 1.0]
    #[prost(float, tag = "3")]
    pub y_normalized: f32, // [0.0, 1.0]
    #[prost(int32, tag = "4")]
    pub pointer_id: i32,
    #[prost(float, tag = "5")]
    pub pressure: f32,
    #[prost(int64, tag = "6")]
    pub event_time_ms: i64,
}

/// Normalizer and builder for reverse touch, mouse, keyboard, and command injection events.
pub struct TouchInjector {
    window_width: f32,
    window_height: f32,
    phone_width: u32,
    phone_height: u32,
    phone_aspect_ratio: f32,
    session_id: u64,
    screen_id: u32,
}

impl TouchInjector {
    pub fn new(window_width: f32, window_height: f32, phone_aspect_ratio: f32) -> Self {
        let phone_height = 2400u32;
        let phone_width = if phone_aspect_ratio > 0.0 {
            ((phone_height as f32) * phone_aspect_ratio).round().max(1.0) as u32
        } else {
            1080
        };
        Self {
            window_width,
            window_height,
            phone_width,
            phone_height,
            phone_aspect_ratio,
            session_id: 0,
            screen_id: 0,
        }
    }

    pub fn with_screen(
        session_id: u64,
        screen_id: u32,
        window_width: f32,
        window_height: f32,
        phone_width: u32,
        phone_height: u32,
    ) -> Self {
        let w = phone_width.max(1);
        let h = phone_height.max(1);
        Self {
            window_width,
            window_height,
            phone_width: w,
            phone_height: h,
            phone_aspect_ratio: (w as f32) / (h as f32),
            session_id,
            screen_id,
        }
    }

    pub fn set_session_screen(&mut self, session_id: u64, screen_id: u32) {
        self.session_id = session_id;
        self.screen_id = screen_id;
    }

    /// Update rendering window dimensions.
    pub fn update_window_geometry(&mut self, width: f32, height: f32) {
        self.window_width = width;
        self.window_height = height;
    }

    /// Update phone target display resolution (`width`, `height`) from `ScreenConfigurationChangedMessage`.
    pub fn update_phone_resolution(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.phone_width = width;
            self.phone_height = height;
            self.phone_aspect_ratio = (width as f32) / (height as f32);
        }
    }

    /// Update phone screen aspect ratio (`width / height`) reported via `cmd = 10001`.
    pub fn update_phone_aspect_ratio(&mut self, aspect_ratio: f32) {
        if aspect_ratio > 0.0 {
            self.phone_aspect_ratio = aspect_ratio;
            self.phone_width = ((self.phone_height as f32) * aspect_ratio).round().max(1.0) as u32;
        }
    }

    /// Convert local window pixel coordinate to normalized [0.0, 1.0] phone coordinate.
    pub fn normalize_coordinates(&self, local_x: f32, local_y: f32) -> (f32, f32) {
        let norm_x = (local_x / self.window_width.max(1.0)).clamp(0.0, 1.0);
        let norm_y = (local_y / self.window_height.max(1.0)).clamp(0.0, 1.0);
        (norm_x, norm_y)
    }

    /// Convert local window coordinates to phone screen pixel coordinates (`0..phone_width`, `0..phone_height`).
    pub fn map_to_phone_pixels(&self, local_x: f32, local_y: f32) -> (i32, i32) {
        let (nx, ny) = self.normalize_coordinates(local_x, local_y);
        let px = (nx * (self.phone_width as f32)).round() as i32;
        let py = (ny * (self.phone_height as f32)).round() as i32;
        (
            px.clamp(0, self.phone_width as i32),
            py.clamp(0, self.phone_height as i32),
        )
    }

    /// Build a `com.xiaomi.mirror:cast` `ProtoFinger` (`type = 34`) message for single-finger touch.
    pub fn build_proto_finger(
        &self,
        action: MotionAction,
        local_x: f32,
        local_y: f32,
        pointer_id: i32,
    ) -> MirrorCastMessage {
        let (px, py) = self.map_to_phone_pixels(local_x, local_y);
        MirrorCastMessage::Finger(ProtoFinger {
            session_id: self.session_id,
            screen_id: self.screen_id,
            action: action as i32,
            coords: vec![FingerCoord {
                x: px,
                y: py,
                pointer_id,
            }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        })
    }

    /// Build a `com.xiaomi.mirror:cast` `ProtoFinger` (`type = 34`) message for multi-touch gestures.
    pub fn build_proto_multi_finger(
        &self,
        action: i32,
        touches: &[(f32, f32, i32)],
    ) -> MirrorCastMessage {
        let coords: Vec<FingerCoord> = touches
            .iter()
            .map(|&(lx, ly, pid)| {
                let (px, py) = self.map_to_phone_pixels(lx, ly);
                FingerCoord {
                    x: px,
                    y: py,
                    pointer_id: pid,
                }
            })
            .collect();
        let count = coords.len() as i32;
        MirrorCastMessage::Finger(ProtoFinger {
            session_id: self.session_id,
            screen_id: self.screen_id,
            action,
            coords,
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: count,
        })
    }

    /// Build a `com.xiaomi.mirror:cast` `ProtoMouse` (`type = 3`) message.
    pub fn build_proto_mouse(
        &self,
        action: i32,
        state: u32,
        local_x: f32,
        local_y: f32,
        scroll_delta: i32,
    ) -> MirrorCastMessage {
        let (px, py) = self.map_to_phone_pixels(local_x, local_y);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        MirrorCastMessage::Mouse(ProtoMouse {
            session_id: self.session_id,
            screen_id: self.screen_id,
            action,
            state,
            x: px,
            y: py,
            scroll_delta,
            event_time: now_ms,
        })
    }

    /// Build a `com.xiaomi.mirror:cast` `ProtoKeyboard` (`type = 4`) Android key event message.
    pub fn build_proto_key(&self, android_keycode: u32, meta_info: u32, down: bool) -> MirrorCastMessage {
        MirrorCastMessage::Keyboard(ProtoKeyboard {
            session_id: self.session_id,
            screen_id: self.screen_id,
            is_android_key: true,
            input_type: Some(proto_keyboard::InputType::KeyEvent(KeyboardKeyEvent {
                code: android_keycode,
                meta_info,
                down,
            })),
        })
    }

    /// Build a `com.xiaomi.mirror:cast` `ProtoKeyboard` (`type = 4`) direct UTF-8 text injection message.
    pub fn build_proto_text(&self, text: impl Into<String>) -> MirrorCastMessage {
        MirrorCastMessage::Keyboard(ProtoKeyboard {
            session_id: self.session_id,
            screen_id: self.screen_id,
            is_android_key: false,
            input_type: Some(proto_keyboard::InputType::Text(text.into())),
        })
    }

    /// Build a `com.xiaomi.mirror:cast` `ProtoCommand` (`type = 9`) navigation key (`HOME=0`, `BACK=1`, `MENU=2`).
    pub fn build_proto_command(&self, command_type: i32, down: bool) -> MirrorCastMessage {
        MirrorCastMessage::Command(ProtoCommand {
            screen_id: self.screen_id,
            down,
            command_type,
        })
    }

    /// Build a binary `MirrorControlMessage::InjectTouch` for the given action and local coordinates.
    pub fn build_control_touch(&self, action: MotionAction, local_x: f32, local_y: f32) -> MirrorControlMessage {
        let (nx, ny) = self.normalize_coordinates(local_x, local_y);
        let w = (self.window_width.max(1.0) as u16).max(1);
        let h = (self.window_height.max(1.0) as u16).max(1);
        MirrorControlMessage::InjectTouch {
            action: action as u8,
            pointer_id: 0,
            position: ControlPosition {
                x: (nx * f32::from(w)).round() as i32,
                y: (ny * f32::from(h)).round() as i32,
                screen_width: w,
                screen_height: h,
            },
            pressure: if action == MotionAction::Up { 0.0 } else { 1.0 },
            buttons: if action == MotionAction::Up { 0 } else { 1 },
        }
    }

    /// Build a touch down event.
    pub fn pointer_down(&self, local_x: f32, local_y: f32) -> AndroidMotionEvent {
        let (x, y) = self.normalize_coordinates(local_x, local_y);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        AndroidMotionEvent {
            action: MotionAction::Down as i32,
            x_normalized: x,
            y_normalized: y,
            pointer_id: 0,
            pressure: 1.0,
            event_time_ms: now,
        }
    }

    /// Build a touch move event.
    pub fn pointer_move(&self, local_x: f32, local_y: f32) -> AndroidMotionEvent {
        let (x, y) = self.normalize_coordinates(local_x, local_y);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        AndroidMotionEvent {
            action: MotionAction::Move as i32,
            x_normalized: x,
            y_normalized: y,
            pointer_id: 0,
            pressure: 1.0,
            event_time_ms: now,
        }
    }

    /// Build a touch up event.
    pub fn pointer_up(&self, local_x: f32, local_y: f32) -> AndroidMotionEvent {
        let (x, y) = self.normalize_coordinates(local_x, local_y);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        AndroidMotionEvent {
            action: MotionAction::Up as i32,
            x_normalized: x,
            y_normalized: y,
            pointer_id: 0,
            pressure: 0.0,
            event_time_ms: now,
        }
    }

    pub fn encode_event(event: &AndroidMotionEvent) -> Vec<u8> {
        event.encode_to_vec()
    }

    pub fn decode_event(bytes: &[u8]) -> Result<AndroidMotionEvent> {
        AndroidMotionEvent::decode(bytes).context("Failed to decode AndroidMotionEvent")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_control_message_binary_roundtrip() {
        let injector = TouchInjector::new(1080.0, 2400.0, 0.45);
        let touch = injector.build_control_touch(MotionAction::Down, 540.0, 1200.0);
        let bytes = touch.encode();
        assert_eq!(bytes.len(), 28); // 1B type + 27B payload
        let decoded = MirrorControlMessage::decode(&bytes).unwrap();
        assert_eq!(decoded, touch);
    }

    #[test]
    fn duo_screen_proto_finger_mouse_key_command_roundtrip() {
        use crate::services::mirror::protocol::{command_type, mouse_action, mouse_state, msg_type};

        let injector = TouchInjector::with_screen(77, 0, 540.0, 1200.0, 1080, 2400);

        let finger_msg = injector.build_proto_finger(MotionAction::Down, 270.0, 600.0, 0);
        let finger_bytes = finger_msg.encode();
        assert_eq!(finger_bytes[0], msg_type::FINGER);
        let decoded_finger = MirrorCastMessage::decode(&finger_bytes).unwrap();
        assert_eq!(decoded_finger, finger_msg);
        if let MirrorCastMessage::Finger(f) = decoded_finger {
            assert_eq!(f.coords[0].x, 540);
            assert_eq!(f.coords[0].y, 1200);
        } else {
            panic!("expected Finger");
        }

        let mouse_msg = injector.build_proto_mouse(
            mouse_action::MOVE,
            mouse_state::LEFT_HOLD,
            135.0,
            300.0,
            0,
        );
        let mouse_bytes = mouse_msg.encode();
        assert_eq!(mouse_bytes[0], msg_type::MOUSE);
        assert_eq!(MirrorCastMessage::decode(&mouse_bytes).unwrap(), mouse_msg);

        let key_msg = injector.build_proto_key(66, 0, true);
        let key_bytes = key_msg.encode();
        assert_eq!(key_bytes[0], msg_type::KEYBOARD);
        assert_eq!(MirrorCastMessage::decode(&key_bytes).unwrap(), key_msg);

        let cmd_msg = injector.build_proto_command(command_type::BACK, true);
        let cmd_bytes = cmd_msg.encode();
        assert_eq!(cmd_bytes[0], msg_type::COMMAND);
        assert_eq!(MirrorCastMessage::decode(&cmd_bytes).unwrap(), cmd_msg);
    }
}
