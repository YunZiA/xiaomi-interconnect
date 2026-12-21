//! Prost models for `com.xiaomi.idm.api.proto` (IDMServiceProto / PropertyProto /
//! RMIBasicDataType) as decompiled from `com.xiaomi.mi_connect_service`.
//!
//! Field numbers mirror the generated `_FIELD_NUMBER` constants in jadx output so
//! encode/decode stays wire-compatible with the HyperOS native implementation.
#![allow(dead_code)]

use prost::{Enumeration, Message};

// ---------------------------------------------------------------------------
// IDMServiceProto
// ---------------------------------------------------------------------------

/// `IDMServiceProto.AppParam` — wraps a `BasicConfirm` numeric payload.
#[derive(Clone, PartialEq, Message)]
pub struct AppParam {
    #[prost(int32, tag = "1")]
    pub basic_confirm: i32,
}

/// `IDMServiceProto.BLEConfig` — BLE link parameters inside `ConnParam.config`.
#[derive(Clone, PartialEq, Message)]
pub struct BleConfig {
    #[prost(int32, tag = "1")]
    pub ble_role: i32,
    #[prost(string, tag = "2")]
    pub ble_address: String,
    #[prost(int32, tag = "3")]
    pub rssi: i32,
}

/// `IDMServiceProto.BTConfig` — classic Bluetooth link parameters.
#[derive(Clone, PartialEq, Message)]
pub struct BtConfig {
    #[prost(string, tag = "1")]
    pub static_bt_address: String,
    #[prost(int32, tag = "2")]
    pub rssi: i32,
}

/// `IDMServiceProto.WifiConfig` — WLAN link parameters inside `ConnParam.config`.
#[derive(Clone, PartialEq, Message)]
pub struct WifiConfig {
    #[prost(string, tag = "1")]
    pub ssid: String,
    #[prost(string, tag = "2")]
    pub pwd: String,
    #[prost(bool, tag = "3")]
    pub use5g_band: bool,
    #[prost(int32, tag = "4")]
    pub channel: i32,
    #[prost(string, tag = "5")]
    pub mac_addr: String,
    #[prost(string, tag = "6")]
    pub remote_ip: String,
    #[prost(string, tag = "7")]
    pub local_ip: String,
    #[prost(int32, tag = "8")]
    pub local_mcc: i32,
    #[prost(int32, tag = "9")]
    pub remote_mcc: i32,
}

/// `IDMServiceProto.ConnParam.ConnType` — physical link selection bitmask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum ConnType {
    Unknown = -1,
    WifiP2pGo = 0,
    WifiP2pGc = 1,
    WifiSoftAp = 2,
    WifiStation = 3,
    BtRfcomm = 4,
    BtGatt = 8,
    BleGatt = 16,
    Coap = 32,
    Nfc = 64,
    Idb = 128,
    WlanP2p = 256,
    WlanSoftAp = 512,
    WlanGcSoftAp = 1024,
}

/// `IDMServiceProto.ConnParam` — connection parameters negotiated per link.
#[derive(Clone, PartialEq, Message)]
pub struct ConnParam {
    #[prost(enumeration = "ConnType", tag = "1")]
    pub conn_type: i32,
    #[prost(int32, tag = "2")]
    pub err_code: i32,
    #[prost(string, tag = "3")]
    pub err_msg: String,
    #[prost(string, tag = "4")]
    pub id_hash: String,
    #[prost(int32, tag = "5")]
    pub conn_level: i32,
    #[prost(bytes = "vec", tag = "6")]
    pub private_data: Vec<u8>,
    #[prost(int32, tag = "7")]
    pub link_role: i32,
    #[prost(int32, tag = "8")]
    pub rpc_channel: i32,
    #[prost(int32, tag = "9")]
    pub account_type: i32,
    /// Serialized `BleConfig` / `BtConfig` / `WifiConfig` matching `conn_type`.
    #[prost(bytes = "vec", tag = "15")]
    pub config: Vec<u8>,
}

/// `IDMServiceProto.ConnectionQRCode` — QR-assisted out-of-band link setup.
#[derive(Clone, PartialEq, Message)]
pub struct ConnectionQrCode {
    #[prost(enumeration = "ConnType", tag = "1")]
    pub conn_type: i32,
    #[prost(int32, tag = "2")]
    pub channel: i32,
    #[prost(string, tag = "3")]
    pub mac_addr: String,
    #[prost(string, tag = "4")]
    pub pwd: String,
    #[prost(string, tag = "5")]
    pub ssid: String,
    #[prost(string, tag = "6")]
    pub id_hash: String,
}

