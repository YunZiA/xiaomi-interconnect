//! Xiaomi HyperOS Bluetooth protocol constants and UUIDs.
//!
//! Extracted from reverse engineering `com.xiaomi.mi_connect_service` (v5.1)
//! and `com.milink.service` (v17.2).

use uuid::Uuid;

/// Xiaomi Interconnect Service 16-bit UUID (`0xFDAA` allocated by Bluetooth SIG to Xiaomi Inc.)
pub const XIAOMI_BLE_SERVICE_UUID: Uuid = Uuid::from_u128(0x0000fdaa_0000_1000_8000_00805f9b34fb);

/// 16-bit short service UUID as integer (0xFDAA)
pub const XIAOMI_BLE_SERVICE_UUID_16: u16 = 0xFDAA;

/// Xiaomi Interconnect BLE 5.0 Advertisement Service 16-bit UUID (`0xFCC0`).
/// Used by HyperOS `BleAdvertising` and `BleScan` for primary MessageCenter discovery & notifications.
pub const XIAOMI_BLE_SERVICE_UUID_FCC0: Uuid =
    Uuid::from_u128(0x0000fcc0_0000_1000_8000_00805f9b34fb);

/// 16-bit short service UUID as integer (0xFCC0)
pub const XIAOMI_BLE_SERVICE_UUID_FCC0_16: u16 = 0xFCC0;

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

/// Classic Bluetooth RFCOMM Service UUID used by `BluetoothRfcommServerStubImpl`
pub const XIAOMI_RFCOMM_UUID: Uuid = Uuid::from_u128(0x98b97136_36a2_11ea_8467_484d7e99a198);

/// Maximum payload size that can be inlined into a single Topic Message without
/// advancing to a dedicated channel (20 KiB).
pub const CLIPBOARD_INLINE_MAX_BYTES: usize = 20 * 1024;

/// Maximum payload length for GATT characteristic buffer (65023 bytes).
pub const GATT_CHAR_MAX_PAYLOAD_LEN: usize = 65023;

/// Connect Medium Types defined in HyperOS `ConnectMediumType`
pub mod medium_type {
    pub const NONE: u32 = 0;
    pub const BLUETOOTH: u32 = 1;
    pub const BLE: u32 = 2;
    pub const P2P: u32 = 32;
    pub const WLAN: u32 = 128;
    pub const WIFI_AWARE: u32 = 4096;
    pub const REMOTE: u32 = 262144;
}

/// Xiaomi NetBus `MediumType` bitmask values (all 24 discovered in
/// `com/xiaomi/continuity/netbus/MediumType.java`).
pub mod netbus_medium {
    pub const NONE: u32 = 0;
    pub const BLUETOOTH: u32 = 1;
    pub const BLE: u32 = 2;
    pub const MDNS: u32 = 4;
    pub const NFC: u32 = 8;
    pub const UWB: u32 = 16;
    pub const WIFI_P2P: u32 = 32;
    pub const WIFI_HOTSPOT: u32 = 64;
    pub const WIFI_LAN: u32 = 128;
    pub const WIFI_LAN_ALT1: u32 = 256;
    pub const WIFI_LAN_ALT2: u32 = 512;
    pub const ULTRA_SOUND: u32 = 1024;
    pub const OUT_OF_BAND: u32 = 2048;
    pub const WIFI_AWARE: u32 = 4096;
    pub const ETHERNET: u32 = 8192;
    pub const WLAN_ON_P2P: u32 = 16384;
    pub const HOTSPOT2: u32 = 32768;
    pub const WIFI_RESTRICT: u32 = 65536;
    pub const BLE_APPLE: u32 = 131072;
    pub const REMOTE: u32 = 262144;
    pub const CELLULAR: u32 = 524288;
    pub const WLAN_ON_WIFI_AWARE: u32 = 1048576;
    pub const USB: u32 = 2097152;
    pub const CLOUD: u32 = 4194304;
    pub const BLE_CHANNEL_SOUNDING: u32 = 8388608;
    pub const ALL_MEDIUM_TYPES: u32 = 16777215;

    /// Mediums implemented on this peer today: BLE GATT, mDNS discovery and
    /// the WLAN/ethernet KCP/TCP route.
    pub const IMPLEMENTED: u32 =
        BLE | MDNS | WIFI_LAN | WIFI_LAN_ALT1 | WIFI_LAN_ALT2 | ETHERNET;
}
