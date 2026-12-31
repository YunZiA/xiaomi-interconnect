//! 投屏消息字段、枚举与业务载荷模型。

use super::*;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// Continuity Channel 服务名，来源：p194y3/z.java:1064–1066。
pub const MIRROR_CAST_PACKAGE: &str = "com.xiaomi.mirror";
pub const MIRROR_CAST_SERVICE_ID: &str = "cast";
pub const MIRROR_CAST_FULL_SERVICE_NAME: &str = "com.xiaomi.mirror:cast";
pub const MIRROR_CAR_CAST_SERVICE_ID: &str = "car-cast";
pub const MIRROR_INPUT_SERVICE_ID: &str = "mirror_cast";
pub const MIRROR_INPUT_FULL_SERVICE_NAME: &str = "com.xiaomi.mirror:mirror_cast";
pub const MIRROR_CAST_TRUST_LEVEL: u32 = 48;
pub const MIRROR_RECENT_APPS_SERVICE_ID: &str = "RecentApps";
pub const MIRROR_RECENT_APPS_FULL_SERVICE_NAME: &str = "com.xiaomi.mirror:RecentApps";
pub const MIRROR_RECENT_APPS_TRUST_LEVEL: u32 = 0x10;
pub const RECENT_APPS_ACTION_REQUEST: i32 = 1;
pub const RECENT_APPS_ACTION_RESPONSE: i32 = 2;
pub const MIRROR_DIRECT_TCP_PORT: u16 = 65502;

/// MessageConvert 固定帧头（type: u8，len: u32_le）。
pub const MESSAGE_CONVERT_HEADER_LEN: usize = 5;
/// 单帧 MessageConvert 的载荷上限（16 MiB）。
pub const MAX_MESSAGE_CONVERT_PAYLOAD_LEN: usize = 16 * 1024 * 1024;

/// `ProtocolV1.TYPE_*` 消息类型编号（`ProtocolV1.java:5-81`）。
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

/// `ProtoHandshake.Manufacturer` 厂商枚举值（`Handshake.java:97-104`）。
pub mod manufacturer {
    pub const XIAOMI: i32 = 0;
    pub const OTHER: i32 = 1;
}

/// `ProtoMouse.Action` 鼠标动作枚举值（`Mouse.java:57-80`）。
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

/// `MouseMessage` 按键保持状态位掩码（`MouseMessage.java`）。
pub mod mouse_state {
    pub const NONE: u32 = 0;
    pub const LEFT_HOLD: u32 = 1;
    pub const RIGHT_HOLD: u32 = 2;
}

/// `ProtoCommand.CommandType` 导航键枚举值（`Command.java:47-56`）。
pub mod command_type {
    pub const HOME: i32 = 0;
    pub const BACK: i32 = 1;
    pub const MENU: i32 = 2;
}

/// `ProtoScreenAction.Action` 屏幕动作枚举值（`Screen.java:227-260`）。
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

/// `duo.screen.CreateScreenReason` 建屏原因枚举值（`Screen.java:32`）。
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
    pub const IPHONE_CROSS_DEVICE_NOTIFICATION: i32 = 17;
    pub const IPHONE_PASS_THROUGH_SHARING: i32 = 18;
    pub const RECENT_TASK_LIST_QUICK_START: i32 = 19;
}

/// `ProtoScreenConfigurationChanged.Configuration` 配置事件枚举值（`Screen.java:1739-1772`）。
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

/// `duo.screen.ProtoHandshake` （字段来源：Handshake.java:31）。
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
    /// 妙享 HTTP 资源端口，0 表示未声明。字段为 uint32，使用前必须校验端口范围。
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
    /// 构造 PC/平板接收端握手，参考 p155t2/a.java:83–99 与 C0970b.java:62–81。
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

/// 线路消息 `duo.screen.ProtoMouse`，来源：`Mouse.java:26`。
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

/// 线路消息 `duo.screen.ProtoFinger.Coord`，来源：`Finger.java:30`。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct FingerCoord {
    #[prost(int32, tag = "1")]
    pub x: i32,
    #[prost(int32, tag = "2")]
    pub y: i32,
    #[prost(int32, tag = "3")]
    pub pointer_id: i32,
}

/// 线路消息 `duo.screen.ProtoFinger`，来源：`Finger.java:30`。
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

