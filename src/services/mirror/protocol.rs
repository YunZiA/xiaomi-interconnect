//! Xiaomi Mirror / MiUI+ (`com.xiaomi.mirror:cast`) control & input protocol (`ProtocolV1` / `duo.screen`).
//!
//! Mirrors `decompiled/com.xiaomi.mirror`:
//! - `p194y3/z.java` (`com.xiaomi.mirror:cast` Continuity Channel service, trust level 16, medium WLAN 128)
//! - `com.xiaomi.mirror.message.MessageConvert` & `MessageCodec` (`[type: u8][length: u32_le][protobuf]`)
//! - `com.xiaomi.mirror.message.ProtocolV1` (`TYPE_HANDSHAKE = 1`, `TYPE_MOUSE = 3`, `TYPE_KEYBOARD = 4`,
//!   `TYPE_SCREEN_CONFIGURATION_CHANGED = 5`, `TYPE_COMMAND = 9`, `TYPE_SCREEN_ACTION = 12`,
//!   `TYPE_DEVICE_INFO = 16`, `TYPE_SIMPLE_EVENT = 18`, `TYPE_FINGER = 34`, `TYPE_UPDATE_MIRROR_PORT = 55`)
//! - `com.xiaomi.mirror.message.CommonMessageHandler` & `com.xiaomi.mirror.sink.e` (`SinkViewController`)

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{bail, Context, Result};
use prost::Message;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::services::mirror::signaling::DEFAULT_MIRROR_RTSP_PORT;
use crate::services::{service_mask, InterconnectService};

/// Continuity Channel service name registered by `p194y3/z.java:1064-1066`.
pub const MIRROR_CAST_PACKAGE: &str = "com.xiaomi.mirror";
pub const MIRROR_CAST_SERVICE_ID: &str = "cast";
pub const MIRROR_CAST_FULL_SERVICE_NAME: &str = "com.xiaomi.mirror:cast";
pub const MIRROR_CAR_CAST_SERVICE_ID: &str = "car-cast";
pub const MIRROR_INPUT_SERVICE_ID: &str = "mirror_cast";
pub const MIRROR_INPUT_FULL_SERVICE_NAME: &str = "com.xiaomi.mirror:mirror_cast";
pub const MIRROR_CAST_TRUST_LEVEL: u32 = 48;
pub const MIRROR_DIRECT_TCP_PORT: u16 = 65502;

/// Fixed header size of `MessageConvert` frames (`[type: u8][len: u32_le]`).
pub const MESSAGE_CONVERT_HEADER_LEN: usize = 5;
/// Maximum sanity limit for a single `MessageConvert` frame (16 MiB).
pub const MAX_MESSAGE_CONVERT_PAYLOAD_LEN: usize = 16 * 1024 * 1024;

/// `ProtocolV1.TYPE_*` message type identifiers (`ProtocolV1.java:5-81`).
pub mod msg_type {
    pub const HEARTBEAT: u8 = 0;
    pub const HANDSHAKE: u8 = 1;
    pub const MOUSE: u8 = 3;
    pub const KEYBOARD: u8 = 4;
    pub const SCREEN_CONFIGURATION_CHANGED: u8 = 5;
    pub const INPUT_STATE: u8 = 6;
    pub const PASTE: u8 = 7;
    pub const DRAG: u8 = 8;
    pub const COMMAND: u8 = 9;
    pub const NOTIFICATION: u8 = 10;
    pub const NOTIFICATION_INTERACTION: u8 = 11;
    pub const SCREEN_ACTION: u8 = 12;
    pub const CLIPBOARD: u8 = 13;
    pub const EDIT: u8 = 14;
    pub const DEVICE_STATUS: u8 = 15;
    pub const DEVICE_INFO: u8 = 16;
    pub const MI_DROP: u8 = 17;
    pub const SIMPLE_EVENT: u8 = 18;
    pub const FINGER: u8 = 34;
    pub const UPDATE_MIRROR_PORT: u8 = 55;
    pub const SCREEN_PERMISSION: u8 = 56;
    pub const AUDIO_CHANNEL: u8 = 57;
    pub const TOAST: u8 = 58;
    pub const VOLUME_VALUE: u8 = 59;
    pub const APP_OVER_LOCKSCREEN: u8 = 60;
    pub const DRAG_DROP: u8 = 61;
    pub const REQUEST_APP_SCREEN: u8 = 62;
    pub const PIN_APP: u8 = 63;
    pub const CAPABILITIES: u8 = 64;
    pub const FEATURE_STATUS: u8 = 66;
    pub const SHARE_KEYBOARD: u8 = 67;
    pub const TRUST: u8 = 68;
    pub const MIRROR_SETTING_STATUS: u8 = 69;
    pub const SHARE_OPEN_SCREEN: u8 = 70;
    pub const CROSS_FILE_SHARE: u8 = 71;
    pub const RECENT_APPS: u8 = 72;
    pub const TRAFFIC_LIGHT: u8 = 73;
    pub const TEST: u8 = 127;
}

/// `ProtoHandshake.Manufacturer` values (`Handshake.java:97-104`).
pub mod manufacturer {
    pub const XIAOMI: i32 = 0;
    pub const OTHER: i32 = 1;
}

/// `ProtoMouse.Action` values (`Mouse.java:57-80`).
pub mod mouse_action {
    pub const LEFT_DOWN: i32 = 0;
    pub const LEFT_UP: i32 = 1;
    pub const RIGHT_DOWN: i32 = 2;
    pub const RIGHT_UP: i32 = 3;
    pub const LEFT_DOUBLECLICK: i32 = 4;
    pub const MOVE: i32 = 5;
    pub const WHEEL_FORWARD: i32 = 6;
    pub const WHEEL_BACKWARD: i32 = 7;
    pub const WHEEL_LEFT: i32 = 8;
    pub const WHEEL_RIGHT: i32 = 9;
}

/// `MouseMessage` button hold state bitmask (`MouseMessage.java`).
pub mod mouse_state {
    pub const NONE: u32 = 0;
    pub const LEFT_HOLD: u32 = 1;
    pub const RIGHT_HOLD: u32 = 2;
}

/// `ProtoCommand.CommandType` values (`Command.java:47-56`).
pub mod command_type {
    pub const HOME: i32 = 0;
    pub const BACK: i32 = 1;
    pub const MENU: i32 = 2;
}

/// `ProtoScreenAction.Action` values (`Screen.java:227-260`).
pub mod screen_action {
    pub const CLOSE_SCREEN: i32 = 0;
    pub const SWITCH_TASK_TO_NEW_SCREEN: i32 = 1;
    pub const RESIZE: i32 = 2;
    pub const OPEN_OUTBOUND_APP: i32 = 3;
    pub const OPEN_MIRROR_SCREEN: i32 = 4;
    pub const DESTROY_SCREEN: i32 = 5;
    pub const SYNC_SCREEN_INFO: i32 = 6;
    pub const SYNC_SCREENSHOT: i32 = 7;
    pub const SYNC_SUBSCREEN_APPS: i32 = 8;
    pub const LOCK_SUBSCREEN: i32 = 9;
    pub const UNLOCK_SUBSCREEN: i32 = 10;
    pub const UPDATE_MAIN_MODE: i32 = 11;
    pub const PREPARE_RESULT: i32 = 12;
    pub const SWITCH_SUBSCREEN_BACK: i32 = 13;
    pub const SET_THEME: i32 = 14;
}

/// `duo.screen.CreateScreenReason` values (`Screen.java:32`).
pub mod create_screen_reason {
    pub const NONE: i32 = 0;
    pub const SWITCH_TASK: i32 = 1;
    pub const NOTIFICATION: i32 = 2;
    pub const RIGHT_ACTION: i32 = 3;
    pub const OUTBOUND_APP: i32 = 4;
    pub const SEARCH_APP: i32 = 5;
    pub const SEND_APP: i32 = 6;
    pub const RELAY_APP: i32 = 7;
    pub const SUBSCREEN_APP: i32 = 8;
    pub const PIN_APP: i32 = 9;
    pub const LONG_PRESS_DRAG: i32 = 10;
    pub const WINDOW_CONTROL_BUTTONS: i32 = 11;
    pub const DOCK_BAR: i32 = 12;
    pub const PHONE_SMART_HUB_OR_NFC: i32 = 13;
    pub const PAD_SMART_HUB: i32 = 14;
    pub const PAD_DOCKER: i32 = 15;
}

/// `ProtoScreenConfigurationChanged.Configuration` values (`Screen.java:1739-1772`).
pub mod screen_config {
    pub const ON_CREATE: i32 = 0;
    pub const SIZE_CHANGED: i32 = 1;
    pub const SUPPORT_SWITCH_TASK_TO_NEW_SCREEN: i32 = 2;
    pub const ON_HIDE: i32 = 3;
    pub const FULL_SCREEN_CHANGED: i32 = 4;
    pub const BACK_PRESS_WARNING: i32 = 5;
    pub const ON_FOCUS: i32 = 6;
    pub const SUPPORT_SCREEN_MAX_WARNING: i32 = 7;
    pub const UPDATE_SCREEN_APP: i32 = 8;
    pub const UPDATE_SCREENSHOT: i32 = 9;
    pub const UPDATE_SUBSCREEN_APPS: i32 = 10;
    pub const SUBSCREEN_OVERLAY_WARNING: i32 = 11;
    pub const PREPARE_CHECK: i32 = 12;
    pub const SUBSCREEN_ALREADY_OPEN: i32 = 13;
    pub const OPEN_ERROR_APP_UNINSTALL: i32 = 14;
}

/// `duo.screen.ProtoHandshake` (`Handshake.java:31`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoHandshake {
    #[prost(uint32, tag = "1")]
    pub mouse_version: u32,
    #[prost(uint32, tag = "2")]
    pub keyboard_version: u32,
    #[prost(uint32, tag = "3")]
    pub control_version: u32,
    #[prost(string, tag = "4")]
    pub os: String,
    #[prost(uint32, tag = "5")]
    pub file_server_port: u32,
    #[prost(uint32, tag = "6")]
    pub app_version: u32,
    #[prost(string, tag = "7")]
    pub device_name: String,
    #[prost(int32, tag = "8")]
    pub manufacturer: i32,
    #[prost(string, tag = "9")]
    pub device_id: String,
    #[prost(string, tag = "10")]
    pub sn: String,
    #[prost(string, tag = "11")]
    pub product_name: String,
    #[prost(uint32, tag = "12")]
    pub feature_version: u32,
    #[prost(map = "string, string", tag = "13")]
    pub capabilities: HashMap<String, String>,
    #[prost(string, tag = "14")]
    pub p2p_mac: String,
    #[prost(string, tag = "15")]
    pub public_mac: String,
    #[prost(string, tag = "16")]
    pub os_version_name: String,
    #[prost(uint32, tag = "17")]
    pub os_version_code: u32,
    #[prost(string, tag = "18")]
    pub market_name: String,
}

impl ProtoHandshake {
    /// Construct a default PC/Pad sink handshake matching `p155t2/a.java:83-99` & `C0970b.java:62-81`.
    pub fn default_pc_sink(device_id: &str, device_name: &str) -> Self {
        let mut capabilities = HashMap::new();
        capabilities.insert(
            MIRROR_CAST_PACKAGE.to_string(),
            "pad_mirror_encrypt;nfc;yoga;mirror_switch;traffic_light;media_switch;dsktp_display"
                .to_string(),
        );
        Self {
            mouse_version: 1,
            keyboard_version: 1,
            control_version: 1,
            os: std::env::consts::OS.to_string(),
            file_server_port: 0,
            app_version: 180_201,
            device_name: device_name.to_string(),
            manufacturer: manufacturer::XIAOMI,
            device_id: device_id.to_string(),
            sn: String::new(),
            product_name: "Xiaomi PC".to_string(),
            feature_version: 1,
            capabilities,
            p2p_mac: String::new(),
            public_mac: String::new(),
            os_version_name: "HyperOS 2.0".to_string(),
            os_version_code: 15,
            market_name: device_name.to_string(),
        }
    }
}

/// `duo.screen.ProtoMouse` (`Mouse.java:26`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoMouse {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(int32, tag = "3")]
    pub action: i32,
    #[prost(uint32, tag = "4")]
    pub state: u32,
    #[prost(int32, tag = "5")]
    pub x: i32,
    #[prost(int32, tag = "6")]
    pub y: i32,
    #[prost(int32, tag = "7")]
    pub scroll_delta: i32,
    #[prost(uint64, tag = "8")]
    pub event_time: u64,
}

/// `duo.screen.ProtoFinger.Coord` (`Finger.java:30`).
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct FingerCoord {
    #[prost(int32, tag = "1")]
    pub x: i32,
    #[prost(int32, tag = "2")]
    pub y: i32,
    #[prost(int32, tag = "3")]
    pub pointer_id: i32,
}

/// `duo.screen.ProtoFinger` (`Finger.java:30`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoFinger {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(int32, tag = "3")]
    pub action: i32,
    #[prost(message, repeated, tag = "4")]
    pub coords: Vec<FingerCoord>,
    #[prost(float, tag = "5")]
    pub x_precision: f32,
    #[prost(float, tag = "6")]
    pub y_precision: f32,
    #[prost(int32, tag = "7")]
    pub pointer_count: i32,
}

/// `duo.screen.ProtoKeyboard.KeyEvent` (`Keyboard.java:28`).
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct KeyboardKeyEvent {
    #[prost(uint32, tag = "1")]
    pub code: u32,
    #[prost(uint32, tag = "2")]
    pub meta_info: u32,
    #[prost(bool, tag = "3")]
    pub down: bool,
}

/// `duo.screen.ProtoKeyboard` (`Keyboard.java:28`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoKeyboard {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(bool, tag = "5")]
    pub is_android_key: bool,
    #[prost(oneof = " proto_keyboard::InputType", tags = "3, 4")]
    pub input_type: Option<proto_keyboard::InputType>,
}

pub mod proto_keyboard {
    use super::KeyboardKeyEvent;
    use prost::Oneof;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum InputType {
        #[prost(message, tag = "3")]
        KeyEvent(KeyboardKeyEvent),
        #[prost(string, tag = "4")]
        Text(String),
    }
}

/// `duo.screen.ProtoCommand` (`Command.java:26`).
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ProtoCommand {
    #[prost(uint32, tag = "1")]
    pub screen_id: u32,
    #[prost(bool, tag = "2")]
    pub down: bool,
    #[prost(int32, tag = "3")]
    pub command_type: i32,
}

