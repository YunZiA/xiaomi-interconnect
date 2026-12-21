//! NetBus discovery / advertising option types.
//!
//! Mirrors `com.xiaomi.continuity.netbus.{DiscoveryOptions, AdvertisingOptions,
//! StartDiscoveryOptions(V2), StartAdvertisingOptions(V2), HeartbeatMode,
//! ScreenState, DeviceEnvStates, RuntimeStateMask, ChannelTransMode,
//! DeviceQosInfo}` and `com.xiaomi.continuity.channel.{TunnelInfo, ChannelInfoV2,
//! ConfirmInfoV2}`.

use prost::Message;

// ---------------------------------------------------------------------------
// DiscoveryOptions
// ---------------------------------------------------------------------------

/// `DiscoveryOptions.DiscoveryAutoScanPeriod` — background rescan cadence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum DiscoveryAutoScanPeriod {
    #[default]
    None = 0,
    Low = 1,
    Medium = 2,
    High = 3,
}

/// `DiscoveryOptions.DiscoveryDataType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum DiscoveryDataType {
    #[default]
    None = 0,
    Normal = 1,
    Command = 2,
}

/// `DiscoveryOptions.DiscoveryExtFlag` bitmask.
pub mod discovery_ext_flag {
    pub const NONE: i32 = 0;
    pub const BLE_FILTER: i32 = 2;
}

/// `DiscoveryOptions.DiscoveryFrequency`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum DiscoveryFrequency {
    #[default]
    None = 0,
    Background = 1,
    Low = 2,
    Medium = 3,
    High = 4,
}

/// `DiscoveryOptions.DiscoveryRangeStrategy`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum DiscoveryRangeStrategy {
    #[default]
    None = 0,
    Notification = 1,
    Passive = 2,
}

/// `com.xiaomi.continuity.netbus.StartDiscoveryOptions`.
#[derive(Clone, Debug, Default)]
pub struct StartDiscoveryOptions {
    pub medium_type: i32,
    pub data_type: DiscoveryDataType,
    pub frequency: DiscoveryFrequency,
    pub realtime_discovery: bool,
    pub same_account: bool,
    pub same_group: bool,
    pub same_no_group: bool,
}

/// `com.xiaomi.continuity.netbus.StartDiscoveryOptionsV2`.
#[derive(Clone, Debug, Default)]
pub struct StartDiscoveryOptionsV2 {
    pub medium_type: i32,
    pub data_type: DiscoveryDataType,
    pub disc_auto_scan_period: DiscoveryAutoScanPeriod,
    pub disc_ext_flag: i32,
    pub frequency: DiscoveryFrequency,
    pub is_static: bool,
    pub privacy_security: i32,
    pub range_gear_type: i32,
    pub range_strategy: DiscoveryRangeStrategy,
    pub realtime_discovery: bool,
    pub same_account: bool,
    pub same_group: bool,
    pub same_no_group: bool,
    pub wait_for_env_satisfied: bool,
    pub work_when_screen_off: bool,
}

// ---------------------------------------------------------------------------
// AdvertisingOptions
// ---------------------------------------------------------------------------

/// `AdvertisingOptions.AdvertisingDataType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum AdvertisingDataType {
    #[default]
    None = 0,
    Normal = 1,
    Command = 2,
}

/// `AdvertisingOptions.AdvertisingExtFlag` bitmask.
pub mod advertising_ext_flag {
    pub const NONE: i32 = 0;
    pub const NFC_RCV: i32 = 1;
    pub const NFC_SEND: i32 = 2;
    pub const NFC_APPLE: i32 = 4;
    pub const NFC_MI: i32 = 8;
    pub const BLE_FILTER: i32 = 16;
    pub const WIFI_AWARE_SAME_ACCOUNT_TRIGGER: i32 = 32;
    pub const WIFI_AWARE_EVERYONE_TRIGGER: i32 = 64;
    pub const WIFI_AWARE_SKIP_TRIGGER: i32 = 128;
}

/// `AdvertisingOptions.AdvertisingFrequency`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum AdvertisingFrequency {
    #[default]
    None = 0,
    Low = 1,
    Medium = 2,
    MediumHigh = 3,
    High = 4,
    Super = 5,
    Trigger = 6,
}

/// `AdvertisingOptions.AdvertisingTxPower`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum AdvertisingTxPower {
    #[default]
    None = 0,
    UltraLow = 1,
    Low = 2,
    Medium = 3,
    High = 4,
}