/// `IDMServiceProto.Endpoint` — discovered peer descriptor (17+ fields).
#[derive(Clone, PartialEq, Message)]
pub struct Endpoint {
    #[prost(string, tag = "1")]
    pub idhash: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub mac: String,
    #[prost(string, tag = "4")]
    pub ip: String,
    #[prost(string, tag = "5")]
    pub bd_addr: String,
    #[prost(int32, tag = "6")]
    pub mc_version: i32,
    #[prost(int32, tag = "7")]
    pub verify_status: i32,
    #[prost(int32, tag = "8")]
    pub sdk_version: i32,
    #[prost(string, tag = "9")]
    pub compare_num: String,
    #[prost(int32, tag = "10")]
    pub device_type: i32,
    #[prost(int32, tag = "11")]
    pub rssi: i32,
    #[prost(int32, tag = "12")]
    pub distance: i32,
    #[prost(float, tag = "13")]
    pub altitude: f32,
    #[prost(float, tag = "14")]
    pub azimuth: f32,
    #[prost(int32, tag = "17")]
    pub id_hash_offset: i32,
    #[prost(string, tag = "18")]
    pub device_id_hash: String,
    #[prost(bool, tag = "19")]
    pub has_lyra: bool,
}

/// `IDMServiceProto.IDMService` — service descriptor registered/advertised by IDM.
#[derive(Clone, PartialEq, Message)]
pub struct IdmService {
    #[prost(string, tag = "1")]
    pub service_id: String,
    #[prost(string, tag = "2")]
    pub r#type: String,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(message, optional, tag = "4")]
    pub endpoint: Option<Endpoint>,
    #[prost(string, tag = "5")]
    pub original_service_id: String,
    #[prost(string, tag = "6")]
    pub super_type: String,
    #[prost(bytes = "vec", tag = "7")]
    pub app_data: Vec<u8>,
}

/// `IDMServiceProto.IDMRequest` — RPC request envelope routed by serviceId/clientId.
#[derive(Clone, PartialEq, Message)]
pub struct IdmRequest {
    #[prost(string, tag = "1")]
    pub service_id: String,
    #[prost(int32, tag = "2")]
    pub aid: i32,
    #[prost(string, tag = "3")]
    pub request_id: String,
    #[prost(string, tag = "4")]
    pub client_id: String,
    #[prost(int32, tag = "7")]
    pub class_type: i32,
    #[prost(bytes = "vec", tag = "15")]
    pub request: Vec<u8>,
}

/// `IDMServiceProto.IDMResponse` — RPC response envelope.
#[derive(Clone, PartialEq, Message)]
pub struct IdmResponse {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub msg: String,
    #[prost(string, tag = "3")]
    pub request_id: String,
    #[prost(string, tag = "4")]
    pub service_id: String,
    #[prost(string, tag = "5")]
    pub client_id: String,
    #[prost(bytes = "vec", tag = "15")]
    pub response: Vec<u8>,
}

/// `IDMServiceProto.IDMEvent` — subscribe/unsubscribe + event notification envelope.
#[derive(Clone, PartialEq, Message)]
pub struct IdmEvent {
    #[prost(string, tag = "1")]
    pub service_id: String,
    #[prost(int32, tag = "2")]
    pub eid: i32,
    #[prost(bool, tag = "3")]
    pub enable: bool,
    #[prost(string, tag = "4")]
    pub client_id: String,
    #[prost(string, tag = "5")]
    pub request_id: String,
    #[prost(int32, tag = "7")]
    pub class_type: i32,
    #[prost(bytes = "vec", tag = "15")]
    pub event: Vec<u8>,
}

/// `IDMServiceProto.IDMEventResponse` — ack for an `IdmEvent` round trip.
#[derive(Clone, PartialEq, Message)]
pub struct IdmEventResponse {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub msg: String,
    #[prost(string, tag = "3")]
    pub request_id: String,
    #[prost(string, tag = "4")]
    pub service_id: String,
    #[prost(string, tag = "5")]
    pub client_id: String,
    #[prost(bytes = "vec", tag = "15")]
    pub response: Vec<u8>,
}