/// `duo.screen.ProtoScreenConfigurationChanged.Rect` (`Screen.java:32`).
#[derive(Clone, Copy, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ScreenCornerRect {
    #[prost(uint32, tag = "1")]
    pub top_left: u32,
    #[prost(uint32, tag = "2")]
    pub top_right: u32,
    #[prost(uint32, tag = "3")]
    pub bottom_left: u32,
    #[prost(uint32, tag = "4")]
    pub bottom_right: u32,
}

/// `duo.screen.ProtoScreenConfigurationChanged` (`Screen.java:32`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoScreenConfigurationChanged {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(int32, tag = "3")]
    pub configuration: i32,
    #[prost(bool, tag = "4")]
    pub ack: bool,
    #[prost(uint32, tag = "5")]
    pub port: u32,
    #[prost(uint32, tag = "6")]
    pub width: u32,
    #[prost(uint32, tag = "7")]
    pub height: u32,
    #[prost(bool, tag = "8")]
    pub support: bool,
    #[prost(bool, tag = "9")]
    pub full_screen: bool,
    #[prost(int32, tag = "10")]
    pub on_create_from: i32,
    #[prost(string, tag = "11")]
    pub app_id: String,
    #[prost(uint32, tag = "12")]
    pub support_max: u32,
    #[prost(int32, tag = "13")]
    pub phone_screen_type: i32,
    #[prost(bool, tag = "14")]
    pub is_landscape: bool,
    #[prost(string, tag = "15")]
    pub app_name: String,
    #[prost(bytes = "vec", tag = "16")]
    pub app_icon: Vec<u8>,
    #[prost(bytes = "vec", tag = "17")]
    pub screenshot: Vec<u8>,
    #[prost(message, optional, tag = "19")]
    pub rounded_corner_radius: Option<ScreenCornerRect>,
    #[prost(int32, tag = "20")]
    pub volume_value: i32,
    #[prost(bool, tag = "21")]
    pub is_support_change_volume: bool,
    #[prost(bool, tag = "22")]
    pub is_flip_fold: bool,
    #[prost(uint32, tag = "23")]
    pub real_width: u32,
    #[prost(uint32, tag = "24")]
    pub real_height: u32,
    #[prost(int32, tag = "25")]
    pub window_type: i32,
    #[prost(bytes = "vec", tag = "26")]
    pub public_key_encrypted: Vec<u8>,
    #[prost(bool, tag = "27")]
    pub is_support_sub_screen_with_lock: bool,
    #[prost(uint32, tag = "28")]
    pub screen_on_hide_reason: u32,
}

/// `duo.screen.ProtoScreenAction` (`Screen.java:32`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoScreenAction {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(int32, tag = "3")]
    pub action: i32,
    #[prost(uint32, tag = "4")]
    pub width: u32,
    #[prost(uint32, tag = "5")]
    pub height: u32,
    #[prost(string, tag = "6")]
    pub app_id: String,
    #[prost(int32, tag = "7")]
    pub open_mirror_screen_from: i32,
    #[prost(uint32, tag = "8")]
    pub density: u32,
    #[prost(uint32, tag = "9")]
    pub status_bar_height: u32,
    #[prost(uint32, tag = "10")]
    pub nav_bar_height: u32,
    #[prost(bool, tag = "11")]
    pub background_mode: bool,
    #[prost(uint32, tag = "12")]
    pub prepare_result: u32,
    #[prost(bool, tag = "13")]
    pub open_remote_app: bool,
    #[prost(uint32, tag = "14")]
    pub support_flip_type: u32,
    #[prost(bool, tag = "15")]
    pub is_support_display_adjust: bool,
    #[prost(uint32, tag = "16")]
    pub theme: u32,
    #[prost(int32, tag = "17")]
    pub close_screen_reason: i32,
    #[prost(bool, tag = "18")]
    pub prefer_show_ime_in_subscreen: bool,
}

impl ProtoScreenAction {
    /// Request the phone to open the main mirror screen (`screenId = 0`, `Action.OPEN_MIRROR_SCREEN = 4`).
    ///
    /// Matches Mac `LiveScreenViewController.openMirrorScrren()` (`0x8c405c..0x8c4104`):
    /// only `session_id` (ms timestamp) and `action = OPEN_MIRROR_SCREEN (4)` are populated;
    /// all other fields are `0` / `false`.
    pub fn open_mirror_screen(session_id: u64, _width: u32, _height: u32, _density: u32) -> Self {
        Self {
            session_id,
            screen_id: 0,
            action: screen_action::OPEN_MIRROR_SCREEN,
            width: 0,
            height: 0,
            app_id: String::new(),
            open_mirror_screen_from: create_screen_reason::NONE,
            density: 0,
            status_bar_height: 0,
            nav_bar_height: 0,
            background_mode: false,
            prepare_result: 0,
            open_remote_app: false,
            support_flip_type: 0,
            is_support_display_adjust: false,
            theme: 0,
            close_screen_reason: 0,
            prefer_show_ime_in_subscreen: false,
        }
    }

    /// Request the phone to launch an individual app in a virtual display (`Action.OPEN_OUTBOUND_APP = 3`).
    pub fn open_outbound_app(
        session_id: u64,
        package_name: &str,
        width: u32,
        height: u32,
        density: u32,
    ) -> Self {
        Self {
            session_id,
            screen_id: 1,
            action: screen_action::OPEN_OUTBOUND_APP,
            width,
            height,
            app_id: package_name.to_string(),
            open_mirror_screen_from: create_screen_reason::OUTBOUND_APP,
            density,
            status_bar_height: 0,
            nav_bar_height: 0,
            background_mode: false,
            prepare_result: 0,
            open_remote_app: true,
            support_flip_type: 2,
            is_support_display_adjust: true,
            theme: 0,
            close_screen_reason: 0,
            prefer_show_ime_in_subscreen: true,
        }
    }

    /// Sync sink display metrics (`Action.SYNC_SCREEN_INFO = 6`).
    pub fn sync_screen_info(width: u32, height: u32, density: u32) -> Self {
        Self {
            session_id: 0,
            screen_id: 0,
            action: screen_action::SYNC_SCREEN_INFO,
            width,
            height,
            app_id: String::new(),
            open_mirror_screen_from: create_screen_reason::NONE,
            density,
            status_bar_height: 0,
            nav_bar_height: 0,
            background_mode: false,
            prepare_result: 0,
            open_remote_app: false,
            support_flip_type: 2,
            is_support_display_adjust: true,
            theme: 0,
            close_screen_reason: 0,
            prefer_show_ime_in_subscreen: false,
        }
    }

    /// Destroy a mirror virtual display (`Action.DESTROY_SCREEN = 5`).
    pub fn destroy_screen(screen_id: u32) -> Self {
        Self {
            session_id: 0,
            screen_id,
            action: screen_action::DESTROY_SCREEN,
            width: 0,
            height: 0,
            app_id: String::new(),
            open_mirror_screen_from: create_screen_reason::NONE,
            density: 0,
            status_bar_height: 0,
            nav_bar_height: 0,
            background_mode: false,
            prepare_result: 0,
            open_remote_app: false,
            support_flip_type: 2,
            is_support_display_adjust: false,
            theme: 0,
            close_screen_reason: 0,
            prefer_show_ime_in_subscreen: false,
        }
    }

    /// Acknowledge a `PREPARE_CHECK` request (`Action.PREPARE_RESULT = 12`).
    pub fn prepare_result(session_id: u64, screen_id: u32, app_id: &str, result_code: u32) -> Self {
        Self {
            session_id,
            screen_id,
            action: screen_action::PREPARE_RESULT,
            width: 0,
            height: 0,
            app_id: app_id.to_string(),
            open_mirror_screen_from: create_screen_reason::NONE,
            density: 0,
            status_bar_height: 0,
            nav_bar_height: 0,
            background_mode: false,
            prepare_result: result_code,
            open_remote_app: false,
            support_flip_type: 2,
            is_support_display_adjust: false,
            theme: 0,
            close_screen_reason: 0,
            prefer_show_ime_in_subscreen: false,
        }
    }
}

/// `duo.screen.ProtoPhoneInfo` (`DeviceInfo.java:27`, `type = 16`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoPhoneInfo {
    #[prost(string, tag = "1")]
    pub phone_model: String,
    #[prost(string, tag = "2")]
    pub miui_version: String,
    #[prost(string, tag = "3")]
    pub phone_name: String,
    #[prost(uint64, tag = "4")]
    pub total_storage_size: u64,
    #[prost(bytes = "vec", tag = "5")]
    pub miui_image: Vec<u8>,
    #[prost(string, tag = "6")]
    pub device_type: String,
    #[prost(string, tag = "7")]
    pub idm_hash_id: String,
    #[prost(uint64, tag = "8")]
    pub midrop_hash_id: u64,
    #[prost(uint64, tag = "9")]
    pub session_id: u64,
    #[prost(int32, tag = "10")]
    pub trusted_type: i32,
    #[prost(bytes = "vec", tag = "11")]
    pub trusted_key: Vec<u8>,
    #[prost(int32, tag = "12")]
    pub ack_ret: i32,
}

/// `duo.screen.ProtoSimpleEvent` (`SimpleEvent.java:27`, `type = 18`).
#[derive(Clone, PartialEq, Message)]
pub struct ProtoSimpleEvent {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(int32, tag = "2")]
    pub event: i32,
    #[prost(oneof = "proto_simple_event::Value", tags = "3, 4, 5, 6")]
    pub value: Option<proto_simple_event::Value>,
}

pub mod proto_simple_event {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Value {
        #[prost(string, tag = "3")]
        VStr(String),
        #[prost(uint32, tag = "4")]
        VUint32(u32),
        #[prost(uint64, tag = "5")]
        VUint64(u64),
        #[prost(bool, tag = "6")]
        VBool(bool),
    }
}

/// `duo.screen.ProtoMirrorPort` (`MirrorPort.java:26`, `type = 55`).
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ProtoMirrorPort {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(uint32, tag = "3")]
    pub port: u32,
}

/// `duo.screen.ProtoClipData.File` 文件条目（对应 `clipdata.pb.cc`，`0x93f570`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoClipDataFile {
    #[prost(string, tag = "1")]
    pub url: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(uint64, tag = "3")]
    pub size: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub icon_bytes: Vec<u8>,
}

/// `duo.screen.ProtoClipData.Data` 数据条目（对应 `clipdata.pb.cc`，`0x940090`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoClipDataItem {
    /// 内容格式：`0 = TEXT`。
    #[prost(int32, tag = "1")]
    pub format: i32,
    #[prost(string, tag = "2")]
    pub content: String,
    #[prost(string, tag = "3")]
    pub text_type: String,
    #[prost(int32, tag = "4")]
    pub flags: i32,
    #[prost(string, tag = "5")]
    pub url: String,
}

/// `duo.screen.ProtoClipData` 复合剪贴/应用数据载体（对应 `clipdata.pb.cc`，`0x940ae4`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoClipData {
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<ProtoClipDataFile>,
    #[prost(message, repeated, tag = "3")]
    pub datas: Vec<ProtoClipDataItem>,
}

/// `duo.screen.AppInfo` 应用能力描述（对应 `ProtoRecentApps.pb.cc`，`0x94158c`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAppInfo {
    #[prost(string, tag = "1")]
    pub package_name: String,
    #[prost(bool, tag = "2")]
    pub sub_screen_enabled: bool,
    #[prost(int32, tag = "3")]
    pub fold_screen_state: i32,
    #[prost(int32, tag = "4")]
    pub phone_type: i32,
    #[prost(bool, tag = "5")]
    pub support_out_screen: bool,
}

/// 从 `duo.screen.ProtoRecentApps` 解析出的手机最近任务条目（对应 `HCRecentApps.mm`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentAppEntry {
    pub package_name: String,
    pub app_name: String,
    pub icon_name: String,
    pub icon_bytes: Vec<u8>,
    pub sub_screen_enabled: bool,
    pub fold_screen_state: i32,
    pub phone_type: i32,
    pub support_out_screen: bool,
}

/// `duo.screen.ProtoRecentApps` 最近应用同步消息（对应 `ProtoRecentApps.pb.cc`，`0x9a84fc`，`type = 72`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoRecentApps {
    #[prost(message, optional, tag = "1")]
    pub data: Option<ProtoClipData>,
    #[prost(int32, tag = "2")]
    pub action: i32,
    #[prost(message, repeated, tag = "3")]
    pub app_info: Vec<ProtoAppInfo>,
}

impl ProtoRecentApps {
    /// 构造请求手机最近任务列表的查询消息，对应 `-[HCRecentApps createProtoRecentApps]`（`action = 1`）。
    pub fn request() -> Self {
        Self {
            data: None,
            action: 1,
            app_info: Vec::new(),
        }
    }

    /// 从响应消息中提取结构化 [`RecentAppEntry`] 列表，对应 `-[HCRecentApps handleProtoRecentApps:fromDevice:]`。
    pub fn extract_recent_apps(&self) -> Vec<RecentAppEntry> {
        let mut info_map: HashMap<&str, &ProtoAppInfo> = HashMap::new();
        for info in &self.app_info {
            info_map.insert(info.package_name.as_str(), info);
        }
        let Some(clip) = &self.data else {
            return self
                .app_info
                .iter()
                .map(|info| RecentAppEntry {
                    package_name: info.package_name.clone(),
                    app_name: info.package_name.clone(),
                    icon_name: String::new(),
                    icon_bytes: Vec::new(),
                    sub_screen_enabled: info.sub_screen_enabled,
                    fold_screen_state: info.fold_screen_state,
                    phone_type: info.phone_type,
                    support_out_screen: info.support_out_screen,
                })
                .collect();
        };
        let count = clip.datas.len().min(clip.files.len());
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let data_item = &clip.datas[idx];
            if data_item.format != 0 {
                continue;
            }
            let file_item = &clip.files[idx];
            let (pkg, name) = match data_item.content.split_once(',') {
                Some((p, n)) => (p.trim().to_string(), n.trim().to_string()),
                None => {
                    let s = data_item.content.trim().to_string();
                    (s.clone(), s)
                }
            };
            let info = info_map.get(pkg.as_str()).copied();
            out.push(RecentAppEntry {
                package_name: pkg,
                app_name: name,
                icon_name: file_item.name.clone(),
                icon_bytes: file_item.icon_bytes.clone(),
                sub_screen_enabled: info.map_or(true, |i| i.sub_screen_enabled),
                fold_screen_state: info.map_or(0, |i| i.fold_screen_state),
                phone_type: info.map_or(0, |i| i.phone_type),
                support_out_screen: info.map_or(false, |i| i.support_out_screen),
            });
        }
        out
    }
}