/// 线路消息 `duo.screen.ProtoKeyboard.KeyEvent`，来源：`Keyboard.java:28`。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct KeyboardKeyEvent {
    #[prost(uint32, tag = "1")]
    pub code: u32,
    #[prost(uint32, tag = "2")]
    pub meta_info: u32,
    #[prost(bool, tag = "3")]
    pub down: bool,
}

/// 线路消息 `duo.screen.ProtoKeyboard`，来源：`Keyboard.java:28`。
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

/// 线路消息 `duo.screen.ProtoCommand`，来源：`Command.java:26`。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ProtoCommand {
    #[prost(uint32, tag = "1")]
    pub screen_id: u32,
    #[prost(bool, tag = "2")]
    pub down: bool,
    #[prost(int32, tag = "3")]
    pub command_type: i32,
}

/// 线路消息 `duo.screen.ProtoScreenConfigurationChanged.Rect`，来源：`Screen.java:32`。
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

impl ScreenCornerRect {
    /// 是否包含任意非零圆角半径。
    pub fn is_non_zero(&self) -> bool {
        self.top_left > 0
            || self.top_right > 0
            || self.bottom_left > 0
            || self.bottom_right > 0
    }
}

/// 线路消息 `duo.screen.ProtoScreenConfigurationChanged`，来源：`Screen.java:32`。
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

/// 线路消息 `duo.screen.ProtoScreenAction`，来源：`Screen.java:32`。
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
    /// 请求手机开启主镜像屏幕（screenId = 0，OPEN_MIRROR_SCREEN = 4）。
    ///
    /// 对应 macOS LiveScreenViewController.openMirrorScrren（0x8c405c..0x8c4104）：
    /// 只填充 session_id（毫秒时间戳）和 OPEN_MIRROR_SCREEN（4）；
    /// 其余字段为 0 或 false。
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

    /// 请求手机在虚拟屏幕启动指定应用（OPEN_OUTBOUND_APP = 3）。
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

    /// 同步接收端显示参数（SYNC_SCREEN_INFO = 6）。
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

    /// 销毁镜像虚拟屏幕（DESTROY_SCREEN = 5）。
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

    /// 确认 PREPARE_CHECK 请求（PREPARE_RESULT = 12）。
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

/// 线路消息 `duo.screen.ProtoPhoneInfo`，来源：`DeviceInfo.java:27`, `type = 16`。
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

/// 线路消息 `duo.screen.ProtoSimpleEvent`，来源：`SimpleEvent.java:27`, `type = 18`。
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

/// 线路消息 `duo.screen.ProtoMirrorPort`，来源：`MirrorPort.java:26`, `type = 55`。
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

/// `duo.screen.AppInfo` 应用能力描述（对应 `HyperConnectSDK` 中 `ProtoRecentApps` 的 `AppInfo`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAppInfo {
    #[prost(string, tag = "1")]
    pub package_name: String,
    #[prost(bool, tag = "2")]
    pub sub_screen_enabled: bool,
    #[prost(int32, tag = "3")]
    pub phone_type: i32,
    #[prost(int32, tag = "4")]
    pub fold_screen_state: i32,
    #[prost(bool, tag = "5")]
    pub support_out_screen: bool,
}

/// 从 `duo.screen.ProtoRecentApps` 解析出的手机最近任务条目（对应 `HCRecentApps`）。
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

/// `duo.screen.ProtoRecentApps` 最近应用同步消息（`type = 72`，独立服务 `com.xiaomi.mirror:RecentApps`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoRecentApps {
    #[prost(message, optional, tag = "1")]
    pub data: Option<ProtoClipData>,
    /// `1` 为桌面端查询请求，`2` 为手机端最近任务响应。
    #[prost(int32, tag = "2")]
    pub action: i32,
    #[prost(message, repeated, tag = "3")]
    pub app_info: Vec<ProtoAppInfo>,
}

impl ProtoRecentApps {
    /// 构造请求手机最近任务列表的查询消息（`action = 1`）。
    pub fn request() -> Self {
        Self {
            data: None,
            action: RECENT_APPS_ACTION_REQUEST,
            app_info: Vec::new(),
        }
    }

    /// 是否为手机返回的最近应用响应（过滤 `action = 1` 入站查询，避免覆盖缓存）。
    pub fn is_response(&self) -> bool {
        self.action == RECENT_APPS_ACTION_RESPONSE
            || (self.action == 0 && (self.data.is_some() || !self.app_info.is_empty()))
    }