/// `IDMServiceProto.IDMEventResult` — async subscribe/unsubscribe outcome.
#[derive(Clone, PartialEq, Message)]
pub struct IdmEventResult {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(int32, tag = "2")]
    pub eid: i32,
    #[prost(string, tag = "3")]
    pub service_id: String,
    #[prost(string, tag = "4")]
    pub client_id: String,
    #[prost(int32, tag = "5")]
    pub class_type: i32,
}

/// `IDMServiceProto.IDMBlock` — unordered bulk-data unit (native side may fragment).
#[derive(Clone, PartialEq, Message)]
pub struct IdmBlock {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(string, tag = "2")]
    pub service_id: String,
    #[prost(int32, tag = "3")]
    pub sn: i32,
    #[prost(bytes = "vec", tag = "15")]
    pub data: Vec<u8>,
}

/// `IPCParam.BlockFragment` — offset-addressed fragment descriptor used by
/// `SendBlockTask` / `RecvBlockTask` (`RecvBlockTask.java:55-96`).
#[derive(Clone, PartialEq, Message)]
pub struct BlockFragment {
    #[prost(int32, tag = "1")]
    pub block_id: i32,
    #[prost(int32, tag = "2")]
    pub block_size: i32,
    #[prost(int32, tag = "3")]
    pub fragment_offset: i32,
    #[prost(int32, tag = "4")]
    pub fragment_size: i32,
}

/// `IDMServiceProto.IDMAdvertisingResult` — per-service advertising status.
#[derive(Clone, PartialEq, Message)]
pub struct IdmAdvertisingResult {
    #[prost(int32, tag = "1")]
    pub status: i32,
    #[prost(string, tag = "2")]
    pub service_id: String,
}

/// `IDMServiceProto.IDMConnectServiceRequest`.
#[derive(Clone, PartialEq, Message)]
pub struct IdmConnectServiceRequest {
    #[prost(int32, tag = "1")]
    pub status: i32,
    #[prost(string, tag = "2")]
    pub service_id: String,
    #[prost(message, optional, tag = "3")]
    pub endpoint: Option<Endpoint>,
    #[prost(message, optional, tag = "4")]
    pub conn_param: Option<ConnParam>,
    #[prost(string, tag = "5")]
    pub client_id: String,
}

/// `IDMServiceProto.IDMConnectServiceResponse`.
#[derive(Clone, PartialEq, Message)]
pub struct IdmConnectServiceResponse {
    #[prost(int32, tag = "1")]
    pub status: i32,
    #[prost(string, tag = "2")]
    pub service_id: String,
    #[prost(message, optional, tag = "3")]
    pub endpoint: Option<Endpoint>,
    #[prost(message, optional, tag = "4")]
    pub conn_param: Option<ConnParam>,
    #[prost(string, tag = "5")]
    pub client_id: String,
    #[prost(int32, tag = "6")]
    pub conn_level: i32,
}

/// `IDMServiceProto.OnAccountChangeResult.SubChangeType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum AccountSubChangeType {
    Login = 0,
    Logout = 1,
    Change = 2,
}

/// `IDMServiceProto.OnAccountChangeResult` — account login/logout/change notice.
#[derive(Clone, PartialEq, Message)]
pub struct OnAccountChangeResult {
    #[prost(enumeration = "AccountSubChangeType", tag = "1")]
    pub sub_change_type: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub new_id_hash: Vec<u8>,
    #[prost(string, tag = "3")]
    pub old_account: String,
    #[prost(string, tag = "4")]
    pub new_account: String,
}

/// `IDMServiceProto.OnServiceChangeResult.SubChangeType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum ServiceSubChangeType {
    Login = 0,
    Logout = 1,
    Change = 2,
}

/// `IDMServiceProto.OnServiceChangeResult` — remote service id changed notice.
#[derive(Clone, PartialEq, Message)]
pub struct OnServiceChangeResult {
    #[prost(string, tag = "1")]
    pub service_id: String,
    #[prost(string, tag = "2")]
    pub new_service_id: String,
    #[prost(enumeration = "ServiceSubChangeType", tag = "4")]
    pub sub_change_type: i32,
}

/// `IDMServiceProto.ServiceInfo` — compact service identity.
#[derive(Clone, PartialEq, Message)]
pub struct ServiceInfo {
    #[prost(string, tag = "1")]
    pub service_type: String,
    #[prost(int32, tag = "2")]
    pub app_id: i32,
}

// ---------------------------------------------------------------------------
// PropertyProto (get / set / listener-facing status nodes)
// ---------------------------------------------------------------------------