/// `duo.screen.ShareOpenScreen.Action` 透明分享动作描述（对应 `share_open_screen.pb.cc`，`0x9a922c`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ShareOpenScreenAction {
    #[prost(string, tag = "1")]
    pub action: String,
    #[prost(string, tag = "2")]
    pub mime_type: String,
}

/// `duo.screen.ShareOpenScreen` 跨端透明分享拉起应用窗口消息（对应 `share_open_screen.pb.cc`，`0x9a9cdc`，`type = 70`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoShareOpenScreen {
    #[prost(string, tag = "1")]
    pub package_name: String,
    #[prost(string, tag = "2")]
    pub target_activity: String,
    #[prost(message, repeated, tag = "3")]
    pub actions: Vec<ShareOpenScreenAction>,
    #[prost(uint64, tag = "4")]
    pub session_id: u64,
    #[prost(uint32, tag = "5")]
    pub width: u32,
    #[prost(uint32, tag = "6")]
    pub height: u32,
    #[prost(bool, tag = "7")]
    pub prepare: bool,
}

impl ProtoShareOpenScreen {
    /// 构造透明分享预备消息（`prepare = true`），对应 `+[HCTSProtoUtils createShareOpenScreenPrepare:...]`。
    pub fn prepare(
        package_name: impl Into<String>,
        target_activity: impl Into<String>,
        action_name: impl Into<String>,
        mime_type: impl Into<String>,
        session_id: u64,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            package_name: package_name.into(),
            target_activity: target_activity.into(),
            actions: vec![ShareOpenScreenAction {
                action: action_name.into(),
                mime_type: mime_type.into(),
            }],
            session_id,
            width,
            height,
            prepare: true,
        }
    }

    /// 构造透明分享启动消息（`prepare = false`），对应 `+[HCTSProtoUtils createShareOpenScreenStart:...]`。
    pub fn start(
        package_name: impl Into<String>,
        target_activity: impl Into<String>,
        action_name: impl Into<String>,
        mime_type: impl Into<String>,
        session_id: u64,
        width: u32,
        height: u32,
    ) -> Self {
        let mut msg = Self::prepare(
            package_name,
            target_activity,
            action_name,
            mime_type,
            session_id,
            width,
            height,
        );
        msg.prepare = false;
        msg
    }
}

/// `duo.screen.ProtoCrossFileShare` 投屏通道跨端文件分享消息（对应 `cross_file_share.pb.cc`，`0x9429a0`，`type = 71`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoCrossFileShare {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(message, optional, tag = "2")]
    pub data: Option<ProtoClipData>,
    /// 动作类型：`0 = START / CANCEL`，`1 = FINISH`。
    #[prost(int32, tag = "3")]
    pub action: i32,
}

impl ProtoCrossFileShare {
    /// 构造开始跨端文件分享消息，对应 `+[HCTSProtoUtils createProtoCrossFileShareActionStart:sessionId:]`。
    pub fn start(session_id: u64, files: Vec<ProtoClipDataFile>) -> Self {
        Self {
            session_id,
            data: Some(ProtoClipData {
                files,
                datas: Vec::new(),
            }),
            action: 0,
        }
    }

    /// 构造取消跨端文件分享消息，对应 `+[HCTSProtoUtils createProtoCrossFileShareActionCancel:]`。
    pub fn cancel(session_id: u64) -> Self {
        Self {
            session_id,
            data: None,
            action: 0,
        }
    }
}

/// 透明应用分享白名单目标项（对应 `HyperConnectSDK` 内置 `HCTSWhiteList.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransparentShareTarget {
    pub index: u32,
    pub package: &'static str,
    pub function: &'static str,
    pub name: &'static str,
    pub activity: &'static str,
    pub supports_multiple: bool,
}

/// 内置透明文件分享目标白名单（对应 `HCTSWhiteList.json`）。
pub const DEFAULT_TRANSPARENT_SHARE_TARGETS: &[TransparentShareTarget] = &[
    TransparentShareTarget {
        index: 1,
        package: "com.tencent.mm",
        function: "share2mm",
        name: "微信联系人",
        activity: "com.tencent.mm.ui.tools.ShareImgUI",
        supports_multiple: true,
    },
    TransparentShareTarget {
        index: 2,
        package: "com.tencent.mm",
        function: "share2mm2",
        name: "微信朋友圈",
        activity: "com.tencent.mm.ui.tools.ShareToTimeLineUI",
        supports_multiple: false,
    },
    TransparentShareTarget {
        index: 3,
        package: "com.tencent.mobileqq",
        function: "share2qq",
        name: "QQ联系人",
        activity: "com.tencent.mobileqq.activity.JumpActivity",
        supports_multiple: true,
    },
];

impl ProtoSimpleEvent {
    /// 构造查询对端已安装透明分享应用包名的事件消息（`event = 45 = 0x2d`），对应 `+[HCTSProtoUtils createProtoSimpleEventWithStr:sessionId:]`。
    pub fn query_transparent_share_packages(package_list: impl Into<String>, session_id: u64) -> Self {
        Self {
            session_id,
            event: 45,
            value: Some(proto_simple_event::Value::VStr(package_list.into())),
        }
    }

    /// 构造高级连接预备应答（`event = 17 = EVENT_PREPARE_ADVANCED_CONNECTION_RESPONSE`），
    /// 对应 `SimpleEventMessage.prepareAdvancedConnectionResponseMessage`（`SimpleEventMessage.java:526`）。
    /// `result`: `1 = RESULT_PREPARE_ADVANCED_SUCCESS`，`0 = RESULT_PREPARE_ADVANCED_FAIL`。
    pub fn prepare_advanced_connection_response(session_id: u64, result: u32) -> Self {
        Self {
            session_id,
            event: 17,
            value: Some(proto_simple_event::Value::VUint32(result)),
        }
    }

    /// 构造应用流转预备应答（`event = 27 = EVENT_PREPARE_RESPONSE_RELAY_APP`），
    /// 对应 `SimpleEventMessage.prepareResponseRelayAppMessage`（`SimpleEventMessage.java:534`）。
    pub fn prepare_response_relay_app(session_id: u64, result: u32) -> Self {
        Self {
            session_id,
            event: 27,
            value: Some(proto_simple_event::Value::VUint32(result)),
        }
    }

    /// 构造音频输出设备切换事件（`event = 32 = EVENT_PAD_SOUND_ON`），
    /// 对应 `SinkWindow.java:1909-1921`、`CommonMessageHandler.java:368-372` 与 `p148s3/V.java:1785-1800`：
    /// 手机端执行 `updateMirrorAudioState(!simpleEventMessage.booleanValue)`，因此：
    /// - `route_to_sink = true`（声音流转到电脑播放，手机扬声器静音）编码 `VBool(false)`（显式写入 tag `6` = `0x30, 0x00`）；
    /// - `route_to_sink = false`（切回手机扬声器外放，电脑端静音）编码 `VBool(true)`（`0x30, 0x01`）。
    pub fn pad_sound_routing(session_id: u64, route_to_sink: bool) -> Self {
        Self {
            session_id,
            event: 32,
            value: Some(proto_simple_event::Value::VBool(!route_to_sink)),
        }
    }

    /// 从 `event = 0 / 21 / 22 / 23`（`EVENT_CALL_KEY` / `EVENT_CHANNEL_KEY` / `EVENT_MIRROR_CALL_KEY`）的 JSON 载荷中解析 MiPlay RTSP 密钥参数。
    ///
    /// 对应 `SimpleEvent.java` 与 `HyperConnectSDK` `LiveScreenBaseViewController.handleDuo_Screen_ProtoSimpleEvent` (`0x8d5ed4..0x8d6b18`)：
    /// JSON 格式为 `{"keyBytes": [u8, ...]}`（其中前 16 字节为 `aesKey` 与 `authKey`，第 16..32 或 17..33 字节为 `aesIv`），
    /// 同时兼容直接传递 `"aesKey"` / `"aesIv"` / `"authKey"` 字符串字段。
    pub fn extract_mirror_call_key(&self) -> Option<MiPlayCallKey> {
        if !matches!(self.event, 0 | 21 | 22 | 23) {
            return None;
        }
        let Some(proto_simple_event::Value::VStr(json_str)) = &self.value else {
            return None;
        };
        MiPlayCallKey::from_json_str(json_str)
    }
}

/// MiPlay RTSP 会话鉴权与流加密参数（对应 `LiveScreen.MiPlayAuthParams` / `MPPlayView.authParams`）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MiPlayCallKey {
    pub aes_key: String,
    pub aes_iv: String,
    pub auth_key: String,
}

impl MiPlayCallKey {
    pub fn from_json_str(raw: &str) -> Option<Self> {
        let val: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
        let obj = val.as_object()?;
        if let Some(arr) = obj.get("keyBytes").and_then(|v| v.as_array()) {
            let bytes: Vec<u8> = arr
                .iter()
                .filter_map(|item| {
                    item.as_i64()
                        .map(|n| (n & 0xff) as u8)
                        .or_else(|| item.as_u64().map(|n| (n & 0xff) as u8))
                })
                .collect();
            if bytes.len() >= 32 {
                let key_slice = &bytes[..16];
                let iv_start = if bytes.len() >= 33 && bytes[16] == 0 {
                    17
                } else {
                    16
                };
                if bytes.len() >= iv_start + 16 {
                    let iv_slice = &bytes[iv_start..iv_start + 16];
                    let key_str = String::from_utf8_lossy(key_slice)
                        .trim_end_matches('\0')
                        .to_string();
                    let iv_str = String::from_utf8_lossy(iv_slice)
                        .trim_end_matches('\0')
                        .to_string();
                    if !key_str.is_empty() {
                        return Some(Self {
                            aes_key: key_str.clone(),
                            aes_iv: iv_str,
                            auth_key: key_str,
                        });
                    }
                }
            }
        }
        let aes_key = obj
            .get("aesKey")
            .or_else(|| obj.get("aes_key"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let aes_iv = obj
            .get("aesIv")
            .or_else(|| obj.get("aes_iv"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let auth_key = obj
            .get("authKey")
            .or_else(|| obj.get("auth_key"))
            .and_then(|v| v.as_str())
            .unwrap_or(&aes_key)
            .to_string();
        if aes_key.is_empty() && auth_key.is_empty() {
            None
        } else {
            Some(Self {
                aes_key: if aes_key.is_empty() {
                    auth_key.clone()
                } else {
                    aes_key
                },
                aes_iv,
                auth_key,
            })
        }
    }
}

/// `duo.screen.StatusAction`（对应 `HyperConnectSDK` 中 `Duo_Screen_StatusAction`，`0x933618`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoStatusAction {
    #[prost(uint32, repeated, tag = "1")]
    pub bind_features: Vec<u32>,
    #[prost(uint32, repeated, tag = "2")]
    pub auth_features: Vec<u32>,
    #[prost(int32, tag = "3")]
    pub action: i32,
    #[prost(uint32, repeated, tag = "4")]
    pub verify_features: Vec<u32>,
}

/// `duo.screen.Trust` 信任与鉴权状态查询消息（对应 `HyperConnectSDK` 中 `Duo_Screen_Trust`，`0x932948`，`type = 68`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoTrust {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(uint64, tag = "2")]
    pub session_id: u64,
    #[prost(message, optional, tag = "3")]
    pub status_action: Option<ProtoStatusAction>,
}

impl ProtoTrust {
    /// 构造 `LiveScreenTrustManager.queryPhoneAuthStatus`（`0x8aaad0`）发送的手机信任鉴权状态查询请求。
    pub fn query_phone_auth_status() -> Self {
        Self {
            version: 0,
            session_id: 0,
            status_action: Some(ProtoStatusAction {
                bind_features: Vec::new(),
                auth_features: vec![1],
                action: 0,
                verify_features: Vec::new(),
            }),
        }
    }
}

/// `duo.screen.ProtoValueChanged` 设备与窗口状态变更消息（对应 `Duo_Screen_ProtoValueChanged`，`0x84c10c`，`type = 15`）。
#[derive(Clone, PartialEq, Message)]
pub struct ProtoValueChanged {
    #[prost(int32, tag = "1")]
    pub value_type: i32,
    #[prost(uint32, tag = "2")]
    pub screen_id: u32,
    #[prost(oneof = "proto_simple_event::Value", tags = "3, 4, 5, 6")]
    pub value: Option<proto_simple_event::Value>,
    #[prost(bool, tag = "7")]
    pub ack: bool,
    #[prost(bool, tag = "10")]
    pub is_sub_screen: bool,
}

impl ProtoValueChanged {
    /// 构造 `LiveScreenViewController.onCreate` 回发的桌面端设备类型通知（Mac/PC 为 `device_type = 2`）。
    pub fn device_type(device_type: u32) -> Self {
        Self {
            value_type: 1,
            screen_id: 0,
            value: Some(proto_simple_event::Value::VUint32(device_type)),
            ack: false,
            is_sub_screen: false,
        }
    }
}

/// `duo.screen.ProtoMirrorSettingStatus` 投屏设置状态同步消息（对应 `Duo_Screen_ProtoMirrorSettingStatus`，`0x903cd0`，`type = 69`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoMirrorSettingStatus {
    #[prost(string, tag = "1")]
    pub setting_name: String,
    #[prost(uint32, tag = "2")]
    pub value: u32,
}

impl ProtoMirrorSettingStatus {
    pub fn default_pc_status() -> Self {
        Self {
            setting_name: "screen_combination".to_string(),
            value: 1,
        }
    }
}

/// `duo.screen.AudioChannelEvent` 多声道音频通道协商事件（对应 `AudioChannel.java`，`type = 57`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAudioChannel {
    #[prost(int32, tag = "1")]
    pub event_type: i32,
    #[prost(int32, tag = "2")]
    pub channel_type: i32,
    #[prost(uint32, tag = "3")]
    pub port: u32,
}

/// `duo.screen.VolumeValue` 手机侧媒体音量同步消息（对应 `Volume.java`，`type = 59`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoVolumeValue {
    #[prost(int32, tag = "1")]
    pub value: i32,
}

