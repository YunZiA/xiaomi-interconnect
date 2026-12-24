//! 小米互联线路使用的蓝牙服务 UUID 与介质位图，不属于硬件驱动契约。
//!
//! 线路字段来自 `com.xiaomi.mi_connect_service` v5.1 和 `com.milink.service` v17.2；
//! 介质编号本身与本机硬件可用性无关。

use uuid::Uuid;

/// 旧版互联服务（蓝牙 SIG 分配给小米的 0xFDAA）。
pub const XIAOMI_BLE_SERVICE_UUID: Uuid = Uuid::from_u128(0x0000fdaa_0000_1000_8000_00805f9b34fb);
/// HyperOS 扩展广播及 GATT 主服务（0xFCC0）。
pub const XIAOMI_BLE_SERVICE_UUID_FCC0: Uuid =
    Uuid::from_u128(0x0000fcc0_0000_1000_8000_00805f9b34fb);
/// HyperOS 待机/息屏态持续发送的紧凑型发现广播服务（0xFC66），承载规范 4 字节短 ID 与账号哈希。
pub const XIAOMI_BLE_SERVICE_UUID_FC66: Uuid =
    Uuid::from_u128(0x0000fc66_0000_1000_8000_00805f9b34fb);
/// 0xFCC0 服务主写特征 UUID。
pub const GATT_CHAR_FCC0_WRITE_UUID: Uuid = Uuid::from_u128(0x00000001_09da_4bed_9652_f507366fcfc5);
/// 0xFCC0 服务通知特征 UUID。
pub const GATT_CHAR_FCC0_NOTIFY_UUID: Uuid = Uuid::from_u128(0x00000002_09da_4bed_9652_f507366fcfc5);
/// 0xFDAA 服务主写特征 UUID。
pub const GATT_CHAR_PRIMARY_UUID: Uuid = Uuid::from_u128(0x00000007_09da_4bed_9652_f507366fcfc5);
/// 0xFDAA 服务通知特征 UUID。
pub const GATT_CHAR_NOTIFY_UUID: Uuid = Uuid::from_u128(0x00000009_09da_4bed_9652_f507366fcfc5);
/// 蓝牙 SIG 分配给小米的厂商编号。
pub const XIAOMI_MANUFACTURER_ID: u16 = 0x038F;

/// HyperOS `ConnectMediumType` 线路编号。
pub mod medium_type {
    pub const BLE: u32 = 2;
}

/// NetBus `MediumType` 位图，来自 `com/xiaomi/continuity/netbus/MediumType.java`。
pub mod netbus_medium {
    pub const BLE: u32 = 2;
    pub const MDNS: u32 = 4;
    pub const WIFI_P2P: u32 = 32;
    pub const WIFI_HOTSPOT: u32 = 64;
    pub const WIFI_LAN: u32 = 128;
    pub const WIFI_LAN_ALT1: u32 = 256;
    pub const WIFI_LAN_ALT2: u32 = 512;
    pub const ETHERNET: u32 = 8192;
    /// Wi-Fi Direct 建组后的 P2P 局域网介质（小米原生 `MediumType`: `"wlan on P2P"`，`0x4000`）。
    pub const WLAN_ON_P2P: u32 = 16384;
    pub const REMOTE: u32 = 262144;
    pub const CELLULAR: u32 = 524288;
    pub const USB: u32 = 2097152;

    /// 当前协议支持的基础介质位图；运行时仍须按注入驱动的能力降级。
    pub const IMPLEMENTED: u32 =
        BLE | MDNS | WIFI_LAN | WIFI_LAN_ALT1 | WIFI_LAN_ALT2 | ETHERNET;
}