/// `com.xiaomi.continuity.netbus.StartAdvertisingOptions`.
#[derive(Clone, Debug, Default)]
pub struct StartAdvertisingOptions {
    pub medium_type: i32,
    pub data_type: AdvertisingDataType,
    pub frequency: AdvertisingFrequency,
}

/// `com.xiaomi.continuity.netbus.StartAdvertisingOptionsV2` (localVer = 1).
#[derive(Clone, Debug, Default)]
pub struct StartAdvertisingOptionsV2 {
    pub medium_type: i32,
    pub data_type: AdvertisingDataType,
    pub frequency: AdvertisingFrequency,
    /// `mIsStatic` — keep advertising fixed, do not rotate payload fields.
    pub is_static: bool,
    /// `mWorkWhenScreenOff` — continue advertising with the screen off.
    pub work_when_screen_off: bool,
    /// `mWaitForEnvSatisfied` — defer until `DeviceEnvStates` allows it.
    pub wait_for_env_satisfied: bool,
    /// `mAdvExtFlag` — `advertising_ext_flag` bitmask.
    pub adv_ext_flag: i32,
}

// ---------------------------------------------------------------------------
// Runtime state & modes
// ---------------------------------------------------------------------------

/// `com.xiaomi.continuity.netbus.HeartbeatMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum HeartbeatMode {
    #[default]
    Normal = 0,
    Low = 1,
}

/// `com.xiaomi.continuity.netbus.ScreenState`.
pub mod screen_state {
    pub const NONE: i32 = 0;
    pub const ON: i32 = 1;
    pub const OFF: i32 = 2;
    pub const UNLOCK: i32 = 3;
}

/// `com.xiaomi.continuity.netbus.DeviceEnvStates`.
pub mod device_env_states {
    pub const NONE: i32 = 0;
    pub const ON: i32 = 1;
    pub const OFF: i32 = 2;
    pub const RESTRICT: i32 = 3;
}

/// `com.xiaomi.continuity.netbus.RuntimeStateMask` bitmask.
pub mod runtime_state_mask {
    pub const NONE: i32 = 0;
    pub const FETCH_CERT: i32 = 1;
    pub const LOGIN_ACCOUNT: i32 = 2;
    pub const MAX_RUNTIME_STATE: i32 = 2;
    pub const RUNTIME_STATE_MASK: i32 = 3;
}

/// `com.xiaomi.continuity.netbus.ChannelTransMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum ChannelTransMode {
    #[default]
    TransNone = 0,
    TransThroughPut = 1,
    TransMaxThroughPut = 2,
}

// ---------------------------------------------------------------------------
// DeviceQosInfo / channel info models (prost-encoded for NetBus IPC payloads)
// ---------------------------------------------------------------------------

/// `com.xiaomi.continuity.netbus.DeviceQosInfo` — per-device QoS snapshot.
#[derive(Clone, PartialEq, Message)]
pub struct DeviceQosInfo {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(int32, tag = "2")]
    pub conn_medium_types: i32,
    /// Flattened `Bundle` of QoS metrics as key/value pairs.
    #[prost(message, repeated, tag = "3")]
    pub qos_info_list: Vec<QosEntry>,
}

/// Single `Bundle` entry inside [`DeviceQosInfo::qos_info_list`].
#[derive(Clone, PartialEq, Message)]
pub struct QosEntry {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(double, tag = "2")]
    pub value: f64,
}

/// QoS `Bundle` keys emitted by the native channel monitor
/// (`DeviceQosInfo.KEY_QOS_*`).
pub mod qos_key {
    pub const TRANS_RTT_AVG: &str = "transferRttAvg";
    pub const TRANS_RTT_MIN: &str = "transferRttMin";
    pub const TRANS_RTT_MAX: &str = "transferRttMax";
    pub const TRANS_RTT_JITTER: &str = "transferJitter";
    pub const TRANS_RTT_WEIGHT_RTT: &str = "transferRttWeight";
}

/// `com.xiaomi.continuity.netbus.ConnectionInfo`.
#[derive(Clone, PartialEq, Message)]
pub struct ConnectionInfo {
    #[prost(message, optional, tag = "1")]
    pub device_info: Option<super::device_info::DeviceInfo>,
    #[prost(int32, tag = "2")]
    pub medium_type: i32,
    #[prost(string, tag = "3")]
    pub connection_id: String,
    #[prost(int32, tag = "4")]
    pub trust_level: i32,
    #[prost(string, tag = "5")]
    pub comparison_number: String,
    #[prost(bytes = "vec", tag = "6")]
    pub private_data: Vec<u8>,
    #[prost(oneof = "connection_info::ConnectionAddress", tags = "7, 8, 9")]
    pub address: Option<connection_info::ConnectionAddress>,
}