    /// 从响应消息中提取结构化 [`RecentAppEntry`] 列表。
    ///
    /// 对照官方 `HyperConnectSDK` `HCRecentApps` 解析规则：
    /// - `ProtoClipData.File.name`（tag 2）为 Android 包名；
    /// - `ProtoClipData.Data.content`（tag 2，要求 `format == 0` 文本项）为应用展示名称；
    /// - `ProtoClipData.File.icon_bytes`（tag 4）为手机回传的应用图标原始字节。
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
            let pkg = file_item.name.trim().to_string();
            if pkg.is_empty() {
                continue;
            }
            let raw_name = data_item.content.trim();
            let app_name = if raw_name.is_empty() {
                pkg.clone()
            } else {
                raw_name.to_string()
            };
            let info = info_map.get(pkg.as_str()).copied();
            out.push(RecentAppEntry {
                package_name: pkg,
                app_name,
                icon_name: file_item.url.clone(),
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
    pub fn query_transparent_share_packages(
        package_list: impl Into<String>,
        session_id: u64,
    ) -> Self {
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
    /// 支持定长密钥字节对及显式字符串字段；其他信令封装不作为媒体密钥使用。
    pub fn extract_mirror_call_key(&self) -> Option<super::MiPlayCallKey> {
        match self.media_auth_signal(false)? {
            super::media_auth::MediaAuthSignal::Direct(key) => Some(key),
            super::media_auth::MediaAuthSignal::PublicKey(_, _) => None,
        }
    }

    pub(super) fn media_auth_signal(&self, mac_display: bool) -> Option<super::media_auth::MediaAuthSignal> {
        if !matches!(self.event, 0 | 21 | 22 | 23) {
            return None;
        }
        let Some(proto_simple_event::Value::VStr(json_str)) = &self.value else {
            return None;
        };
        super::media_auth::MediaAuthSignal::parse_for_display(
            json_str, mac_display && self.event == 23 && self.session_id == 0,
        )
    }

    /// 返回投屏鉴权信令的脱敏结构，供诊断记录使用，绝不包含密钥内容。
    pub(super) fn media_auth_diagnostics(&self) -> Option<super::media_auth::MediaAuthDiagnostics> {
        if !matches!(self.event, 0 | 21 | 22 | 23) {
            return None;
        }
        match &self.value {
            Some(proto_simple_event::Value::VStr(json_str)) => {
                Some(super::media_auth::MediaAuthSignal::diagnostics(json_str))
            }
            Some(proto_simple_event::Value::VUint32(_)) => Some(super::media_auth::MediaAuthDiagnostics {
                value_kind: "uint32",
                parse_result: "non_string_value",
                ..Default::default()
            }),
            Some(proto_simple_event::Value::VUint64(_)) => Some(super::media_auth::MediaAuthDiagnostics {
                value_kind: "uint64",
                parse_result: "non_string_value",
                ..Default::default()
            }),
            Some(proto_simple_event::Value::VBool(_)) => Some(super::media_auth::MediaAuthDiagnostics {
                value_kind: "bool",
                parse_result: "non_string_value",
                ..Default::default()
            }),
            None => Some(super::media_auth::MediaAuthDiagnostics {
                value_kind: "missing",
                parse_result: "missing_value",
                ..Default::default()
            }),
        }
    }
}

/// 用于分配 `Duo_Screen_Trust` 会话号的单调序列。
static TRUST_SESSION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn next_trust_session_id() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(2, |duration| duration.as_millis() as u64);
    loop {
        let previous = TRUST_SESSION_SEQUENCE.load(AtomicOrdering::Relaxed);
        let candidate = now.max(previous.saturating_add(1)).max(2);
        if TRUST_SESSION_SEQUENCE
            .compare_exchange(
                previous,
                candidate,
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
            )
            .is_ok()
        {
            return candidate;
        }
    }
}

/// `duo.screen.StatusAction`（对应官方 `trust.proto` 中的 `Duo_Screen_StatusAction`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoStatusAction {
    #[prost(uint32, repeated, tag = "1")]
    pub auth_features: Vec<u32>,
    #[prost(uint32, repeated, tag = "2")]
    pub password_features: Vec<u32>,
    #[prost(int32, tag = "3")]
    pub event_mode: i32,
    #[prost(uint32, repeated, tag = "4")]
    pub auth_methods: Vec<u32>,
    #[prost(int32, tag = "5")]
    pub capabilities: i32,
}

/// 官方 `StatusEvent.auth.methods` 的认证方式与强度。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAuthMethod {
    #[prost(uint32, tag = "1")]
    pub method: u32,
    #[prost(uint32, tag = "2")]
    pub strength: u32,
}

