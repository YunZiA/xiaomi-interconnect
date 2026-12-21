//! Xiaomi HyperOS Bluetooth protocol constants and UUIDs.
//!
//! Extracted from reverse engineering `com.xiaomi.mi_connect_service` (v5.1)
//! and `com.milink.service` (v17.2).

use uuid::Uuid;

/// Xiaomi Interconnect Service 16-bit UUID (`0xFDAA` allocated by Bluetooth SIG to Xiaomi Inc.)
pub const XIAOMI_BLE_SERVICE_UUID: Uuid = Uuid::from_u128(0x0000fdaa_0000_1000_8000_00805f9b34fb);

/// Xiaomi Interconnect BLE 5.0 Advertisement Service 16-bit UUID (`0xFCC0`).
/// Used by HyperOS `BleAdvertising` and `BleScan` for primary MessageCenter discovery & notifications.
pub const XIAOMI_BLE_SERVICE_UUID_FCC0: Uuid =
    Uuid::from_u128(0x0000fcc0_0000_1000_8000_00805f9b34fb);

/// MiShare (互传联盟 / Peer-to-Peer Transfer Alliance) 128-bit Service UUID
pub const MISHARE_BLE_SERVICE_UUID: Uuid =
    Uuid::from_u128(0x00003331_0000_1000_8000_008123456789);

/// MiShare GATT Service UUID (0x9955)
pub const MISHARE_GATT_SERVICE_UUID: Uuid =
    Uuid::from_u128(0x00009955_0000_1000_8000_00805f9b34fb);

/// MiShare GATT Characteristic UUID for Device Status Read (0x9954)
pub const MISHARE_GATT_CHAR_STATUS_UUID: Uuid =
    Uuid::from_u128(0x00009954_0000_1000_8000_00805f9b34fb);

/// MiShare GATT Characteristic UUID for P2P Info Write (0x9953)
pub const MISHARE_GATT_CHAR_P2P_UUID: Uuid =
    Uuid::from_u128(0x00009953_0000_1000_8000_00805f9b34fb);
/// Bluetooth SIG Manufacturer Company Identifier for Xiaomi Inc.
/// Continuity BLE GATT Primary Characteristic UUID for 0xFCC0 (Write / Write without response).
pub const GATT_CHAR_FCC0_WRITE_UUID: Uuid = Uuid::from_u128(0x00000001_09da_4bed_9652_f507366fcfc5);

/// Continuity BLE GATT Notify Characteristic UUID for 0xFCC0 (Server notification callback).
pub const GATT_CHAR_FCC0_NOTIFY_UUID: Uuid =
    Uuid::from_u128(0x00000002_09da_4bed_9652_f507366fcfc5);
pub const XIAOMI_MANUFACTURER_ID: u16 = 0x038F;

/// Continuity BLE GATT Primary Characteristic UUID (Write / Write without response).
/// Used by client to submit requests and payloads to server.
pub const GATT_CHAR_PRIMARY_UUID: Uuid = Uuid::from_u128(0x00000007_09da_4bed_9652_f507366fcfc5);

/// Continuity BLE GATT Notify Characteristic UUID (Server notification callback).
/// Used by server to push notifications and stream responses to client.
pub const GATT_CHAR_NOTIFY_UUID: Uuid = Uuid::from_u128(0x00000009_09da_4bed_9652_f507366fcfc5);

/// Connect Medium Types defined in HyperOS `ConnectMediumType`
pub mod medium_type {
    pub const BLE: u32 = 2;
#[cfg(target_os = "linux")]
    pub const P2P: u32 = 32;
#[cfg(target_os = "linux")]
    pub const WLAN: u32 = 128;
}

/// Xiaomi NetBus `MediumType` bitmask values (all 24 discovered in
/// `com/xiaomi/continuity/netbus/MediumType.java`).
pub mod netbus_medium {
    pub const BLE: u32 = 2;
    pub const MDNS: u32 = 4;
    pub const WIFI_P2P: u32 = 32;
    pub const WIFI_HOTSPOT: u32 = 64;
    pub const WIFI_LAN: u32 = 128;
    pub const WIFI_LAN_ALT1: u32 = 256;
    pub const WIFI_LAN_ALT2: u32 = 512;
    pub const ETHERNET: u32 = 8192;
    pub const REMOTE: u32 = 262144;
    pub const CELLULAR: u32 = 524288;
    pub const USB: u32 = 2097152;

    /// Mediums implemented on this peer today: BLE GATT, mDNS discovery and
    /// the WLAN/ethernet KCP/TCP route.
    pub const IMPLEMENTED: u32 =
        BLE | MDNS | WIFI_LAN | WIFI_LAN_ALT1 | WIFI_LAN_ALT2 | ETHERNET;
}