pub mod connection_info {
    use super::*;

    /// `ConnectionInfo.ConnectionAddress` subtypes.
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum ConnectionAddress {
        /// `ConnectionInfo.MacAddress` (e.g. Bluetooth MAC).
        #[prost(string, tag = "7")]
        Mac(String),
        /// `ConnectionInfo.RemoteAddress` (cloud/remote channel id).
        #[prost(string, tag = "8")]
        Remote(String),
        /// `ConnectionInfo.IpAddress` (local+remote IP pair).
        #[prost(message, tag = "9")]
        Ip(IpAddress),
    }

    /// `ConnectionInfo.IpAddress`.
    #[derive(Clone, PartialEq, Message)]
    pub struct IpAddress {
        #[prost(string, tag = "1")]
        pub local_ip: String,
        #[prost(string, tag = "2")]
        pub remote_ip: String,
    }
}

/// `com.xiaomi.continuity.netbus.DisconnectionInfo`.
#[derive(Clone, PartialEq, Message)]
pub struct DisconnectionInfo {
    #[prost(message, optional, tag = "1")]
    pub device_info: Option<super::device_info::DeviceInfo>,
    #[prost(int32, tag = "2")]
    pub medium_type: i32,
    #[prost(string, tag = "3")]
    pub connection_id: String,
    #[prost(int32, tag = "4")]
    pub err_code: i32,
}

/// `com.xiaomi.continuity.channel.TunnelInfo` (localVer = 0).
#[derive(Clone, PartialEq, Message)]
pub struct TunnelInfo {
    #[prost(string, tag = "1")]
    pub source_address: String,
    #[prost(string, tag = "2")]
    pub destination_address: String,
    #[prost(string, tag = "3")]
    pub proxy_address: String,
    #[prost(int32, tag = "4")]
    pub proxy_port: i32,
    #[prost(int32, tag = "5")]
    pub destinative_port: i32,
    #[prost(int32, tag = "6")]
    pub tunnel_proto: i32,
    #[prost(int32, tag = "7")]
    pub tunnel_role: i32,
}

/// `TunnelInfo.TunnelProto` constants.
pub mod tunnel_proto {
    pub const UNKNOWN: i32 = 0;
    pub const TCP: i32 = 1;
    pub const UDP: i32 = 2;
}

/// `TunnelInfo.TunnelRole` constants.
pub mod tunnel_role {
    pub const UNKNOWN: i32 = 0;
    pub const PROXY: i32 = 1;
    pub const STUB: i32 = 2;
}

/// `com.xiaomi.continuity.channel.ChannelInfoV2` (localVer = 2).
#[derive(Clone, PartialEq, Message)]
pub struct ChannelInfoV2 {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(int32, tag = "2")]
    pub device_type: i32,
    #[prost(string, tag = "3")]
    pub service_name: String,
    #[prost(string, tag = "4")]
    pub service_package_name: String,
    #[prost(int32, tag = "5")]
    pub channel_id: i32,
    #[prost(int32, tag = "6")]
    pub peer_channel_id: i32,
    #[prost(int32, tag = "7")]
    pub channel_role: i32,
    #[prost(string, tag = "8")]
    pub address: String,
    #[prost(int32, tag = "9")]
    pub port: i32,
    #[prost(string, tag = "10")]
    pub local_address: String,
    #[prost(bool, tag = "11")]
    pub is_sdk_socket: bool,
    #[prost(bytes = "vec", tag = "12")]
    pub trans_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "13")]
    pub user_secret_key: Vec<u8>,
    /// verAddTunnelInfo = 1.
    #[prost(message, optional, tag = "14")]
    pub tunnel_info: Option<TunnelInfo>,
    /// verAddMediumType = 2.
    #[prost(int32, tag = "15")]
    pub medium_type: i32,
}

/// `com.xiaomi.continuity.netbus.SystemDataRtm`.
#[derive(Clone, PartialEq, Message)]
pub struct SystemDataRtm {
    #[prost(int32, tag = "1")]
    pub rtm_support_sync_send: i32,
}