/// 官方 `StatusEvent.auth` 状态载荷。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAuthStatus {
    #[prost(uint32, repeated, tag = "1")]
    pub features: Vec<u32>,
    #[prost(uint32, tag = "2")]
    pub support_version: u32,
    #[prost(int32, tag = "3")]
    pub compatibility: i32,
    #[prost(int32, tag = "4")]
    pub enable_status: i32,
    #[prost(int32, tag = "5")]
    pub bind_status: i32,
    #[prost(int32, tag = "6")]
    pub local_risk: i32,
    #[prost(int32, tag = "7")]
    pub remote_risk: i32,
    #[prost(message, repeated, tag = "8")]
    pub methods: Vec<ProtoAuthMethod>,
    #[prost(int32, tag = "9")]
    pub support_unbind: i32,
    #[prost(bool, tag = "10")]
    pub remote_finger_locked: bool,
}

/// 官方 `StatusEvent.password` 状态载荷。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoPasswordStatus {
    #[prost(uint32, repeated, tag = "1")]
    pub features: Vec<u32>,
    #[prost(uint32, tag = "2")]
    pub support_version: u32,
    #[prost(int32, tag = "3")]
    pub compatibility: i32,
    #[prost(int32, tag = "4")]
    pub method: i32,
    #[prost(uint32, tag = "5")]
    pub length: u32,
}

/// 官方 `Duo_Screen_StatusEvent` 状态响应。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoStatusEvent {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(int32, tag = "2")]
    pub local_keyguard_status: i32,
    #[prost(int32, tag = "3")]
    pub remote_keyguard_status: i32,
    #[prost(message, optional, tag = "4")]
    pub auth: Option<ProtoAuthStatus>,
    #[prost(message, optional, tag = "5")]
    pub password: Option<ProtoPasswordStatus>,
}

/// 官方 `Duo_Screen_BindAction` 请求，用于建立或恢复跨端解锁信任关系。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoBindAction {
    #[prost(bool, tag = "1")]
    pub unbind: bool,
    #[prost(bool, tag = "2")]
    pub cancel: bool,
    #[prost(uint32, tag = "3")]
    pub feature: u32,
    #[prost(int32, tag = "4")]
    pub reason: i32,
    #[prost(bool, tag = "5")]
    pub unlock_ui: bool,
    #[prost(bool, tag = "6")]
    pub not_check_setting: bool,
}

/// 官方 `Duo_Screen_BindEvent` 结果事件。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoBindEvent {
    #[prost(bool, tag = "1")]
    pub unbind: bool,
    #[prost(int32, tag = "2")]
    pub code: i32,
    #[prost(uint32, tag = "3")]
    pub feature: u32,
}

/// 官方 `Duo_Screen_AuthAction` 请求，用于显式发起跨端解锁认证。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAuthAction {
    #[prost(uint32, tag = "1")]
    pub feature: u32,
    #[prost(bool, tag = "2")]
    pub cancel: bool,
    #[prost(int32, tag = "3")]
    pub method: i32,
    #[prost(uint32, tag = "4")]
    pub min_strength: u32,
    #[prost(bool, tag = "5")]
    pub unlock_ui: bool,
    #[prost(string, tag = "6")]
    pub extras: String,
    #[prost(bool, tag = "7")]
    pub not_check_setting: bool,
}

/// 官方 `Duo_Screen_AuthEvent` 结果事件。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoAuthEvent {
    #[prost(uint32, tag = "1")]
    pub feature: u32,
    #[prost(int32, tag = "2")]
    pub code: i32,
}

/// 官方 `Duo_Screen_VerifyAction` 请求。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoVerifyAction {
    #[prost(uint32, tag = "1")]
    pub feature: u32,
    #[prost(bool, tag = "2")]
    pub cancel: bool,
    #[prost(bool, tag = "3")]
    pub unlock_ui: bool,
    #[prost(int32, tag = "4")]
    pub risk: i32,
    #[prost(bool, tag = "5")]
    pub not_check_setting: bool,
}