/// Parsed `MessageConvert` message (`[type: u8][length: u32_le][protobuf]`).
#[derive(Debug, Clone, PartialEq)]
pub enum MirrorCastMessage {
    Heartbeat,
    Handshake(ProtoHandshake),
    Mouse(ProtoMouse),
    Keyboard(ProtoKeyboard),
    ScreenConfigurationChanged(Box<ProtoScreenConfigurationChanged>),
    Command(ProtoCommand),
    ScreenAction(ProtoScreenAction),
    DeviceInfo(ProtoPhoneInfo),
    SimpleEvent(ProtoSimpleEvent),
    Finger(ProtoFinger),
    UpdateMirrorPort(ProtoMirrorPort),
    AudioChannel(ProtoAudioChannel),
    VolumeValue(ProtoVolumeValue),
    ShareOpenScreen(ProtoShareOpenScreen),
    CrossFileShare(ProtoCrossFileShare),
    RecentApps(ProtoRecentApps),
    ValueChanged(ProtoValueChanged),
    Trust(ProtoTrust),
    MirrorSettingStatus(ProtoMirrorSettingStatus),
    Raw { msg_type: u8, payload: Vec<u8> },
}

impl MirrorCastMessage {
    pub fn msg_type(&self) -> u8 {
        match self {
            Self::Heartbeat => msg_type::HEARTBEAT,
            Self::Handshake(_) => msg_type::HANDSHAKE,
            Self::Mouse(_) => msg_type::MOUSE,
            Self::Keyboard(_) => msg_type::KEYBOARD,
            Self::ScreenConfigurationChanged(_) => msg_type::SCREEN_CONFIGURATION_CHANGED,
            Self::Command(_) => msg_type::COMMAND,
            Self::ScreenAction(_) => msg_type::SCREEN_ACTION,
            Self::DeviceInfo(_) => msg_type::DEVICE_INFO,
            Self::SimpleEvent(_) => msg_type::SIMPLE_EVENT,
            Self::Finger(_) => msg_type::FINGER,
            Self::UpdateMirrorPort(_) => msg_type::UPDATE_MIRROR_PORT,
            Self::AudioChannel(_) => msg_type::AUDIO_CHANNEL,
            Self::VolumeValue(_) => msg_type::VOLUME_VALUE,
            Self::ShareOpenScreen(_) => msg_type::SHARE_OPEN_SCREEN,
            Self::CrossFileShare(_) => msg_type::CROSS_FILE_SHARE,
            Self::RecentApps(_) => msg_type::RECENT_APPS,
            Self::ValueChanged(_) => msg_type::DEVICE_STATUS,
            Self::Trust(_) => msg_type::TRUST,
            Self::MirrorSettingStatus(_) => msg_type::MIRROR_SETTING_STATUS,
            Self::Raw { msg_type, .. } => *msg_type,
        }
    }

    /// Encode into `MessageConvert` wire format (`[type: u8][length: u32_le][protobuf]`).
    ///
    /// Matches `MessageConvert.encodeMsg` (`MessageConvert.java:681-683`):
    /// `ByteBuffer.allocate(size + 5).order(ByteOrder.LITTLE_ENDIAN).put(type).putInt(size).put(bytes)`
    pub fn encode(&self) -> Vec<u8> {
        let (ty, payload) = match self {
            Self::Heartbeat => (msg_type::HEARTBEAT, Vec::new()),
            Self::Handshake(m) => (msg_type::HANDSHAKE, m.encode_to_vec()),
            Self::Mouse(m) => (msg_type::MOUSE, m.encode_to_vec()),
            Self::Keyboard(m) => (msg_type::KEYBOARD, m.encode_to_vec()),
            Self::ScreenConfigurationChanged(m) => {
                (msg_type::SCREEN_CONFIGURATION_CHANGED, m.encode_to_vec())
            }
            Self::Command(m) => (msg_type::COMMAND, m.encode_to_vec()),
            Self::ScreenAction(m) => (msg_type::SCREEN_ACTION, m.encode_to_vec()),
            Self::DeviceInfo(m) => (msg_type::DEVICE_INFO, m.encode_to_vec()),
            Self::SimpleEvent(m) => (msg_type::SIMPLE_EVENT, m.encode_to_vec()),
            Self::Finger(m) => (msg_type::FINGER, m.encode_to_vec()),
            Self::UpdateMirrorPort(m) => (msg_type::UPDATE_MIRROR_PORT, m.encode_to_vec()),
            Self::AudioChannel(m) => (msg_type::AUDIO_CHANNEL, m.encode_to_vec()),
            Self::VolumeValue(m) => (msg_type::VOLUME_VALUE, m.encode_to_vec()),
            Self::ShareOpenScreen(m) => (msg_type::SHARE_OPEN_SCREEN, m.encode_to_vec()),
            Self::CrossFileShare(m) => (msg_type::CROSS_FILE_SHARE, m.encode_to_vec()),
            Self::RecentApps(m) => (msg_type::RECENT_APPS, m.encode_to_vec()),
            Self::ValueChanged(m) => (msg_type::DEVICE_STATUS, m.encode_to_vec()),
            Self::Trust(m) => (msg_type::TRUST, m.encode_to_vec()),
            Self::MirrorSettingStatus(m) => (msg_type::MIRROR_SETTING_STATUS, m.encode_to_vec()),
            Self::Raw { msg_type, payload } => (*msg_type, payload.clone()),
        };

        let len = payload.len() as u32;
        let mut out = Vec::with_capacity(MESSAGE_CONVERT_HEADER_LEN + payload.len());
        out.push(ty);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// Decode a single `MessageConvert` frame (`[type: u8][length: u32_le][protobuf]`).
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let (msg, consumed) = Self::decode_prefix(bytes)?;
        if consumed != bytes.len() {
            debug!(
                consumed,
                total = bytes.len(),
                "MirrorCastMessage::decode had trailing bytes"
            );
        }
        Ok(msg)
    }

    /// Decode the first `MessageConvert` frame from `bytes`, returning `(message, bytes_consumed)`.
    pub fn decode_prefix(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < MESSAGE_CONVERT_HEADER_LEN {
            bail!(
                "MessageConvert frame too short: {} < {}",
                bytes.len(),
                MESSAGE_CONVERT_HEADER_LEN
            );
        }
        let ty = bytes[0];
        let len_u32 = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        let len = len_u32 as usize;
        if len > MAX_MESSAGE_CONVERT_PAYLOAD_LEN {
            bail!("MessageConvert frame length {len} exceeds maximum limit");
        }
        let total = MESSAGE_CONVERT_HEADER_LEN + len;
        if bytes.len() < total {
            bail!(
                "MessageConvert frame truncated: have {} bytes, need {}",
                bytes.len(),
                total
            );
        }
        let body = &bytes[MESSAGE_CONVERT_HEADER_LEN..total];
        let parsed = Self::decode_body(ty, body)?;
        Ok((parsed, total))
    }

    /// Decode all concatenated `MessageConvert` frames in a buffer.
    pub fn decode_all(mut bytes: &[u8]) -> Result<Vec<Self>> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let (msg, consumed) = Self::decode_prefix(bytes)?;
            out.push(msg);
            bytes = &bytes[consumed..];
        }
        Ok(out)
    }

    pub fn decode_body(ty: u8, body: &[u8]) -> Result<Self> {
        match ty {
            msg_type::HEARTBEAT => Ok(Self::Heartbeat),
            msg_type::HANDSHAKE => Ok(Self::Handshake(
                ProtoHandshake::decode(body).context("invalid ProtoHandshake")?,
            )),
            msg_type::MOUSE => Ok(Self::Mouse(
                ProtoMouse::decode(body).context("invalid ProtoMouse")?,
            )),
            msg_type::KEYBOARD => Ok(Self::Keyboard(
                ProtoKeyboard::decode(body).context("invalid ProtoKeyboard")?,
            )),
            msg_type::SCREEN_CONFIGURATION_CHANGED => Ok(Self::ScreenConfigurationChanged(
                Box::new(
                    ProtoScreenConfigurationChanged::decode(body)
                        .context("invalid ProtoScreenConfigurationChanged")?,
                ),
            )),
            msg_type::COMMAND => Ok(Self::Command(
                ProtoCommand::decode(body).context("invalid ProtoCommand")?,
            )),
            msg_type::SCREEN_ACTION => Ok(Self::ScreenAction(
                ProtoScreenAction::decode(body).context("invalid ProtoScreenAction")?,
            )),
            msg_type::DEVICE_INFO => Ok(Self::DeviceInfo(
                ProtoPhoneInfo::decode(body).context("invalid ProtoPhoneInfo")?,
            )),
            msg_type::SIMPLE_EVENT => Ok(Self::SimpleEvent(
                ProtoSimpleEvent::decode(body).context("invalid ProtoSimpleEvent")?,
            )),
            msg_type::FINGER => Ok(Self::Finger(
                ProtoFinger::decode(body).context("invalid ProtoFinger")?,
            )),
            msg_type::UPDATE_MIRROR_PORT => Ok(Self::UpdateMirrorPort(
                ProtoMirrorPort::decode(body).context("invalid ProtoMirrorPort")?,
            )),
            msg_type::AUDIO_CHANNEL => Ok(Self::AudioChannel(
                ProtoAudioChannel::decode(body).context("invalid ProtoAudioChannel")?,
            )),
            msg_type::VOLUME_VALUE => Ok(Self::VolumeValue(
                ProtoVolumeValue::decode(body).context("invalid ProtoVolumeValue")?,
            )),
            msg_type::SHARE_OPEN_SCREEN => Ok(Self::ShareOpenScreen(
                ProtoShareOpenScreen::decode(body).context("invalid ProtoShareOpenScreen")?,
            )),
            msg_type::CROSS_FILE_SHARE => Ok(Self::CrossFileShare(
                ProtoCrossFileShare::decode(body).context("invalid ProtoCrossFileShare")?,
            )),
            msg_type::RECENT_APPS => Ok(Self::RecentApps(
                ProtoRecentApps::decode(body).context("invalid ProtoRecentApps")?,
            )),
            msg_type::DEVICE_STATUS => Ok(Self::ValueChanged(
                ProtoValueChanged::decode(body).context("invalid ProtoValueChanged")?,
            )),
            msg_type::TRUST => Ok(Self::Trust(
                ProtoTrust::decode(body).context("invalid ProtoTrust")?,
            )),
            msg_type::MIRROR_SETTING_STATUS => Ok(Self::MirrorSettingStatus(
                ProtoMirrorSettingStatus::decode(body)
                    .context("invalid ProtoMirrorSettingStatus")?,
            )),
            other => Ok(Self::Raw {
                msg_type: other,
                payload: body.to_vec(),
            }),
        }
    }
}

/// Streaming byte-deframer for TCP `65502` or chunked channel delivery (`MessageCodec.java`).
#[derive(Default)]
pub struct MirrorMessageDeframer {
    buf: Vec<u8>,
}

impl MirrorMessageDeframer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn push_bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_message(&mut self) -> Result<Option<MirrorCastMessage>> {
        if self.buf.len() < MESSAGE_CONVERT_HEADER_LEN {
            return Ok(None);
        }
        let len = u32::from_le_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_MESSAGE_CONVERT_PAYLOAD_LEN {
            self.buf.clear();
            bail!("MirrorMessageDeframer: payload length {len} exceeds limit");
        }
        let total = MESSAGE_CONVERT_HEADER_LEN + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let frame_bytes: Vec<u8> = self.buf.drain(..total).collect();
        let (msg, _) = MirrorCastMessage::decode_prefix(&frame_bytes)?;
        Ok(Some(msg))
    }
}

/// Active display configuration reported by the phone for one `screen_id` (`P0.java` / `SinkView.java`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorScreenDisplayConfig {
    pub session_id: u64,
    pub screen_id: u32,
    pub rtsp_port: u16,
    pub width: u32,
    pub height: u32,
    pub real_width: u32,
    pub real_height: u32,
    pub is_landscape: bool,
    pub is_flip_fold: bool,
    pub full_screen: bool,
    pub app_id: String,
    pub app_name: String,
    pub rounded_corner_radius: Option<ScreenCornerRect>,
    #[serde(default)]
    pub miplay_auth_params: Option<MiPlayCallKey>,
}

impl MirrorScreenDisplayConfig {
    /// Effective reference pixel dimensions for reverse touch/mouse coordinate mapping.
    pub fn effective_dimensions(&self) -> (u32, u32) {
        let w = if self.width > 0 {
            self.width
        } else if self.real_width > 0 {
            self.real_width
        } else {
            1080
        };
        let h = if self.height > 0 {
            self.height
        } else if self.real_height > 0 {
            self.real_height
        } else {
            2400
        };
        if self.is_landscape && w < h {
            (h, w)
        } else {
            (w, h)
        }
    }

    pub fn aspect_ratio(&self) -> f32 {
        let (w, h) = self.effective_dimensions();
        if h == 0 {
            0.0
        } else {
            w as f32 / h as f32
        }
    }

    /// 将设备上报的四角物理圆角半径（`rounded_corner_radius`）按当前投屏显示区尺寸 `(video_w, video_h)`
    /// 等比缩放为窗口像素下的 `[top_left, top_right, bottom_left, bottom_right]`。
    ///
    /// 若设备未上报圆角或四角均为 `0`，返回 `None`（由渲染层回退至默认比例估算值）。
    pub fn scaled_corner_radii(&self, video_w: f32, video_h: f32) -> Option<[f32; 4]> {
        let rc = self.rounded_corner_radius?;
        if rc.top_left == 0 && rc.top_right == 0 && rc.bottom_left == 0 && rc.bottom_right == 0 {
            return None;
        }
        let (ew, eh) = self.effective_dimensions();
        let ref_short = ew.min(eh).max(1) as f32;
        let vw = video_w.max(1.0);
        let vh = video_h.max(1.0);
        let video_short = vw.min(vh);
        let scale = video_short / ref_short;
        let max_r = video_short * 0.5;

        // 若视频流实际横竖屏方向与配置记录的方向不一致（例如旋转视频帧先于 `SIZE_CHANGED` 到达），
        // 按逆时针 90°（Android `ROTATION_90`）同步旋转四角归属。
        let video_is_landscape = vw > vh;
        let cfg_is_landscape = ew > eh;
        let (tl, tr, bl, br) = if video_is_landscape != cfg_is_landscape {
            (rc.top_right, rc.bottom_right, rc.top_left, rc.bottom_left)
        } else {
            (rc.top_left, rc.top_right, rc.bottom_left, rc.bottom_right)
        };

        Some([
            (tl as f32 * scale).clamp(0.0, max_r),
            (tr as f32 * scale).clamp(0.0, max_r),
            (bl as f32 * scale).clamp(0.0, max_r),
            (br as f32 * scale).clamp(0.0, max_r),
        ])
    }
}

fn default_audio_to_sink_true() -> bool {
    true
}

