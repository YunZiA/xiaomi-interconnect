//! NetBus device identity models and type/trust tables.
//!
//! Mirrors `com.xiaomi.continuity.netbus.{DeviceInfo, DeviceInfoV2, DeviceTypeV2,
//! DeviceGroupType, TrustLevel, TrustMode, PrivacySecurity}` and
//! `com.xiaomi.continuity.messagecenter.TrustedTypes` /
//! `networking.TrustedDeviceInfo` trusted-type bits.

use prost::Message;

/// `com.xiaomi.continuity.netbus.DeviceInfo`.
///
/// Parcel order in Java is `deviceType, deviceName, deviceId, uidHash, groupId,
/// noGroupId, discMediumTypes, connMediumTypes, isCutOff`; capabilities are
/// runtime-only extensions appended for our prost wire model.
#[derive(Clone, PartialEq, Message)]
pub struct DeviceInfo {
    #[prost(int32, tag = "1")]
    pub device_type: i32,
    #[prost(string, tag = "2")]
    pub device_name: String,
    #[prost(string, tag = "3")]
    pub device_id: String,
    #[prost(string, tag = "4")]
    pub uid_hash: String,
    #[prost(int32, tag = "5")]
    pub group_id: i32,
    #[prost(int64, tag = "6")]
    pub no_group_id: i64,
    /// `mDiscMediumTypes` — `netbus_medium` bitmask usable for discovery.
    #[prost(int32, tag = "7")]
    pub disc_medium_types: i32,
    /// `mConnMediumTypes` — `netbus_medium` bitmask usable for connections.
    #[prost(int32, tag = "8")]
    pub conn_medium_types: i32,
    /// `mIsCutOff` — peer connectivity currently degraded/severed.
    #[prost(bool, tag = "9")]
    pub is_cut_off: bool,
    #[prost(int32, tag = "10")]
    pub capability: i32,
    #[prost(int32, tag = "11")]
    pub capability_v2: i32,
    #[prost(int64, tag = "12")]
    pub capability_v3: i64,
}

/// `com.xiaomi.continuity.netbus.DeviceInfoV2` (localVer = 4).
#[derive(Clone, PartialEq, Message)]
pub struct DeviceInfoV2 {
    #[prost(message, optional, tag = "1")]
    pub device_info: Option<DeviceInfo>,
    /// `mBleSwitch` — `device_env_states` value.
    #[prost(int32, tag = "2")]
    pub ble_switch: i32,
    /// `mWifiSwitch` — `device_env_states` value.
    #[prost(int32, tag = "3")]
    pub wifi_switch: i32,
    /// `mScreenState` — `screen_state` value.
    #[prost(int32, tag = "4")]
    pub screen_state: i32,
    /// `mLyraSwitch` — Lyra subsystem enabled flag.
    #[prost(int32, tag = "5")]
    pub lyra_switch: i32,
    /// `mWifiConnectStatus` — WLAN association state.
    #[prost(int32, tag = "6")]
    pub wifi_connect_status: i32,
}

/// `com.xiaomi.continuity.netbus.DeviceTypeV2` — full device type table.
pub mod device_type_v2 {
    pub const NONE: i32 = 0;
    pub const PHONE: i32 = 1;
    pub const PAD: i32 = 2;
    pub const TV: i32 = 3;
    pub const PC: i32 = 4;
    pub const SOUND: i32 = 5;
    pub const VELA_WEAR: i32 = 6;
    pub const VELA_SOUND: i32 = 7;
    pub const MI_AUTOMOTIVE: i32 = 8;
    pub const ROUTER: i32 = 9;
    pub const CAMERA: i32 = 10;
    pub const IPHONE: i32 = 11;
    pub const IPAD: i32 = 12;
    pub const IMAC: i32 = 13;
    pub const MACBOOK: i32 = 14;
    pub const MAC_STUDIO: i32 = 15;
    pub const MAC_MINI: i32 = 16;
    pub const MAC_PRO: i32 = 17;
    pub const GLASSES: i32 = 18;
    pub const WATCH: i32 = 19;
    pub const NAS: i32 = 20;
    pub const OTHER_PC: i32 = 21;

    /// MIWEAR subspace: `0x010000xx` (group bit + device index).
    pub const MIWEAR_APPLE_WATCH: i32 = 0x0100_0000;
    pub const MIWEAR_BLE_BAND: i32 = 0x0100_0001;
    pub const MIWEAR_BLE_WATCH: i32 = 0x0100_0002;
    pub const MIWEAR_DUAL_BAND: i32 = 0x0100_0003;
    pub const MIWEAR_DUAL_WATCH: i32 = 0x0100_0004;
    pub const MIWEAR_GLASSES: i32 = 0x0100_0100;
}