/// 官方 `Duo_Screen_VerifyEvent` 结果事件。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoVerifyEvent {
    #[prost(uint32, tag = "1")]
    pub feature: u32,
    #[prost(int32, tag = "2")]
    pub code: i32,
}

/// `duo.screen.Trust` 信任与鉴权状态消息（对应官方 `trust.proto`，`type = 68`）。
#[derive(Clone, PartialEq, Eq, Message, Serialize, Deserialize)]
pub struct ProtoTrust {
    #[prost(uint32, tag = "1")]
    pub message_type: u32,
    #[prost(uint64, tag = "2")]
    pub session_id: u64,
    #[prost(message, optional, tag = "3")]
    pub status_action: Option<ProtoStatusAction>,
    #[prost(message, optional, tag = "4")]
    pub status_event: Option<ProtoStatusEvent>,
    #[prost(message, optional, tag = "5")]
    pub bind_action: Option<ProtoBindAction>,
    #[prost(message, optional, tag = "6")]
    pub bind_event: Option<ProtoBindEvent>,
    #[prost(message, optional, tag = "7")]
    pub auth_action: Option<ProtoAuthAction>,
    #[prost(message, optional, tag = "8")]
    pub auth_event: Option<ProtoAuthEvent>,
    #[prost(message, optional, tag = "9")]
    pub verify_action: Option<ProtoVerifyAction>,
    #[prost(message, optional, tag = "10")]
    pub verify_event: Option<ProtoVerifyEvent>,
}

impl ProtoTrust {
    /// 构造官方 `queryPhoneAuthStatus` 发送的信任鉴权状态查询请求。
    pub fn query_phone_auth_status() -> Self {
        Self::query_phone_auth_status_with_session(next_trust_session_id())
    }