/// Per-peer `com.xiaomi.mirror:cast` session snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorCastPeerSession {
    pub peer_id: String,
    pub peer_ip: Option<String>,
    pub device_name: String,
    pub product_name: String,
    pub market_name: String,
    pub os_version_name: String,
    pub app_version: u32,
    pub capabilities: HashMap<String, String>,
    pub screens: HashMap<u32, MirrorScreenDisplayConfig>,
    pub recent_apps: Vec<RecentAppEntry>,
    #[serde(default)]
    pub miplay_auth_params: Option<MiPlayCallKey>,
    /// 当前是否将镜像音频流转到电脑端播放（`true` = 电脑发声，`false` = 手机扬声器发声）。
    #[serde(default = "default_audio_to_sink_true")]
    pub audio_to_sink: bool,
    /// 手机端最近一次通过 `VOLUME_VALUE (59)` 同步的媒体音量。
    #[serde(default)]
    pub volume_value: Option<i32>,
}

impl Default for MirrorCastPeerSession {
    fn default() -> Self {
        Self {
            peer_id: String::new(),
            peer_ip: None,
            device_name: String::new(),
            product_name: String::new(),
            market_name: String::new(),
            os_version_name: String::new(),
            app_version: 0,
            capabilities: HashMap::new(),
            screens: HashMap::new(),
            recent_apps: Vec::new(),
            miplay_auth_params: None,
            audio_to_sink: true,
            volume_value: None,
        }
    }
}

/// Callback invoked when `com.xiaomi.mirror:cast` reports a screen RTSP endpoint (`ON_CREATE` / `MirrorPort`).
pub type MirrorScreenReadyCallback =
    Arc<dyn Fn(&str, &MirrorScreenDisplayConfig, Option<&str>) -> Result<()> + Send + Sync>;

/// Callback invoked when `com.xiaomi.mirror:cast` reports screen size/orientation change.
pub type MirrorScreenResizeCallback =
    Arc<dyn Fn(&str, &MirrorScreenDisplayConfig) + Send + Sync>;

/// Callback invoked when `com.xiaomi.mirror:cast` closes/hides a screen (`ON_HIDE`).
pub type MirrorScreenClosedCallback = Arc<dyn Fn(&str, u32) + Send + Sync>;

/// `com.xiaomi.mirror:cast` 业务通道服务处理器（对应 `p194y3/AbstractC1055j.java` 与 `CommonMessageHandler.java`）。
pub struct MirrorCastChannelService {
    local_device_id: String,
    local_device_name: String,
    default_sink_width: u32,
    default_sink_height: u32,
    default_sink_density: u32,
    /// 新建投屏会话默认是否将手机声音流转到电脑端播放。
    default_audio_to_sink: AtomicBool,
    sessions: RwLock<HashMap<String, MirrorCastPeerSession>>,
    peer_ips: RwLock<HashMap<String, String>>,
    /// 记录近期已通过活跃 KCP 会话发起 `com.xiaomi.mirror:cast` 子路由的设备时间戳，防止备用直连发起器重复建连抢占。
    subroute_opening_at: RwLock<HashMap<String, std::time::Instant>>,
    outbound: Mutex<VecDeque<Vec<u8>>>,
    /// 按设备标识或对端 IP 隔离的反向控制与投屏信令出站队列，防止多设备并发投屏时控制包串流。
    outbound_by_peer: Mutex<HashMap<String, VecDeque<Vec<u8>>>>,
    on_screen_ready: Mutex<Option<MirrorScreenReadyCallback>>,
    on_screen_resize: Mutex<Option<MirrorScreenResizeCallback>>,
    on_screen_closed: Mutex<Option<MirrorScreenClosedCallback>>,
}

impl MirrorCastChannelService {
    pub fn new(local_device_id: impl Into<String>, local_device_name: impl Into<String>) -> Self {
        Self {
            local_device_id: local_device_id.into(),
            local_device_name: local_device_name.into(),
            default_sink_width: 1920,
            default_sink_height: 1080,
            default_sink_density: 160,
            default_audio_to_sink: AtomicBool::new(true),
            sessions: RwLock::new(HashMap::new()),
            peer_ips: RwLock::new(HashMap::new()),
            subroute_opening_at: RwLock::new(HashMap::new()),
            outbound: Mutex::new(VecDeque::new()),
            outbound_by_peer: Mutex::new(HashMap::new()),
            on_screen_ready: Mutex::new(None),
            on_screen_resize: Mutex::new(None),
            on_screen_closed: Mutex::new(None),
        }
    }