/// `PropertyProto.GetProperties` — batch property query by id.
#[derive(Clone, PartialEq, Message)]
pub struct GetProperties {
    #[prost(int32, repeated, tag = "1")]
    pub property_id: Vec<i32>,
}

/// `PropertyProto.PropertyNode` — single property id/value/status triple.
#[derive(Clone, PartialEq, Message)]
pub struct PropertyNode {
    #[prost(int32, tag = "1")]
    pub property_id: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub value: Vec<u8>,
    #[prost(int32, tag = "3")]
    pub status: i32,
}

/// `PropertyProto.GetPropertiesResponse`.
#[derive(Clone, PartialEq, Message)]
pub struct GetPropertiesResponse {
    #[prost(message, repeated, tag = "1")]
    pub property_node: Vec<PropertyNode>,
}

/// `PropertyProto.SetProperties`.
#[derive(Clone, PartialEq, Message)]
pub struct SetProperties {
    #[prost(message, repeated, tag = "1")]
    pub property_node: Vec<PropertyNode>,
}

/// `PropertyProto.SetPropertiesResponse` — per-property status report, also used
/// to fan out property-change notifications to registered listeners.
#[derive(Clone, PartialEq, Message)]
pub struct SetPropertiesResponse {
    #[prost(message, repeated, tag = "1")]
    pub status_node: Vec<PropertyNode>,
}

// ---------------------------------------------------------------------------
// RMIBasicDataType — typed single-value wrappers used by RMI actions/events
// ---------------------------------------------------------------------------

/// `RMIBasicDataType.Boolean`.
#[derive(Clone, PartialEq, Message)]
pub struct RmiBoolean {
    #[prost(bool, tag = "1")]
    pub v: bool,
}

/// `RMIBasicDataType.Double`.
#[derive(Clone, PartialEq, Message)]
pub struct RmiDouble {
    #[prost(double, tag = "1")]
    pub v: f64,
}

/// `RMIBasicDataType.Float`.
#[derive(Clone, PartialEq, Message)]
pub struct RmiFloat {
    #[prost(float, tag = "1")]
    pub v: f32,
}

/// `RMIBasicDataType.Integer`.
#[derive(Clone, PartialEq, Message)]
pub struct RmiInteger {
    #[prost(int32, tag = "1")]
    pub v: i32,
}

/// `RMIBasicDataType.Long`.
#[derive(Clone, PartialEq, Message)]
pub struct RmiLong {
    #[prost(int64, tag = "1")]
    pub v: i64,
}