    /// 使用指定会话号构造官方状态查询，便于测试和需要固定会话号的调用方复用。
    pub fn query_phone_auth_status_with_session(session_id: u64) -> Self {
        Self {
            message_type: 0,
            session_id: session_id.max(2),
            status_action: Some(ProtoStatusAction {
                auth_features: vec![1],
                password_features: Vec::new(),
                event_mode: 0,
                // 官方状态查询不指定认证方式，手机端据本地设置返回可用方法。
                auth_methods: Vec::new(),
                capabilities: 0,
            }),
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造显式解锁入口使用的状态查询。该查询只会在用户点击解锁按钮后发送，
    /// 与普通投屏的被动状态读取分开，避免投屏建链触发手机认证界面。
    pub fn query_phone_unlock_status() -> Self {
        Self::query_phone_unlock_status_with_session(next_trust_session_id())
    }

    /// 使用指定会话号构造显式解锁状态查询，便于协议回归测试。
    pub fn query_phone_unlock_status_with_session(session_id: u64) -> Self {
        Self {
            message_type: 0,
            session_id: session_id.max(2),
            status_action: Some(ProtoStatusAction {
                auth_features: vec![1],
                password_features: Vec::new(),
                event_mode: 1,
                // 官方状态查询不指定认证方式，手机端据本地设置返回可用方法。
                auth_methods: Vec::new(),
                capabilities: 1,
            }),
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造官方收到 `StatusEvent.auth.features` 后发送的验证动作。
    pub fn verify_auth_status(risk: i32) -> Self {
        Self::verify_auth_status_with_session(next_trust_session_id(), risk)
    }

    /// 使用指定会话号构造验证动作，便于测试官方字段编码。
    pub fn verify_auth_status_with_session(session_id: u64, risk: i32) -> Self {
        Self {
            message_type: 6,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: Some(ProtoVerifyAction {
                feature: 1,
                cancel: false,
                unlock_ui: true,
                risk,
                not_check_setting: true,
            }),
            verify_event: None,
        }
    }

    /// 构造显式跨端解锁认证请求。`method = 4` 表示密码，`method = 5` 表示指纹优先。
    pub fn auth_unlock(
        method: i32,
        min_strength: u32,
        unlock_ui: bool,
        extras: impl Into<String>,
        not_check_setting: bool,
    ) -> Self {
        Self::auth_unlock_with_session(
            next_trust_session_id(),
            method,
            min_strength,
            unlock_ui,
            extras,
            not_check_setting,
        )
    }

    /// 使用指定会话号构造显式跨端解锁认证请求。
    pub fn auth_unlock_with_session(
        session_id: u64,
        method: i32,
        min_strength: u32,
        unlock_ui: bool,
        extras: impl Into<String>,
        not_check_setting: bool,
    ) -> Self {
        Self {
            message_type: 4,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: Some(ProtoAuthAction {
                feature: 1,
                cancel: false,
                method,
                min_strength,
                unlock_ui,
                extras: extras.into(),
                not_check_setting,
            }),
            auth_event: None,
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造取消当前跨端解锁认证的请求。
    pub fn cancel_auth_unlock(session_id: u64, method: i32) -> Self {
        Self {
            message_type: 4,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: Some(ProtoAuthAction {
                feature: 1,
                cancel: true,
                method,
                min_strength: 0,
                unlock_ui: false,
                extras: String::new(),
                not_check_setting: false,
            }),
            auth_event: None,
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造跨端解锁认证结果事件，通常由手机端回传。
    pub fn auth_event_with_session(session_id: u64, feature: u32, code: i32) -> Self {
        Self {
            message_type: 5,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: Some(ProtoAuthEvent { feature, code }),
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造取消当前跨端解锁验证的请求。
    pub fn cancel_verify_unlock(session_id: u64) -> Self {
        Self {
            message_type: 6,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: Some(ProtoVerifyAction {
                feature: 1,
                cancel: true,
                unlock_ui: false,
                risk: 0,
                not_check_setting: false,
            }),
            verify_event: None,
        }
    }

    /// 构造建立跨端解锁信任关系的请求。
    pub fn bind_unlock(reason: i32, unlock_ui: bool, not_check_setting: bool) -> Self {
        Self::bind_unlock_with_session(
            next_trust_session_id(),
            reason,
            unlock_ui,
            not_check_setting,
        )
    }

    /// 构造取消当前跨端解锁绑定的请求。
    pub fn cancel_bind_unlock(session_id: u64) -> Self {
        Self {
            message_type: 2,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: Some(ProtoBindAction {
                unbind: false,
                cancel: true,
                feature: 1,
                reason: 0,
                unlock_ui: false,
                not_check_setting: false,
            }),
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造建立跨端解锁信任关系的请求。
    pub fn bind_unlock_with_session(
        session_id: u64,
        reason: i32,
        unlock_ui: bool,
        not_check_setting: bool,
    ) -> Self {
        Self {
            message_type: 2,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: Some(ProtoBindAction {
                unbind: false,
                cancel: false,
                feature: 1,
                reason,
                unlock_ui,
                not_check_setting,
            }),
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        }
    }

    /// 构造跨端解锁信任关系的结果事件，通常由手机端回传。
    pub fn bind_event_with_session(session_id: u64, feature: u32, code: i32, unbind: bool) -> Self {
        Self {
            message_type: 3,
            session_id: session_id.max(2),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: Some(ProtoBindEvent {
                unbind,
                code,
                feature,
            }),
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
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
    /// `DeviceStatusManager` 设备类型属性编号（`value_type = 1`）。
    pub const VALUE_TYPE_DEVICE_TYPE: i32 = 1;
    /// `DeviceStatusManager` 息屏/亮屏状态属性编号（`value_type = 2`）。
    pub const VALUE_TYPE_SCREEN_LOCK: i32 = 2;
    /// `DeviceStatusManager` 锁屏（Keyguard）状态属性编号（`value_type = 6`，`VBool(true)` 表示当前处于锁屏态）。
    pub const VALUE_TYPE_KEYGUARD_LOCK: i32 = 6;

    /// 构造 `LiveScreenViewController.onCreate` 回发的桌面端设备类型通知（Mac/PC 为 `device_type = 2`）。
    pub fn device_type(device_type: u32) -> Self {
        Self {
            value_type: Self::VALUE_TYPE_DEVICE_TYPE,
            screen_id: 0,
            value: Some(proto_simple_event::Value::VUint32(device_type)),
            ack: false,
            is_sub_screen: false,
        }
    }

    /// 若该消息携带手机锁屏（Keyguard）状态（`value_type = 6`），返回当前是否锁屏。
    pub fn keyguard_locked(&self) -> Option<bool> {
        if self.value_type != Self::VALUE_TYPE_KEYGUARD_LOCK {
            return None;
        }
        match self.value {
            Some(proto_simple_event::Value::VBool(locked)) => Some(locked),
            _ => None,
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