    fn strip_port(target: &str) -> &str {
        let trimmed = target.trim();
        if let Some((host, port)) = trimmed.rsplit_once(':') {
            if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
                return host;
            }
        }
        trimmed
    }

    pub fn set_peer_ip(&self, peer_id: &str, ip: impl Into<String>) {
        let ip_str = Self::strip_port(&ip.into()).to_string();
        if ip_str.is_empty() {
            return;
        }
        self.peer_ips
            .write()
            .unwrap()
            .insert(peer_id.to_string(), ip_str.clone());
        if let Some(sess) = self.sessions.write().unwrap().get_mut(peer_id) {
            sess.peer_ip = Some(ip_str);
        }
    }

    pub fn peer_ip(&self, peer_id: &str) -> Option<String> {
        let peer_ips = self.peer_ips.read().unwrap();
        if let Some(ip) = peer_ips.get(peer_id) {
            return Some(ip.clone());
        }
        peer_ips
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(peer_id))
            .map(|(_, v)| v.clone())
    }

    /// 根据设备 ID、IP 或 `ip:port` 解析关联的所有候选通道键（含 `peer_id` 与对端 IP）。
    fn candidate_keys_for(&self, target: &str) -> Vec<String> {
        let raw = target.trim();
        if raw.is_empty() {
            return Vec::new();
        }
        let bare = Self::strip_port(raw);
        let mut keys = vec![raw.to_string()];
        if !bare.eq_ignore_ascii_case(raw) {
            keys.push(bare.to_string());
        }
        let push_unique = |list: &mut Vec<String>, val: &str| {
            let v = val.trim();
            if !v.is_empty() && !list.iter().any(|existing| existing.eq_ignore_ascii_case(v)) {
                list.push(v.to_string());
            }
        };
        if let Ok(peer_ips) = self.peer_ips.read() {
            for (pid, ip) in peer_ips.iter() {
                if pid == "xiaomi-peer" {
                    continue;
                }
                if pid.eq_ignore_ascii_case(raw)
                    || pid.eq_ignore_ascii_case(bare)
                    || ip.eq_ignore_ascii_case(raw)
                    || ip.eq_ignore_ascii_case(bare)
                {
                    push_unique(&mut keys, pid);
                    push_unique(&mut keys, ip);
                }
            }
        }
        if let Ok(sessions) = self.sessions.read() {
            for (pid, sess) in sessions.iter() {
                let ip_match = sess.peer_ip.as_deref().is_some_and(|ip| {
                    ip.eq_ignore_ascii_case(raw) || ip.eq_ignore_ascii_case(bare)
                });
                if pid.eq_ignore_ascii_case(raw) || pid.eq_ignore_ascii_case(bare) || ip_match {
                    push_unique(&mut keys, pid);
                    if let Some(ip) = &sess.peer_ip {
                        push_unique(&mut keys, ip);
                    }
                }
            }
        }
        keys
    }

    pub fn set_screen_ready_callback(&self, cb: MirrorScreenReadyCallback) {
        *self.on_screen_ready.lock().unwrap() = Some(cb);
    }

    pub fn set_screen_resize_callback(&self, cb: MirrorScreenResizeCallback) {
        *self.on_screen_resize.lock().unwrap() = Some(cb);
    }

    pub fn set_screen_closed_callback(&self, cb: MirrorScreenClosedCallback) {
        *self.on_screen_closed.lock().unwrap() = Some(cb);
    }

    pub fn sessions_snapshot(&self) -> Vec<MirrorCastPeerSession> {
        self.sessions.read().unwrap().values().cloned().collect()
    }

    /// 查询指定设备当前是否已开启电脑端播放镜像声音。
    pub fn is_audio_to_sink_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        let sessions = self.sessions.read().unwrap();
        if keys.is_empty() {
            if sessions.len() == 1 {
                if let Some(sess) = sessions.values().next() {
                    return sess.audio_to_sink;
                }
            }
            return self.default_audio_to_sink.load(Ordering::Relaxed);
        }
        for sess in sessions.values() {
            if keys.iter().any(|k| {
                sess.peer_id.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            }) {
                return sess.audio_to_sink;
            }
        }
        self.default_audio_to_sink.load(Ordering::Relaxed)
    }

    /// 切换指定设备的镜像声音输出位置（`route_to_sink = true` 为电脑发声，`false` 为手机扬声器发声），
    /// 并向 `com.xiaomi.mirror:cast` 入队 `EVENT_PAD_SOUND_ON (32)` 控制包。
    pub fn set_audio_to_sink_for(&self, target: &str, route_to_sink: bool) -> bool {
        let keys = self.candidate_keys_for(target);
        let mut session_id = 0u64;
        {
            let mut sessions = self.sessions.write().unwrap();
            if keys.is_empty() {
                self.default_audio_to_sink
                    .store(route_to_sink, Ordering::Relaxed);
                for sess in sessions.values_mut() {
                    sess.audio_to_sink = route_to_sink;
                    if session_id == 0 {
                        session_id = sess
                            .screens
                            .get(&0)
                            .map(|s| s.session_id)
                            .unwrap_or(0);
                    }
                }
            } else {
                let mut matched_any = false;
                for sess in sessions.values_mut() {
                    if keys.iter().any(|k| {
                        sess.peer_id.eq_ignore_ascii_case(k)
                            || sess
                                .peer_ip
                                .as_deref()
                                .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
                    }) {
                        sess.audio_to_sink = route_to_sink;
                        matched_any = true;
                        if session_id == 0 {
                            session_id = sess
                                .screens
                                .get(&0)
                                .map(|s| s.session_id)
                                .unwrap_or(0);
                        }
                    }
                }
                if !matched_any || sessions.len() <= 1 {
                    self.default_audio_to_sink
                        .store(route_to_sink, Ordering::Relaxed);
                }
            }
        }
        let msg = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent::pad_sound_routing(
            session_id,
            route_to_sink,
        ));
        self.queue_message_for(target, &msg);
        route_to_sink
    }

    /// 判断指定设备（按 `device_id` 或对端 IP 匹配）是否已建立 `mirror:cast` 会话。
    pub fn has_session_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        if keys.is_empty() {
            return !self.sessions.read().unwrap().is_empty();
        }
        let sessions = self.sessions.read().unwrap();
        sessions.values().any(|sess| {
            keys.iter().any(|k| {
                sess.peer_id.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            })
        })
    }
    /// 标记指定设备已通过现有 KCP 会话发起 `com.xiaomi.mirror:cast` 子路由握手。
    pub fn mark_subroute_opening(&self, target: &str) {
        let now = std::time::Instant::now();
        let mut map = self.subroute_opening_at.write().unwrap();
        for key in self.candidate_keys_for(target) {
            map.insert(key, now);
        }
        let trimmed = Self::strip_port(target);
        if !trimmed.is_empty() {
            map.insert(trimmed.to_string(), now);
        }
    }

    /// 判断指定设备是否在 `within` 时间窗口内已由现有 KCP 会话发起 `mirror:cast` 子路由。
    pub fn is_subroute_opening(&self, target: &str, within: std::time::Duration) -> bool {
        let keys = self.candidate_keys_for(target);
        if keys.is_empty() {
            return false;
        }
        let map = self.subroute_opening_at.read().unwrap();
        map.iter().any(|(k, ts)| {
            ts.elapsed() <= within && keys.iter().any(|cand| k.eq_ignore_ascii_case(cand))
        })
    }

    pub fn clear_sessions(&self) {
        self.sessions.write().unwrap().clear();
        self.subroute_opening_at.write().unwrap().clear();
    }

    /// 仅清理指定设备的会话状态，不影响其他正在投屏的设备。
    pub fn clear_session_for(&self, target: &str) {
        let keys = self.candidate_keys_for(target);
        if keys.is_empty() {
            return;
        }
        {
            let mut opening = self.subroute_opening_at.write().unwrap();
            opening.retain(|k, _| !keys.iter().any(|cand| k.eq_ignore_ascii_case(cand)));
        }
        let mut sessions = self.sessions.write().unwrap();
        sessions.retain(|pid, sess| {
            !keys.iter().any(|k| {
                pid.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            })
        });
    }
    pub fn screen_config(&self, peer_id: &str, screen_id: u32) -> Option<MirrorScreenDisplayConfig> {
        self.sessions
            .read()
            .unwrap()
            .get(peer_id)
            .and_then(|s| s.screens.get(&screen_id).cloned())
    }

    /// 查询指定设备（`peer_id` 或对端 IP）的投屏画面几何参数；当仅有一台活跃设备时可回退至该设备配置。
    pub fn screen_config_for_target(&self, target: &str) -> Option<MirrorScreenDisplayConfig> {
        let keys = self.candidate_keys_for(target);
        let sessions = self.sessions.read().unwrap();
        for sess in sessions.values() {
            let matched = keys.iter().any(|k| {
                sess.peer_id.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            });
            if matched {
                if let Some(cfg) = sess
                    .screens
                    .get(&0)
                    .or_else(|| sess.screens.values().next())
                {
                    return Some(cfg.clone());
                }
            }
        }
        if keys.is_empty() || sessions.len() == 1 {
            return sessions
                .values()
                .find_map(|s| s.screens.get(&0).or_else(|| s.screens.values().next()).cloned());
        }
        None
    }

    /// 将 `MirrorCastMessage` 入队到通用出站队列。
    pub fn queue_message(&self, message: &MirrorCastMessage) -> Vec<u8> {
        let encoded = message.encode();
        self.outbound.lock().unwrap().push_back(encoded.clone());
        encoded
    }

    /// 通过 `com.xiaomi.mirror:cast` 发送 `ProtocolV1.TYPE_REMOTE_BROADCAST (38)`，
    /// 以手机端 `SYSTEM_UID (1000)` 唤醒 `com.milink.service/com.xiaomi.dist.file.service.SystemSettingReceiver`
    /// 并启用 `NotifyService`。
    pub fn queue_enable_dist_file_broadcast(&self) {
        #[derive(Clone, PartialEq, Message)]
        struct ProtoAndroidComponentName {
            #[prost(string, tag = "1")]
            package_name: String,
            #[prost(string, tag = "2")]
            class_name: String,
        }
        #[derive(Clone, PartialEq, Message)]
        struct ProtoAndroidIntent {
            #[prost(string, tag = "1")]
            action: String,
            #[prost(string, tag = "5")]
            package_name: String,
            #[prost(message, optional, tag = "6")]
            component: Option<ProtoAndroidComponentName>,
        }
        #[derive(Clone, PartialEq, Message)]
        struct ProtoRemoteBroadcast {
            #[prost(string, tag = "1")]
            sender: String,
            #[prost(message, optional, tag = "2")]
            intent: Option<ProtoAndroidIntent>,
        }
        let pb = ProtoRemoteBroadcast {
            sender: "com.milink.service".to_string(),
            intent: Some(ProtoAndroidIntent {
                action: "com.milink.service.connectivity.SHARE_FILE_STATE_CHANGED_ON".to_string(),
                package_name: "com.milink.service".to_string(),
                component: Some(ProtoAndroidComponentName {
                    package_name: "com.milink.service".to_string(),
                    class_name: "com.xiaomi.dist.file.service.SystemSettingReceiver".to_string(),
                }),
            }),
        };
        let _ = self.queue_message(&MirrorCastMessage::Raw {
            msg_type: 38,
            payload: pb.encode_to_vec(),
        });
    }

    /// 将 `MirrorCastMessage` 入队到指定设备（`peer_id` 或对端 IP）的专属出站队列。
    pub fn queue_message_for(&self, target: &str, message: &MirrorCastMessage) -> Vec<u8> {
        let trimmed = Self::strip_port(target);
        if trimmed.is_empty() {
            return self.queue_message(message);
        }
        let encoded = message.encode();
        self.outbound_by_peer
            .lock()
            .unwrap()
            .entry(trimmed.to_string())
            .or_default()
            .push_back(encoded.clone());
        encoded
    }

    /// 入队实时指针拖拽产生的单指 `ACTION_MOVE (2)` 事件；若目标设备出站队列末尾仍滞留有尚未发出的
    /// 同屏同指 `ACTION_MOVE` 帧，则直接覆盖为最新坐标，避免传输抖动时积压过期拖拽轨迹导致跟手延迟。
    pub fn queue_coalesced_finger_move_for(
        &self,
        target: &str,
        screen_id: u32,
        x: i32,
        y: i32,
        pointer_id: i32,
    ) -> Vec<u8> {
        let msg = MirrorCastMessage::Finger(ProtoFinger {
            session_id: 0,
            screen_id,
            action: 2,
            coords: vec![FingerCoord { x, y, pointer_id }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        });
        let encoded = msg.encode();
        let can_replace = |prev: &[u8]| -> bool {
            prev.first() == Some(&msg_type::FINGER)
                && matches!(
                    MirrorCastMessage::decode(prev),
                    Ok(MirrorCastMessage::Finger(ref f))
                        if f.action == 2
                            && f.screen_id == screen_id
                            && f.coords.len() == 1
                            && f.coords[0].pointer_id == pointer_id
                )
        };
        let trimmed = Self::strip_port(target);
        if trimmed.is_empty() {
            let mut q = self.outbound.lock().unwrap();
            if let Some(last) = q.back_mut() {
                if can_replace(last) {
                    *last = encoded.clone();
                    return encoded;
                }
            }
            q.push_back(encoded.clone());
            return encoded;
        }
        let mut by_peer = self.outbound_by_peer.lock().unwrap();
        let q = by_peer.entry(trimmed.to_string()).or_default();
        if let Some(last) = q.back_mut() {
            if can_replace(last) {
                *last = encoded.clone();
                return encoded;
            }
        }
        q.push_back(encoded.clone());
        encoded
    }

    /// 取出指定设备（按 `peer_id` 或对端 IP 关联匹配）的待发送 `MessageConvert` 帧。
    pub fn drain_outbound_for(&self, peer_id: &str) -> Vec<Vec<u8>> {
        let keys = self.candidate_keys_for(peer_id);
        let mut out = Vec::new();
        if !keys.is_empty() {
            let mut by_peer = self.outbound_by_peer.lock().unwrap();
            let matched_map_keys: Vec<String> = by_peer
                .keys()
                .filter(|map_k| keys.iter().any(|k| map_k.eq_ignore_ascii_case(k)))
                .cloned()
                .collect();
            for mk in matched_map_keys {
                if let Some(mut q) = by_peer.remove(&mk) {
                    out.extend(q.drain(..));
                }
            }
        }
        // 若存在未指定目标设备的广播/默认消息且当前无多设备歧义，则一并取出
        let single_or_empty = self.sessions.read().unwrap().len() <= 1 || keys.is_empty();
        if single_or_empty {
            out.extend(self.outbound.lock().unwrap().drain(..));
        }
        out
    }

    /// 取出全部待发送的 `MessageConvert` 帧（供单会话或测试使用）。
    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = self.outbound.lock().unwrap().drain(..).collect();
        let mut by_peer = self.outbound_by_peer.lock().unwrap();
        for (_, mut q) in by_peer.drain() {
            out.extend(q.drain(..));
        }
        out
    }

    /// 构造并入队 `com.xiaomi.mirror:cast` 连接建立时的两条初始化消息（对应 Mac `LiveScreenConnectionSession.connected(to:)`）：
    /// 1. `ProtoScreenAction` (`openMirrorScrren`: `session_id = now_ms`, `action = OPEN_MIRROR_SCREEN(4)`)
    /// 2. `ProtoTrust` (`queryPhoneAuthStatus`: `statusAction { authFeatures: [1] }`)
    pub fn queue_initiate_mirror(&self, session_id: u64) -> Vec<Vec<u8>> {
        let effective_session_id = if session_id <= 1 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1)
        } else {
            session_id
        };
        let open_mirror = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            effective_session_id,
            0,
            0,
            0,
        ));
        let trust_query = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status());
        let frames = vec![open_mirror.encode(), trust_query.encode()];
        let mut q = self.outbound.lock().unwrap();
        for f in &frames {
            q.push_back(f.clone());
        }
        frames
    }

    /// 入队 `ProtoRecentApps` 查询请求（`type = 72`，`action = 1`），对应 `-[HCRecentApps queryRecentAppsWithDevice:]`。
    pub fn queue_query_recent_apps(&self) -> Vec<u8> {
        self.queue_message(&MirrorCastMessage::RecentApps(ProtoRecentApps::request()))
    }

    /// 向指定设备入队 `ProtoRecentApps` 查询请求。
    pub fn queue_query_recent_apps_for(&self, target: &str) -> Vec<u8> {
        self.queue_message_for(
            target,
            &MirrorCastMessage::RecentApps(ProtoRecentApps::request()),
        )
    }

    /// 入队 `OPEN_OUTBOUND_APP` 请求，在桌面独立副屏窗口中拉起指定手机应用。
    pub fn queue_open_recent_app(&self, session_id: u64, package_name: &str) -> Vec<u8> {
        let msg = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_outbound_app(
            session_id,
            package_name,
            self.default_sink_width,
            self.default_sink_height,
            self.default_sink_density,
        ));
        self.queue_message(&msg)
    }

    /// 向指定设备入队 `OPEN_OUTBOUND_APP` 请求。
    pub fn queue_open_recent_app_for(
        &self,
        target: &str,
        session_id: u64,
        package_name: &str,
    ) -> Vec<u8> {
        let msg = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_outbound_app(
            session_id,
            package_name,
            self.default_sink_width,
            self.default_sink_height,
            self.default_sink_density,
        ));
        self.queue_message_for(target, &msg)
    }
    /// 返回指定对端 `peer_id` 最近一次缓存的手机最近应用列表；忽略大小写匹配，若 `peer_id` 为空则返回首个非空会话结果。
    pub fn recent_apps(&self, peer_id: &str) -> Vec<RecentAppEntry> {
        let sessions = self.sessions.read().unwrap();
        if let Some(s) = sessions.get(peer_id) {
            return s.recent_apps.clone();
        }
        if !peer_id.is_empty() {
            if let Some((_, s)) = sessions
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(peer_id))
            {
                return s.recent_apps.clone();
            }
        }
        sessions
            .values()
            .find(|s| !s.recent_apps.is_empty())
            .map(|s| s.recent_apps.clone())
            .unwrap_or_default()
    }

    /// 返回所有会话缓存的 `(peer_id, RecentAppEntry)` 列表，供 UI 快照聚合展示。
    pub fn all_recent_apps(&self) -> Vec<(String, RecentAppEntry)> {
        let sessions = self.sessions.read().unwrap();
        let mut out = Vec::new();
        for (peer_id, session) in sessions.iter() {
            for app in &session.recent_apps {
                out.push((peer_id.clone(), app.clone()));
            }
        }
        out
    }

    /// Handle one or more `MessageConvert` frames arriving on `com.xiaomi.mirror:cast`.
    pub fn handle_channel_payload(&self, peer_id: &str, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let messages = MirrorCastMessage::decode_all(payload)?;
        let mut replies = Vec::new();
        for msg in messages {
            let mut msg_replies = self.handle_message(peer_id, msg)?;
            replies.append(&mut msg_replies);
        }
        Ok(replies)
    }

    /// 投屏与应用流转关闭时拒绝入站 `com.xiaomi.mirror:cast` 请求：
    /// 收到手机预备连接事件 `EVENT_PREPARE_ADVANCED_CONNECTION (16)` 时立即回复失败（`0`），
    /// 避免手机端长时间阻塞等待超时；其余投屏启动帧静默忽略，不拉起任何投屏窗口。
    pub fn reject_channel_payload(&self, peer_id: &str, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let messages = MirrorCastMessage::decode_all(payload)?;
        let mut replies = Vec::new();
        for msg in messages {
            if let MirrorCastMessage::SimpleEvent(ev) = msg {
                if ev.event == 16 {
                    let reason = match ev.value {
                        Some(proto_simple_event::Value::VUint32(v)) => v,
                        _ => 0,
                    };
                    info!(
                        peer_id,
                        session_id = ev.session_id,
                        reason,
                        "Rejecting inbound mirror/app-relay prepare request while mirror relay switch is off"
                    );
                    replies.push(
                        MirrorCastMessage::SimpleEvent(
                            ProtoSimpleEvent::prepare_advanced_connection_response(
                                ev.session_id,
                                0,
                            ),
                        )
                        .encode(),
                    );
                    if reason == 1 {
                        replies.push(
                            MirrorCastMessage::SimpleEvent(
                                ProtoSimpleEvent::prepare_response_relay_app(ev.session_id, 0),
                            )
                            .encode(),
                        );
                    }
                }
            }
        }
        Ok(replies)
    }

    pub fn handle_message(&self, peer_id: &str, msg: MirrorCastMessage) -> Result<Vec<Vec<u8>>> {
        let mut replies = Vec::new();
        match msg {
            MirrorCastMessage::Heartbeat => {
                replies.push(MirrorCastMessage::Heartbeat.encode());
            }
            MirrorCastMessage::Handshake(hs) => {
                info!(
                    peer_id,
                    device_name = %hs.device_name,
                    product = %hs.product_name,
                    app_version = hs.app_version,
                    "com.xiaomi.mirror:cast Handshake received"
                );
                let peer_ip = self.peer_ip(peer_id);
                {
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip,
                            ..Default::default()
                        }
                    });
                    entry.device_name = hs.device_name;
                    entry.product_name = hs.product_name;
                    entry.market_name = hs.market_name;
                    entry.os_version_name = hs.os_version_name;
                    entry.app_version = hs.app_version;
                    entry.capabilities = hs.capabilities;
                }
                // Reply with Trust query (`LiveScreenTrustManager.queryPhoneAuthStatus`),
                // PC sink Handshake (`CommonMessageHandler.java:691-694`), and SyncScreenInfo.
                let trust_query =
                    MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status());
                let reply_hs = MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(
                    &self.local_device_id,
                    &self.local_device_name,
                ));
                let sync_info = MirrorCastMessage::ScreenAction(
                    ProtoScreenAction::sync_screen_info(
                        self.default_sink_width,
                        self.default_sink_height,
                        self.default_sink_density,
                    ),
                );
                replies.push(trust_query.encode());
                replies.push(reply_hs.encode());
                replies.push(sync_info.encode());
            }
            MirrorCastMessage::DeviceInfo(info) => {
                info!(
                    peer_id,
                    phone_name = %info.phone_name,
                    model = %info.phone_model,
                    miui = %info.miui_version,
                    "com.xiaomi.mirror:cast DeviceInfo received"
                );
                let mut sessions = self.sessions.write().unwrap();
                let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                    MirrorCastPeerSession {
                        peer_id: peer_id.to_string(),
                        peer_ip: self.peer_ip(peer_id),
                        ..Default::default()
                    }
                });
                if !info.phone_name.is_empty() {
                    entry.device_name = info.phone_name.clone();
                }
                if !info.phone_model.is_empty() {
                    entry.product_name = info.phone_model.clone();
                }
                // Acknowledge DeviceInfo (`DeviceInfo.ProtoPhoneInfo.AckResult.SUCCESS = 0`).
                let mut ack = info;
                ack.ack_ret = 0;
                replies.push(MirrorCastMessage::DeviceInfo(ack).encode());
            }
            MirrorCastMessage::ScreenConfigurationChanged(cfg) => {
                let port = if cfg.port > 0 {
                    cfg.port as u16
                } else {
                    DEFAULT_MIRROR_RTSP_PORT.saturating_add(cfg.screen_id as u16)
                };
                match cfg.configuration {
                    screen_config::PREPARE_CHECK => {
                        let prep = ProtoScreenAction::prepare_result(
                            cfg.session_id,
                            cfg.screen_id,
                            &cfg.app_id,
                            0,
                        );
                        replies.push(MirrorCastMessage::ScreenAction(prep).encode());
                    }
                    screen_config::ON_CREATE => {
                        let peer_ip = self.peer_ip(peer_id);
                        let cached_auth = self
                            .sessions
                            .read()
                            .unwrap()
                            .get(peer_id)
                            .and_then(|s| s.miplay_auth_params.clone());
                        let is_landscape = cfg.is_landscape
                            || (cfg.width > 0 && cfg.height > 0 && cfg.width > cfg.height);
                        let display_cfg = MirrorScreenDisplayConfig {
                            session_id: cfg.session_id,
                            screen_id: cfg.screen_id,
                            rtsp_port: port,
                            width: cfg.width,
                            height: cfg.height,
                            real_width: cfg.real_width,
                            real_height: cfg.real_height,
                            is_landscape,
                            is_flip_fold: cfg.is_flip_fold,
                            full_screen: cfg.full_screen,
                            app_id: cfg.app_id.clone(),
                            app_name: cfg.app_name.clone(),
                            rounded_corner_radius: cfg.rounded_corner_radius,
                            miplay_auth_params: cached_auth,
                        };
                        info!(
                            peer_id,
                            screen_id = display_cfg.screen_id,
                            rtsp_port = display_cfg.rtsp_port,
                            width = display_cfg.width,
                            height = display_cfg.height,
                            real_width = display_cfg.real_width,
                            real_height = display_cfg.real_height,
                            is_landscape = display_cfg.is_landscape,
                            rounded_corner_radius = ?display_cfg.rounded_corner_radius,
                            has_auth = display_cfg.miplay_auth_params.is_some(),
                            "com.xiaomi.mirror:cast ON_CREATE display ready"
                        );
                        let route_to_sink = {
                            let default_audio =
                                self.default_audio_to_sink.load(Ordering::Relaxed);
                            let mut sessions = self.sessions.write().unwrap();
                            let entry =
                                sessions.entry(peer_id.to_string()).or_insert_with(|| {
                                    MirrorCastPeerSession {
                                        peer_id: peer_id.to_string(),
                                        peer_ip: peer_ip.clone(),
                                        audio_to_sink: default_audio,
                                        ..Default::default()
                                    }
                                });
                            entry.screens.insert(cfg.screen_id, display_cfg.clone());
                            entry.audio_to_sink
                        };
                        if cfg.screen_id == 0 {
                            // 镜像主屏就绪后立即下发 `EVENT_PAD_SOUND_ON (32)` 同步发声端设置，
                            // 使手机端开启媒体音频采集混音并静音外放（或按用户选择保留手机发声）。
                            replies.push(
                                MirrorCastMessage::SimpleEvent(
                                    ProtoSimpleEvent::pad_sound_routing(
                                        cfg.session_id,
                                        route_to_sink,
                                    ),
                                )
                                .encode(),
                            );
                        }
                        if let Some(cb) = self.on_screen_ready.lock().unwrap().clone() {
                            cb(peer_id, &display_cfg, peer_ip.as_deref())?;
                        }
                    }
                    screen_config::SIZE_CHANGED | screen_config::FULL_SCREEN_CHANGED => {
                        let updated = {
                            let mut sessions = self.sessions.write().unwrap();
                            let entry =
                                sessions.entry(peer_id.to_string()).or_insert_with(|| {
                                    MirrorCastPeerSession {
                                        peer_id: peer_id.to_string(),
                                        peer_ip: self.peer_ip(peer_id),
                                        ..Default::default()
                                    }
                                });
                            let disp = entry.screens.entry(cfg.screen_id).or_insert_with(|| {
                                MirrorScreenDisplayConfig {
                                    session_id: cfg.session_id,
                                    screen_id: cfg.screen_id,
                                    rtsp_port: port,
                                    width: cfg.width,
                                    height: cfg.height,
                                    real_width: cfg.real_width,
                                    real_height: cfg.real_height,
                                    is_landscape: cfg.is_landscape,
                                    is_flip_fold: cfg.is_flip_fold,
                                    full_screen: cfg.full_screen,
                                    app_id: cfg.app_id.clone(),
                                    app_name: cfg.app_name.clone(),
                                    rounded_corner_radius: cfg.rounded_corner_radius,
                                    miplay_auth_params: None,
                                }
                            });
                            if cfg.width > 0 {
                                disp.width = cfg.width;
                            }
                            if cfg.height > 0 {
                                disp.height = cfg.height;
                            }
                            if cfg.real_width > 0 {
                                disp.real_width = cfg.real_width;
                            }
                            if cfg.real_height > 0 {
                                disp.real_height = cfg.real_height;
                            }
                            if let Some(rc) = cfg.rounded_corner_radius {
                                if rc.top_left > 0
                                    || rc.top_right > 0
                                    || rc.bottom_left > 0
                                    || rc.bottom_right > 0
                                {
                                    disp.rounded_corner_radius = Some(rc);
                                }
                            }
                            disp.is_landscape = cfg.is_landscape
                                || (disp.width > 0 && disp.height > 0 && disp.width > disp.height);
                            disp.is_flip_fold = cfg.is_flip_fold;
                            disp.full_screen = cfg.full_screen;
                            disp.clone()
                        };
                        info!(
                            peer_id,
                            screen_id = updated.screen_id,
                            width = updated.width,
                            height = updated.height,
                            is_landscape = updated.is_landscape,
                            "com.xiaomi.mirror:cast SIZE_CHANGED display updated"
                        );
                        if let Some(cb) = self.on_screen_resize.lock().unwrap().clone() {
                            cb(peer_id, &updated);
                        }
                    }
                    screen_config::ON_HIDE => {
                        info!(
                            peer_id,
                            screen_id = cfg.screen_id,
                            "com.xiaomi.mirror:cast ON_HIDE received"
                        );
                        if let Some(sess) = self.sessions.write().unwrap().get_mut(peer_id) {
                            sess.screens.remove(&cfg.screen_id);
                        }
                        if let Some(cb) = self.on_screen_closed.lock().unwrap().clone() {
                            cb(peer_id, cfg.screen_id);
                        }
                    }
                    other => {
                        debug!(
                            peer_id,
                            configuration = other,
                            screen_id = cfg.screen_id,
                            "com.xiaomi.mirror:cast ScreenConfigurationChanged handled"
                        );
                    }
                }
            }
            MirrorCastMessage::UpdateMirrorPort(mp) => {
                let port = if mp.port > 0 {
                    mp.port as u16
                } else {
                    DEFAULT_MIRROR_RTSP_PORT
                };
                info!(
                    peer_id,
                    screen_id = mp.screen_id,
                    port,
                    "com.xiaomi.mirror:cast UpdateMirrorPort received"
                );
                let peer_ip = self.peer_ip(peer_id);
                let display_cfg = {
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: peer_ip.clone(),
                            ..Default::default()
                        }
                    });
                    let disp = entry.screens.entry(mp.screen_id).or_insert_with(|| {
                        MirrorScreenDisplayConfig {
                            session_id: mp.session_id,
                            screen_id: mp.screen_id,
                            rtsp_port: port,
                            width: 1080,
                            height: 2400,
                            real_width: 1080,
                            real_height: 2400,
                            is_landscape: false,
                            is_flip_fold: false,
                            full_screen: false,
                            app_id: String::new(),
                            app_name: String::new(),
                            rounded_corner_radius: None,
                            miplay_auth_params: None,
                        }
                    });
                    disp.rtsp_port = port;
                    disp.clone()
                };
                if let Some(cb) = self.on_screen_ready.lock().unwrap().clone() {
                    cb(peer_id, &display_cfg, peer_ip.as_deref())?;
                }
            }
            MirrorCastMessage::RecentApps(recent) => {
                let parsed = recent.extract_recent_apps();
                info!(
                    peer_id,
                    count = parsed.len(),
                    "com.xiaomi.mirror:cast ProtoRecentApps received"
                );
                let mut sessions = self.sessions.write().unwrap();
                let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                    MirrorCastPeerSession {
                        peer_id: peer_id.to_string(),
                        peer_ip: self.peer_ip(peer_id),
                        ..Default::default()
                    }
                });
                entry.recent_apps = parsed;
            }
            MirrorCastMessage::SimpleEvent(ev) => {
                if ev.event == 16 {
                    // 手机端主动发起投屏/应用流转/一碰传时先发送 `EVENT_PREPARE_ADVANCED_CONNECTION (16)`
                    // 并阻塞等待 `EVENT_PREPARE_ADVANCED_CONNECTION_RESPONSE (17, intValue = 1)`
                    //（`com.xiaomi.mirror.relay.C0667s0`、`y0.java:434-460`、`K.java:100-124`）。
                    let reason = match ev.value {
                        Some(proto_simple_event::Value::VUint32(v)) => v,
                        _ => 0,
                    };
                    info!(
                        peer_id,
                        session_id = ev.session_id,
                        reason,
                        "com.xiaomi.mirror:cast received EVENT_PREPARE_ADVANCED_CONNECTION; replying success"
                    );
                    replies.push(
                        MirrorCastMessage::SimpleEvent(
                            ProtoSimpleEvent::prepare_advanced_connection_response(
                                ev.session_id,
                                1,
                            ),
                        )
                        .encode(),
                    );
                    if reason == 1 {
                        replies.push(
                            MirrorCastMessage::SimpleEvent(
                                ProtoSimpleEvent::prepare_response_relay_app(ev.session_id, 1),
                            )
                            .encode(),
                        );
                    } else if reason == 2 {
                        // `REASON_PREPARE_ADVANCED_FOR_SCREEN_MIRROR = 2`（手机开启镜像）：
                        // 同步桌面端身份与分辨率并下发 `OPEN_MIRROR_SCREEN (4)`，触发手机拉起 RTSP `:7236` 与 `ON_CREATE`。
                        let trust_query =
                            MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status());
                        let reply_hs = MirrorCastMessage::Handshake(
                            ProtoHandshake::default_pc_sink(
                                &self.local_device_id,
                                &self.local_device_name,
                            ),
                        );
                        let sync_info = MirrorCastMessage::ScreenAction(
                            ProtoScreenAction::sync_screen_info(
                                self.default_sink_width,
                                self.default_sink_height,
                                self.default_sink_density,
                            ),
                        );
                        let effective_sid = if ev.session_id == 0 {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(1)
                        } else {
                            ev.session_id
                        };
                        let open_mirror = MirrorCastMessage::ScreenAction(
                            ProtoScreenAction::open_mirror_screen(effective_sid, 0, 0, 0),
                        );
                        replies.push(trust_query.encode());
                        replies.push(reply_hs.encode());
                        replies.push(sync_info.encode());
                        replies.push(open_mirror.encode());
                    }
                } else if ev.event == 36 {
                    // `EVENT_WINDOW_CONTROL_BUTTONS_SHOW_MIRROR = 36`（手机窗口控制栏拉起镜像，`R2/d.java:217`）。
                    let effective_sid = if ev.session_id == 0 {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(1)
                    } else {
                        ev.session_id
                    };
                    info!(
                        peer_id,
                        session_id = effective_sid,
                        "com.xiaomi.mirror:cast received EVENT_WINDOW_CONTROL_BUTTONS_SHOW_MIRROR; opening mirror"
                    );
                    replies.push(
                        MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
                            effective_sid,
                            0,
                            0,
                            0,
                        ))
                        .encode(),
                    );
                } else if let Some(call_key) = ev.extract_mirror_call_key() {
                    info!(
                        peer_id,
                        event = ev.event,
                        "com.xiaomi.mirror:cast received MiPlay mirrorCallKey"
                    );
                    let mut sessions = self.sessions.write().unwrap();
                    let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                        MirrorCastPeerSession {
                            peer_id: peer_id.to_string(),
                            peer_ip: self.peer_ip(peer_id),
                            ..Default::default()
                        }
                    });
                    for disp in entry.screens.values_mut() {
                        disp.miplay_auth_params = Some(call_key.clone());
                    }
                    entry.miplay_auth_params = Some(call_key);
                } else if ev.event == 32 {
                    if let Some(proto_simple_event::Value::VBool(phone_sound_on)) = ev.value {
                        let route_to_sink = !phone_sound_on;
                        let mut sessions = self.sessions.write().unwrap();
                        let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                            MirrorCastPeerSession {
                                peer_id: peer_id.to_string(),
                                peer_ip: self.peer_ip(peer_id),
                                ..Default::default()
                            }
                        });
                        entry.audio_to_sink = route_to_sink;
                        debug!(
                            peer_id,
                            route_to_sink,
                            "com.xiaomi.mirror:cast EVENT_PAD_SOUND_ON state updated"
                        );
                    }
                } else {
                    debug!(
                        peer_id,
                        event = ev.event,
                        "com.xiaomi.mirror:cast ProtoSimpleEvent received"
                    );
                }
            }
            MirrorCastMessage::VolumeValue(vol) => {
                let mut sessions = self.sessions.write().unwrap();
                let entry = sessions.entry(peer_id.to_string()).or_insert_with(|| {
                    MirrorCastPeerSession {
                        peer_id: peer_id.to_string(),
                        peer_ip: self.peer_ip(peer_id),
                        ..Default::default()
                    }
                });
                entry.volume_value = Some(vol.value);
                debug!(
                    peer_id,
                    volume = vol.value,
                    "com.xiaomi.mirror:cast VolumeValue updated"
                );
            }
            MirrorCastMessage::AudioChannel(ch) => {
                debug!(
                    peer_id,
                    event_type = ch.event_type,
                    channel_type = ch.channel_type,
                    port = ch.port,
                    "com.xiaomi.mirror:cast AudioChannelEvent observed"
                );
            }
            other => {
                debug!(
                    peer_id,
                    msg_type = other.msg_type(),
                    "com.xiaomi.mirror:cast inbound message observed"
                );
            }
        }
        Ok(replies)
    }
}