/// `RMIBasicDataType.String`.
#[derive(Clone, PartialEq, Message)]
pub struct RmiString {
    #[prost(string, tag = "1")]
    pub v: String,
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
        let decoded = M::decode(&buf[..]).expect("decode");
        assert_eq!(*msg, decoded);
    }

    #[test]
    fn endpoint_roundtrip() {
        roundtrip(&Endpoint {
            idhash: "h".into(),
            name: "Xiaomi 17".into(),
            mac: "aa:bb".into(),
            ip: "192.168.1.2".into(),
            bd_addr: "11:22".into(),
            mc_version: 601,
            verify_status: 1,
            sdk_version: 12,
            compare_num: "424242".into(),
            device_type: 1,
            rssi: -60,
            distance: 1,
            altitude: 10.5,
            azimuth: 270.0,
            id_hash_offset: 4,
            device_id_hash: "deadbeef".into(),
            has_lyra: true,
        });
    }

    #[test]
    fn service_and_request_response_roundtrip() {
        let svc = IdmService {
            service_id: "urn:xiaomi:clipboard".into(),
            r#type: "instant".into(),
            name: "clipboard".into(),
            endpoint: Some(Endpoint {
                idhash: "h".into(),
                ..Default::default()
            }),
            original_service_id: "orig".into(),
            super_type: "super".into(),
            app_data: vec![1, 2, 3],
        };
        roundtrip(&svc);

        roundtrip(&IdmRequest {
            service_id: "s".into(),
            aid: 7,
            request_id: "r1".into(),
            client_id: "c".into(),
            class_type: 4,
            request: vec![9, 9],
        });
        roundtrip(&IdmResponse {
            code: 0,
            msg: "ok".into(),
            request_id: "r1".into(),
            service_id: "s".into(),
            client_id: "c".into(),
            response: vec![1],
        });
    }

    #[test]
    fn event_envelopes_roundtrip() {
        roundtrip(&IdmEvent {
            service_id: "s".into(),
            eid: 2,
            enable: true,
            client_id: "c".into(),
            request_id: "r".into(),
            class_type: 4,
            event: vec![0xaa],
        });
        roundtrip(&IdmEventResponse {
            code: 0,
            msg: String::new(),
            request_id: "r".into(),
            service_id: "s".into(),
            client_id: "c".into(),
            response: vec![],
        });
        roundtrip(&IdmEventResult {
            code: 0,
            eid: 2,
            service_id: "s".into(),
            client_id: "c".into(),
            class_type: 4,
        });
    }

    #[test]
    fn block_and_connect_roundtrip() {
        roundtrip(&IdmBlock {
            client_id: "c".into(),
            service_id: "s".into(),
            sn: 42,
            data: vec![1; 100],
        });
        roundtrip(&IdmConnectServiceRequest {
            status: 0,
            service_id: "s".into(),
            endpoint: Some(Endpoint {
                ip: "10.0.0.1".into(),
                ..Default::default()
            }),
            conn_param: Some(ConnParam {
                conn_type: ConnType::WlanP2p as i32,
                err_code: 0,
                err_msg: String::new(),
                id_hash: "h".into(),
                conn_level: 1,
                private_data: vec![0xff],
                link_role: 0,
                rpc_channel: 1,
                account_type: 2,
                config: vec![8, 1],
            }),
            client_id: "c".into(),
        });
        roundtrip(&IdmConnectServiceResponse {
            status: 0,
            service_id: "s".into(),
            endpoint: None,
            conn_param: None,
            client_id: "c".into(),
            conn_level: 2,
        });
    }

    #[test]
    fn qrcode_and_change_results_roundtrip() {
        roundtrip(&ConnectionQrCode {
            conn_type: ConnType::WifiSoftAp as i32,
            channel: 6,
            mac_addr: "m".into(),
            pwd: "p".into(),
            ssid: "ssid".into(),
            id_hash: "h".into(),
        });
        roundtrip(&OnAccountChangeResult {
            sub_change_type: AccountSubChangeType::Login as i32,
            new_id_hash: vec![1, 2],
            old_account: "o".into(),
            new_account: "n".into(),
        });
        roundtrip(&OnServiceChangeResult {
            service_id: "a".into(),
            new_service_id: "b".into(),
            sub_change_type: ServiceSubChangeType::Change as i32,
        });
    }

    #[test]
    fn property_proto_roundtrip() {
        roundtrip(&GetProperties {
            property_id: vec![1, 2, 3],
        });
        let node = PropertyNode {
            property_id: 7,
            value: vec![0x10],
            status: 1,
        };
        roundtrip(&node);
        roundtrip(&GetPropertiesResponse {
            property_node: vec![node.clone()],
        });
        roundtrip(&SetProperties {
            property_node: vec![node.clone()],
        });
        roundtrip(&SetPropertiesResponse {
            status_node: vec![node],
        });
    }

    #[test]
    fn rmi_basic_types_roundtrip() {
        roundtrip(&RmiBoolean { v: true });
        roundtrip(&RmiDouble { v: 1.5 });
        roundtrip(&RmiFloat { v: 2.5 });
        roundtrip(&RmiInteger { v: -3 });
        roundtrip(&RmiLong { v: -4 });
        roundtrip(&RmiString { v: "v".into() });
    }

    #[test]
    fn link_configs_roundtrip() {
        roundtrip(&BleConfig {
            ble_role: 1,
            ble_address: "aa:bb:cc".into(),
            rssi: -70,
        });
        roundtrip(&BtConfig {
            static_bt_address: "11:22".into(),
            rssi: -50,
        });
        roundtrip(&WifiConfig {
            ssid: "DIRECT-xm".into(),
            pwd: "p".into(),
            use5g_band: true,
            channel: 157,
            mac_addr: "m".into(),
            remote_ip: "192.168.49.1".into(),
            local_ip: "192.168.49.2".into(),
            local_mcc: 460,
            remote_mcc: 460,
        });
        roundtrip(&AppParam { basic_confirm: 3 });
        roundtrip(&IdmAdvertisingResult {
            status: 3,
            service_id: "s".into(),
        });
        roundtrip(&ServiceInfo {
            service_type: "t".into(),
            app_id: 1,
        });
    }
}