/// `com.xiaomi.continuity.netbus.DeviceGroupType` — group id packed in bits
/// 24..31 of a combined type (`(group << 24) | (type & ALL_MEDIUM_TYPES)`).
pub mod device_group_type {
    pub const NONE: i32 = 0;
    pub const CORE: i32 = 0;
    pub const MIWEAR: i32 = 1;
    pub const MASK: i32 = -16777216; // 0xFF000000
    pub const OFFSET: u32 = 24;

    /// `DeviceGroupType.addDeviceGroupType`.
    pub fn add(group: i32, device_type: i32) -> i32 {
        (group << OFFSET) | (device_type & crate::bluetooth::constants::netbus_medium::ALL_MEDIUM_TYPES as i32)
    }

    /// `DeviceGroupType.getDeviceGroupType`.
    pub fn get(combined: i32) -> i32 {
        (combined & MASK) >> OFFSET
    }

    /// `DeviceGroupType.removeDeviceGroupType`.
    pub fn remove(combined: i32) -> i32 {
        combined & crate::bluetooth::constants::netbus_medium::ALL_MEDIUM_TYPES as i32
    }
}

/// Trusted-type bits — union of `messagecenter.TrustedTypes` and
/// `networking.TrustedDeviceInfo.TRUSTED_TYPES_*`.
pub mod trusted_types {
    /// Same Mi account on both sides (`TrustedTypes.SAME_ACCOUNT_TYPE`).
    pub const SAME_ACCOUNT: i32 = 1;
    /// Different accounts but explicitly trusted (`TrustedTypes.UN_SAME_ACCOUNT_TYPE`),
    /// which the networking layer also uses as `TRUSTED_TYPES_P2P_GROUP`.
    pub const UN_SAME_ACCOUNT: i32 = 2;
    /// `TrustedDeviceInfo.TRUSTED_TYPES_P2P_GROUP` (same numeric slot as
    /// `UN_SAME_ACCOUNT_TYPE`; P2P group members are trusted peers).
    pub const P2P_GROUP: i32 = 2;
    /// `TrustedDeviceInfo.TRUSTED_TYPES_SHARED_ACCOUNT`.
    pub const SHARED_ACCOUNT: i32 = 8;
}

/// `com.xiaomi.continuity.netbus.TrustLevel` values.
pub mod trust_level {
    pub const UNKNOWN: i32 = 0;
    pub const SAME_ACCOUNT: i32 = 0x10;
    pub const TRUST_GROUP: i32 = 0x20;
    pub const EVERY_ONE: i32 = 0x30;
    pub const RAW: i32 = 0x40;
}

/// `com.xiaomi.continuity.netbus.TrustMode` — verification UX mode.
pub mod trust_mode {
    pub const DEFAULT: i32 = 0;
    pub const NUMERIC_COMPARISON: i32 = 1;
}

/// `com.xiaomi.continuity.netbus.PrivacySecurity` — report privacy-sensitive
/// fields (IP/MAC) in plaintext or redact them.
pub mod privacy_security {
    pub const REPORT: i32 = 0;
    pub const CLEAR: i32 = 1;
    pub const NOT_REPORT: i32 = 2;
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn device_info_roundtrip() {
        let info = DeviceInfo {
            device_type: device_type_v2::PHONE,
            device_name: "Xiaomi 17".into(),
            device_id: "dev-1".into(),
            uid_hash: "a86e".into(),
            group_id: 0,
            no_group_id: 4242,
            disc_medium_types: 0x80 | 0x02,
            conn_medium_types: 0x80,
            is_cut_off: false,
            capability: 7,
            capability_v2: 9,
            capability_v3: 11,
        };
        let buf = info.encode_to_vec();
        assert_eq!(info, DeviceInfo::decode(&buf[..]).unwrap());
    }

    #[test]
    fn device_info_v2_roundtrip() {
        let v2 = DeviceInfoV2 {
            device_info: Some(DeviceInfo {
                device_id: "d".into(),
                ..Default::default()
            }),
            ble_switch: 1,
            wifi_switch: 1,
            screen_state: 3,
            lyra_switch: 1,
            wifi_connect_status: 2,
        };
        let buf = v2.encode_to_vec();
        assert_eq!(v2, DeviceInfoV2::decode(&buf[..]).unwrap());
    }

    #[test]
    fn miwear_constants_use_0x0100_namespace() {
        assert_eq!(device_type_v2::MIWEAR_BLE_WATCH, 0x0100_0002);
        assert_eq!(device_type_v2::GLASSES, 18);
        assert_eq!(device_type_v2::NAS, 20);
    }

    #[test]
    fn group_type_packing() {
        let combined = device_group_type::add(device_group_type::MIWEAR, device_type_v2::WATCH);
        assert_eq!(device_group_type::get(combined), device_group_type::MIWEAR);
        assert_eq!(device_group_type::remove(combined), device_type_v2::WATCH);
    }
}