impl InterconnectService for MirrorCastChannelService {
    fn service_name(&self) -> &'static str {
        MIRROR_CAST_SERVICE_ID
    }

    fn service_mask(&self) -> u32 {
        service_mask::MIRROR
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_convert_roundtrip_handshake_and_screen_config() {
        let hs = MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(
            "DEV_PC_01",
            "Xiaomi Workstation",
        ));
        let bytes = hs.encode();
        assert_eq!(bytes[0], msg_type::HANDSHAKE);
        let payload_len = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
        assert_eq!(payload_len + MESSAGE_CONVERT_HEADER_LEN, bytes.len());

        let decoded = MirrorCastMessage::decode(&bytes).unwrap();
        assert_eq!(decoded, hs);

        let cfg = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 42,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                ack: true,
                port: 7236,
                width: 1080,
                height: 2400,
                support: true,
                full_screen: false,
                on_create_from: create_screen_reason::DOCK_BAR,
                app_id: String::new(),
                support_max: 3,
                phone_screen_type: 0,
                is_landscape: false,
                app_name: String::new(),
                app_icon: Vec::new(),
                screenshot: Vec::new(),
                rounded_corner_radius: Some(ScreenCornerRect {
                    top_left: 100,
                    top_right: 100,
                    bottom_left: 100,
                    bottom_right: 100,
                }),
                volume_value: 8,
                is_support_change_volume: true,
                is_flip_fold: false,
                real_width: 1440,
                real_height: 3200,
                window_type: 0,
                public_key_encrypted: Vec::new(),
                is_support_sub_screen_with_lock: true,
                screen_on_hide_reason: 0,
            },
        ));
        let cfg_bytes = cfg.encode();
        assert_eq!(cfg_bytes[0], msg_type::SCREEN_CONFIGURATION_CHANGED);
        assert_eq!(MirrorCastMessage::decode(&cfg_bytes).unwrap(), cfg);
    }

    #[test]
    fn streaming_deframer_handles_split_and_concatenated_frames() {
        let m1 = MirrorCastMessage::Command(ProtoCommand {
            screen_id: 0,
            down: true,
            command_type: command_type::HOME,
        });
        let m2 = MirrorCastMessage::UpdateMirrorPort(ProtoMirrorPort {
            session_id: 99,
            screen_id: 0,
            port: 7236,
        });
        let mut combined = m1.encode();
        combined.extend_from_slice(&m2.encode());

        let mut deframer = MirrorMessageDeframer::new();
        deframer.push_bytes(&combined[..3]);
        assert!(deframer.next_message().unwrap().is_none());
        deframer.push_bytes(&combined[3..]);

        assert_eq!(deframer.next_message().unwrap(), Some(m1));
        assert_eq!(deframer.next_message().unwrap(), Some(m2));
        assert_eq!(deframer.next_message().unwrap(), None);
    }

    #[test]
    fn recent_apps_and_transparent_share_messages_roundtrip() {
        let req = MirrorCastMessage::RecentApps(ProtoRecentApps::request());
        let encoded = req.encode();
        assert_eq!(encoded[0], msg_type::RECENT_APPS);
        let decoded = MirrorCastMessage::decode(&encoded).unwrap();
        assert_eq!(decoded, req);

        let resp = ProtoRecentApps {
            data: Some(ProtoClipData {
                files: vec![ProtoClipDataFile {
                    url: "/tmp/mm.png".into(),
                    name: "mm.png".into(),
                    size: 4,
                    icon_bytes: vec![0x89, b'P', b'N', b'G'],
                }],
                datas: vec![ProtoClipDataItem {
                    format: 0,
                    content: "com.tencent.mm,微信".into(),
                    text_type: String::new(),
                    flags: 0,
                    url: String::new(),
                }],
            }),
            action: 0,
            app_info: vec![ProtoAppInfo {
                package_name: "com.tencent.mm".into(),
                sub_screen_enabled: true,
                fold_screen_state: 1,
                phone_type: 2,
                support_out_screen: true,
            }],
        };
        let entries = resp.extract_recent_apps();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].package_name, "com.tencent.mm");
        assert_eq!(entries[0].app_name, "微信");
        assert!(entries[0].sub_screen_enabled);
        assert!(entries[0].support_out_screen);

        let share_prep = MirrorCastMessage::ShareOpenScreen(ProtoShareOpenScreen::prepare(
            "com.tencent.mm",
            "com.tencent.mm.ui.tools.ShareImgUI",
            "android.intent.action.SEND",
            "image/*",
            1001,
            1080,
            2400,
        ));
        assert_eq!(
            MirrorCastMessage::decode(&share_prep.encode()).unwrap(),
            share_prep
        );

        let cross_share = MirrorCastMessage::CrossFileShare(ProtoCrossFileShare::start(
            1001,
            vec![ProtoClipDataFile {
                url: "/tmp/a.jpg".into(),
                name: "a.jpg".into(),
                size: 1024,
                icon_bytes: Vec::new(),
            }],
        ));
        assert_eq!(
            MirrorCastMessage::decode(&cross_share.encode()).unwrap(),
            cross_share
        );
    }

    #[test]
    fn trust_and_mirror_call_key_on_create_flow() {
        let trust = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status());
        let trust_bytes = trust.encode();
        assert_eq!(trust_bytes[0], msg_type::TRUST);
        assert_eq!(MirrorCastMessage::decode(&trust_bytes).unwrap(), trust);

        let mut key_bytes_vec: Vec<i32> = b"0123456789abcdef".iter().map(|&b| b as i32).collect();
        key_bytes_vec.push(0);
        key_bytes_vec.extend(b"fedcba9876543210".iter().map(|&b| b as i32));
        let json_payload = serde_json::json!({ "keyBytes": key_bytes_vec }).to_string();
        let simple_ev = ProtoSimpleEvent {
            session_id: 777,
            event: 22,
            value: Some(proto_simple_event::Value::VStr(json_payload)),
        };
        let extracted = simple_ev.extract_mirror_call_key().expect("call key");
        assert_eq!(extracted.aes_key, "0123456789abcdef");
        assert_eq!(extracted.auth_key, "0123456789abcdef");
        assert_eq!(extracted.aes_iv, "fedcba9876543210");

        let svc = MirrorCastChannelService::new("PC_01", "MacBook");
        svc.set_peer_ip("192.168.1.88", "192.168.1.88");
        let ev_replies = svc
            .handle_message("192.168.1.88", MirrorCastMessage::SimpleEvent(simple_ev))
            .unwrap();
        assert!(ev_replies.is_empty());

        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 777,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                ack: false,
                port: 7236,
                width: 1080,
                height: 2400,
                support: true,
                full_screen: false,
                on_create_from: 0,
                app_id: String::new(),
                support_max: 1,
                phone_screen_type: 0,
                is_landscape: false,
                app_name: String::new(),
                app_icon: Vec::new(),
                screenshot: Vec::new(),
                rounded_corner_radius: None,
                volume_value: 0,
                is_support_change_volume: true,
                is_flip_fold: false,
                real_width: 1080,
                real_height: 2400,
                window_type: 0,
                public_key_encrypted: Vec::new(),
                is_support_sub_screen_with_lock: true,
                screen_on_hide_reason: 0,
            },
        ));
        let create_replies = svc.handle_message("192.168.1.88", on_create).unwrap();
        assert_eq!(create_replies.len(), 1);
        assert_eq!(
            MirrorCastMessage::decode(&create_replies[0]).unwrap(),
            MirrorCastMessage::SimpleEvent(ProtoSimpleEvent::pad_sound_routing(777, true))
        );
        let screen_cfg = svc.screen_config("192.168.1.88", 0).expect("screen 0");
        assert_eq!(screen_cfg.miplay_auth_params, Some(extracted));
    }

    #[test]
    fn scaled_corner_radii_tracks_device_aspect_and_rotation() {
        let mut cfg = MirrorScreenDisplayConfig {
            session_id: 1,
            screen_id: 0,
            rtsp_port: 7236,
            width: 1080,
            height: 2400,
            real_width: 1440,
            real_height: 3200,
            is_landscape: false,
            is_flip_fold: false,
            full_screen: false,
            app_id: String::new(),
            app_name: String::new(),
            rounded_corner_radius: Some(ScreenCornerRect {
                top_left: 108,
                top_right: 120,
                bottom_left: 96,
                bottom_right: 84,
            }),
            miplay_auth_params: None,
        };

        // 竖屏按短边 540 / 1080 = 0.5 等比缩放
        let portrait = cfg.scaled_corner_radii(540.0, 1200.0).expect("radii");
        assert_eq!(portrait, [54.0, 60.0, 48.0, 42.0]);

        // 视频旋转为横屏但配置尚未更新时，按逆时针 90° 映射四角：(tr, br, tl, bl)
        let rotated = cfg.scaled_corner_radii(1200.0, 540.0).expect("rotated radii");
        assert_eq!(rotated, [60.0, 42.0, 54.0, 48.0]);

        // 四角全 0 时返回 None 以触发默认圆角回退
        cfg.rounded_corner_radius = Some(ScreenCornerRect {
            top_left: 0,
            top_right: 0,
            bottom_left: 0,
            bottom_right: 0,
        });
        assert_eq!(cfg.scaled_corner_radii(540.0, 1200.0), None);
    }

    #[test]
    fn phone_initiated_prepare_advanced_mirror_replies_and_opens_screen() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Linux Desktop");
        let prepare_req = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 1_794_236_738_456,
            event: 16, // EVENT_PREPARE_ADVANCED_CONNECTION
            value: Some(proto_simple_event::Value::VUint32(2)), // REASON_PREPARE_ADVANCED_FOR_SCREEN_MIRROR
        });
        let replies = svc
            .handle_message("192.168.49.1", prepare_req)
            .expect("handle EVENT_PREPARE_ADVANCED_CONNECTION");
        assert_eq!(replies.len(), 5);

        let r0 = MirrorCastMessage::decode(&replies[0]).expect("reply 0");
        assert_eq!(
            r0,
            MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                session_id: 1_794_236_738_456,
                event: 17, // EVENT_PREPARE_ADVANCED_CONNECTION_RESPONSE
                value: Some(proto_simple_event::Value::VUint32(1)), // RESULT_PREPARE_ADVANCED_SUCCESS
            })
        );
        assert_eq!(replies[1][0], msg_type::TRUST);
        assert_eq!(replies[2][0], msg_type::HANDSHAKE);

        let r3 = MirrorCastMessage::decode(&replies[3]).expect("reply 3");
        match r3 {
            MirrorCastMessage::ScreenAction(sa) => {
                assert_eq!(sa.action, screen_action::SYNC_SCREEN_INFO);
            }
            other => panic!("expected SYNC_SCREEN_INFO, got {other:?}"),
        }

        let r4 = MirrorCastMessage::decode(&replies[4]).expect("reply 4");
        match r4 {
            MirrorCastMessage::ScreenAction(sa) => {
                assert_eq!(sa.action, screen_action::OPEN_MIRROR_SCREEN);
                assert_eq!(sa.session_id, 1_794_236_738_456);
            }
            other => panic!("expected OPEN_MIRROR_SCREEN, got {other:?}"),
        }
    }

    #[test]
    fn coalesced_finger_move_replaces_unsent_move_while_preserving_down_and_up() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Linux Desktop");
        let down = MirrorCastMessage::Finger(ProtoFinger {
            session_id: 0,
            screen_id: 0,
            action: 0,
            coords: vec![FingerCoord {
                x: 100,
                y: 200,
                pointer_id: 0,
            }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        });
        let up = MirrorCastMessage::Finger(ProtoFinger {
            session_id: 0,
            screen_id: 0,
            action: 1,
            coords: vec![FingerCoord {
                x: 180,
                y: 260,
                pointer_id: 0,
            }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        });

        svc.queue_message_for("198.51.100.10", &down);
        svc.queue_coalesced_finger_move_for("198.51.100.10", 0, 120, 220, 0);
        svc.queue_coalesced_finger_move_for("198.51.100.10", 0, 150, 240, 0);
        svc.queue_coalesced_finger_move_for("198.51.100.10", 0, 175, 255, 0);
        svc.queue_message_for("198.51.100.10", &up);

        let drained = svc.drain_outbound_for("198.51.100.10");
        assert_eq!(drained.len(), 3, "expected DOWN + latest MOVE + UP");
        let m1 = MirrorCastMessage::decode(&drained[1]).expect("decode coalesced move");
        match m1 {
            MirrorCastMessage::Finger(f) => {
                assert_eq!(f.action, 2);
                assert_eq!(f.coords[0].x, 175);
                assert_eq!(f.coords[0].y, 255);
            }
            other => panic!("expected Finger MOVE, got {other:?}"),
        }
    }

    #[test]
    fn pad_sound_routing_encodes_explicit_vbool_and_on_create_emits_sound_routing() {
        // `route_to_sink = true` 必须显式编码 `oneof` tag 6 (`0x30, 0x00`)，使手机端收到 `booleanValue = false` 后将声音路由到电脑
        let ev_pc = ProtoSimpleEvent::pad_sound_routing(42, true);
        let raw_pc = ev_pc.encode_to_vec();
        assert!(
            raw_pc.windows(2).any(|w| w == [0x30, 0x00]),
            "expected explicit tag 6 = false (0x30, 0x00) in {raw_pc:02x?}"
        );
        let decoded_pc = ProtoSimpleEvent::decode(raw_pc.as_slice()).unwrap();
        assert_eq!(decoded_pc.event, 32);
        assert_eq!(decoded_pc.value, Some(proto_simple_event::Value::VBool(false)));

        let ev_phone = ProtoSimpleEvent::pad_sound_routing(42, false);
        let decoded_phone = ProtoSimpleEvent::decode(ev_phone.encode_to_vec().as_slice()).unwrap();
        assert_eq!(
            decoded_phone.value,
            Some(proto_simple_event::Value::VBool(true))
        );

        let svc = MirrorCastChannelService::new("DEV_PC_01", "Test Workstation");
        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 99,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                port: 7236,
                width: 1080,
                height: 2400,
                real_width: 1080,
                real_height: 2400,
                ..Default::default()
            },
        ));
        let replies = svc.handle_message("PEER_DEMO_01", on_create).unwrap();
        let has_sound_on = replies.iter().any(|frame| {
            matches!(
                MirrorCastMessage::decode(frame),
                Ok(MirrorCastMessage::SimpleEvent(ref ev))
                    if ev.event == 32
                        && ev.session_id == 99
                        && ev.value == Some(proto_simple_event::Value::VBool(false))
            )
        });
        assert!(has_sound_on, "ON_CREATE for screen 0 should emit EVENT_PAD_SOUND_ON");
    }

    #[test]
    fn reject_channel_payload_fails_prepare_events_and_skips_screen_ready_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let svc = MirrorCastChannelService::new("DEV_PC_01", "Test Workstation");
        let ready_hits = Arc::new(AtomicUsize::new(0));
        let ready_hits_cb = Arc::clone(&ready_hits);
        svc.set_screen_ready_callback(Arc::new(move |_, _, _| {
            ready_hits_cb.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }));

        // 手机发起应用流转预备事件 (event = 16, reason = 1)
        let prepare_app = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 77,
            event: 16,
            value: Some(proto_simple_event::Value::VUint32(1)),
        })
        .encode();
        let replies = svc
            .reject_channel_payload("PEER_DEMO_01", &prepare_app)
            .unwrap();
        assert_eq!(replies.len(), 2);
        let mut saw_adv_fail = false;
        let mut saw_relay_fail = false;
        for frame in replies {
            if let Ok(MirrorCastMessage::SimpleEvent(ev)) = MirrorCastMessage::decode(&frame) {
                if ev.event == 17
                    && ev.session_id == 77
                    && ev.value == Some(proto_simple_event::Value::VUint32(0))
                {
                    saw_adv_fail = true;
                }
                if ev.event == 27
                    && ev.session_id == 77
                    && ev.value == Some(proto_simple_event::Value::VUint32(0))
                {
                    saw_relay_fail = true;
                }
            }
        }
        assert!(saw_adv_fail && saw_relay_fail);

        // 入站 ON_CREATE 同样被忽略，不会拉起投屏回调
        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 77,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                port: 7236,
                ..Default::default()
            },
        ))
        .encode();
        let ignored = svc
            .reject_channel_payload("PEER_DEMO_01", &on_create)
            .unwrap();
        assert!(ignored.is_empty());
        assert_eq!(ready_hits.load(AtomicOrdering::SeqCst), 0);
    }
}