/// `com.xiaomi.continuity.channel.ConfirmInfoV2` (localVer = 3).
#[derive(Clone, PartialEq, Message)]
pub struct ConfirmInfoV2 {
    #[prost(int32, tag = "1")]
    pub medium_type: i32,
    #[prost(int32, tag = "2")]
    pub trust_level: i32,
    #[prost(string, tag = "3")]
    pub comparison_number: String,
    #[prost(string, tag = "4")]
    pub app_package: String,
    #[prost(string, tag = "5")]
    pub app_signature: String,
    #[prost(string, tag = "6")]
    pub user_data: String,
    /// verAddSystemData = 1.
    #[prost(bytes = "vec", tag = "7")]
    pub system_data: Vec<u8>,
    /// verAddSystemDataRtm = 2.
    #[prost(message, optional, tag = "8")]
    pub sys_data_rtm: Option<SystemDataRtm>,
    /// verAddDeviceType = 3.
    #[prost(int32, tag = "9")]
    pub device_type: i32,
    #[prost(int32, tag = "10")]
    pub device_platform_type: i32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn roundtrip<M>(msg: &M)
    where
        M: Message + Default + PartialEq + std::fmt::Debug,
    {
        let buf = msg.encode_to_vec();
        assert_eq!(*msg, M::decode(&buf[..]).expect("decode"));
    }

    #[test]
    fn connection_info_roundtrip() {
        roundtrip(&ConnectionInfo {
            device_info: Some(super::super::device_info::DeviceInfo {
                device_id: "d".into(),
                ..Default::default()
            }),
            medium_type: 128,
            connection_id: "conn-1".into(),
            trust_level: 0x10,
            comparison_number: "123456".into(),
            private_data: vec![1, 2],
            address: Some(connection_info::ConnectionAddress::Ip(
                connection_info::IpAddress {
                    local_ip: "192.168.49.2".into(),
                    remote_ip: "192.168.49.1".into(),
                },
            )),
        });
    }

    #[test]
    fn channel_and_tunnel_roundtrip() {
        roundtrip(&TunnelInfo {
            source_address: "10.0.0.1".into(),
            destination_address: "10.0.0.2".into(),
            proxy_address: "10.0.0.1".into(),
            proxy_port: 9000,
            destinative_port: 9001,
            tunnel_proto: tunnel_proto::TCP,
            tunnel_role: tunnel_role::STUB,
        });
        roundtrip(&ChannelInfoV2 {
            device_id: "d".into(),
            device_type: 1,
            service_name: "urn:xiaomi".into(),
            service_package_name: "com.xiaomi".into(),
            channel_id: 5,
            peer_channel_id: 6,
            channel_role: 1,
            address: "10.0.0.2".into(),
            port: 9710,
            local_address: "10.0.0.1".into(),
            is_sdk_socket: true,
            trans_key: vec![0xAA; 16],
            user_secret_key: vec![0xBB; 16],
            tunnel_info: Some(TunnelInfo {
                tunnel_proto: tunnel_proto::UDP,
                ..Default::default()
            }),
            medium_type: 128,
        });
    }

    #[test]
    fn confirm_and_qos_roundtrip() {
        roundtrip(&ConfirmInfoV2 {
            medium_type: 2,
            trust_level: 0x10,
            comparison_number: "654321".into(),
            app_package: "com.miui".into(),
            app_signature: "sig".into(),
            user_data: "u".into(),
            system_data: vec![1],
            sys_data_rtm: Some(SystemDataRtm {
                rtm_support_sync_send: 1,
            }),
            device_type: 1,
            device_platform_type: 2,
        });
        roundtrip(&DeviceQosInfo {
            device_id: "d".into(),
            conn_medium_types: 0x80,
            qos_info_list: vec![QosEntry {
                key: qos_key::TRANS_RTT_AVG.into(),
                value: 12.5,
            }],
        });
        roundtrip(&DisconnectionInfo {
            device_info: None,
            medium_type: 2,
            connection_id: "conn-1".into(),
            err_code: -129,
        });
    }

    #[test]
    fn enum_defaults_match_java_none() {
        assert_eq!(DiscoveryDataType::default(), DiscoveryDataType::None);
        assert_eq!(AdvertisingFrequency::default(), AdvertisingFrequency::None);
        assert_eq!(ChannelTransMode::default(), ChannelTransMode::TransNone);
        assert_eq!(runtime_state_mask::RUNTIME_STATE_MASK, 3);
        assert_eq!(advertising_ext_flag::WIFI_AWARE_SKIP_TRIGGER, 128);
    }
}
