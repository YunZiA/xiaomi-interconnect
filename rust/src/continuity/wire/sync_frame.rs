//! Xiaomi `SyncNetworkingFrame` support for trusted `adv_key` exchange and
//! MessageCenter delivery.
//!
//! The MessageCenter advertising key is an independent, random 32-byte AES key.
//! It is exchanged only after the peer has completed the certificate-backed
//! same-account handshake.  It must never be derived from an account identifier
//! or replaced with the Auth/AccountPair session key.
//!
//! This module deliberately stops at the authenticated transport boundary.  It
//! creates and validates the protobuf payload Xiaomi places inside that protected
//! channel; it does not guess how the NetBus session-key envelope is framed.

use anyhow::{bail, Context};
use prost::{Enumeration, Message, Oneof};
use rand::{rngs::OsRng, RngCore};

use crate::continuity::identity::cert_enrol::DeviceIdentity;

pub const ADV_KEY_LEN: usize = 32;
pub const SAME_ACCOUNT_TRUSTED_TYPE: u32 = 1;
const CERTIFICATE_CREDENTIAL_TYPE: i32 = 3;
const CERTIFICATE_CHALLENGE_LEN: usize = 32;
const MAX_CERTIFICATE_CREDENTIAL_LEN: usize = 16 * 1024;
const MAX_ADV_SYNC_FRAME_LEN: usize = 1024;
pub const MAX_DEVICE_INFO_SYNC_FRAME_LEN: usize = 65_535;
pub const MAX_MESSAGE_CENTER_DATA_LEN: usize = 16_383;
const MAX_MESSAGE_CENTER_SYNC_FRAME_LEN: usize = MAX_MESSAGE_CENTER_DATA_LEN + 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum SyncCommand {
    Unknown = 0,
    SyncDeviceInfo = 1,
    ReplySyncDeviceInfo = 2,
    ChangeNotify = 3,
    SyncMessageCenter = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum SyncType {
    Unknown = 0,
    DeviceInfo = 1,
    AdvKey = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct AdvKeyFrame {
    #[prost(bytes = "vec", tag = "1")]
    pub adv_key: Vec<u8>,
}

/// Business-service entry embedded in a trusted-device announcement.
///
/// One business service entry in a TrustedDeviceInfo record.
///
/// Recovered from a live HyperOS phone device-info exchange (42 entries):
/// `{1: service_name, 2: package_name, 3: service_data, 4: optional flag}`.
/// The receiving phone merges these into its device map; its
/// UniversalClipboardService only targets devices whose map contains
/// `universalClipboard` under the right package (`pcmanager` for PCs).
#[derive(Clone, PartialEq, Message)]
pub struct BusinessServiceInfoFrame {
    #[prost(string, tag = "1")]
    pub service_name: String,
    #[prost(string, tag = "2")]
    pub package_name: String,
    #[prost(bytes = "vec", tag = "3")]
    pub service_data: Vec<u8>,
    #[prost(uint32, tag = "4")]
    pub flag: u32,
    #[prost(string, tag = "5")]
    pub customized_app_name: String,
}

/// The PC business-service entries this device advertises, mirroring the
/// shape of a phone's own device-info record. `universalClipboard` under the
/// `pcmanager` package and `UniversalClipboard` under `com.milink.service` make
/// a phone's UniversalClipboardService and LyraUtil treat this Linux PC as a
/// clipboard peer.
pub fn linux_pc_business_services() -> Vec<BusinessServiceInfoFrame> {
    vec![
        BusinessServiceInfoFrame {
            service_name: "universalClipboard".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "UniversalClipboard".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "milyraShare".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "00270525".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "00270525".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShare".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShare".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShareTransfer".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShareTransfer".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miShareBasic".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miShareBasic".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "com.miui.mishare.connectivity.ExpressChannel".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "com.miui.mishare.connectivity.ExpressChannel".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miOneHopShareBasic".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miOneHopShareAdvance".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "CrossFileShare".to_owned(),
            package_name: "com.xiaomi.mirror".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "shared_channel".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miMessenger".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miHandoff".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "DistDatabaseService".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "aiAction".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "notifi_trans".into(),
            package_name: "com.milink.service".into(),
            service_data: vec![0x35, 0x01, 0x01, 0x03],
            flag: 1,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "NotificationTrans".into(),
            package_name: "com.milink.service".into(),
            service_data: vec![0x35, 0x01, 0x01, 0x03],
            flag: 1,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "NotificationTrans".into(),
            package_name: "pcmanager".into(),
            service_data: vec![0x35, 0x01, 0x01, 0x03],
            flag: 1,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "UpgradeContinuityService".into(),
            package_name: "com.milink.service".into(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        },
    ]
}

/// Credential features accompanying a trusted-device announcement.
///
/// The four credential slots are binary protobuf blobs produced by Xiaomi's
/// DeviceGroupManager. They are declared as bytes because the native generated
/// serializer does not enforce UTF-8 and certificate credentials contain binary
/// signatures. `trusted_types` is the bitmask represented by the populated
/// slots (`1` same account, `2` peer group, `8` shared account).
#[derive(Clone, PartialEq, Message)]
pub struct TrustedGroupInfoFrame {
    #[prost(uint32, tag = "1")]
    pub trusted_types: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub p2p_group_credential: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub same_account_credential: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub reserved_credential: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    pub shared_account_credential: Vec<u8>,
}

/// Xiaomi's certificate credential nested in `CredFeature` oneof tag 4.
///
/// All three fields are native protobuf `string` storage but are intentionally
/// represented as bytes: the challenge, DER certificate, and DER ECDSA
/// signature are binary and are not required to be UTF-8.
#[derive(Clone, PartialEq, Message)]
pub struct CertificateCredentialFrame {
    #[prost(bytes = "vec", tag = "1")]
    pub challenge: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub certificate_der: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub signature_der: Vec<u8>,
}

/// Minimal recovered shape of Xiaomi `CredFeature` for certificate-backed
/// same-account trust. Native enum value 3 selects certificate credentials and
/// oneof tag 4 carries `CertificateCredentialFrame`.
#[derive(Clone, PartialEq, Message)]
pub struct CredentialFeatureFrame {
    #[prost(int32, tag = "1")]
    pub credential_type: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub psk_credential: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub pub_key_credential: Vec<u8>,
    #[prost(oneof = "credential_feature_frame::Credential", tags = "4")]
    pub credential: Option<credential_feature_frame::Credential>,
}

pub mod credential_feature_frame {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Credential {
        #[prost(message, tag = "4")]
        Certificate(CertificateCredentialFrame),
    }
}

/// Decode `CredentialFeatureFrame` and validate that `credential_type` is 1
/// (with non-empty `psk_credential`), 2 (with non-empty `pub_key_credential`),
/// or 3 (with valid `certificate_credential`).
pub fn validate_credential_feature_bytes(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_CERTIFICATE_CREDENTIAL_LEN {
        bail!("Xiaomi credential feature length is invalid");
    }
    let decoded =
        CredentialFeatureFrame::decode(bytes).context("decode Xiaomi CredentialFeatureFrame")?;
    match decoded.credential_type {
        1 => {
            if decoded.psk_credential.is_empty() {
                bail!("Xiaomi PSK credential is empty");
            }
            Ok(())
        }
        2 => {
            if decoded.pub_key_credential.is_empty() {
                bail!("Xiaomi public-key credential is empty");
            }
            Ok(())
        }
        CERTIFICATE_CREDENTIAL_TYPE => {
            let Some(credential_feature_frame::Credential::Certificate(cert)) = decoded.credential
            else {
                bail!("Xiaomi certificate credential is missing");
            };
            if cert.challenge.is_empty()
                || cert.certificate_der.is_empty()
                || cert.signature_der.is_empty()
            {
                bail!("Xiaomi certificate credential is missing certificate material");
            }
            Ok(())
        }
        other => bail!("unsupported Xiaomi credential type {other}"),
    }
}

/// Build the exact certificate credential Xiaomi places in
/// `TrustedGroupInfoFrame.same_account_credential`.
///
/// Native Lyra generates a fresh 32-byte challenge, signs its SHA-256 digest
/// with the enrolled level-3 P-256 key, and sends the matching level-3
/// certificate in DER form. The receiver verifies the DER signature, the leaf
/// against its Xiaomi level-2 issuer, and the pairwise same-account subject.
pub fn build_same_account_certificate_credential(
    identity: &DeviceIdentity,
) -> anyhow::Result<Vec<u8>> {
    let mut challenge = [0_u8; CERTIFICATE_CHALLENGE_LEN];
    OsRng.fill_bytes(&mut challenge);
    let certificate_der = identity.leaf_certificate_der()?;
    let signature_der = identity.sign_der(&challenge)?;
    encode_certificate_credential(&challenge, &certificate_der, &signature_der)
}

fn encode_certificate_credential(
    challenge: &[u8],
    certificate_der: &[u8],
    signature_der: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if challenge.len() != CERTIFICATE_CHALLENGE_LEN {
        bail!("Xiaomi certificate credential requires a 32-byte challenge");
    }
    if certificate_der.is_empty() || signature_der.is_empty() {
        bail!("Xiaomi certificate credential is missing certificate material");
    }

    let encoded = CredentialFeatureFrame {
        credential_type: CERTIFICATE_CREDENTIAL_TYPE,
        psk_credential: Vec::new(),
        pub_key_credential: Vec::new(),
        credential: Some(credential_feature_frame::Credential::Certificate(
            CertificateCredentialFrame {
                challenge: challenge.to_vec(),
                certificate_der: certificate_der.to_vec(),
                signature_der: signature_der.to_vec(),
            },
        )),
    }
    .encode_to_vec();

    if encoded.len() > MAX_CERTIFICATE_CREDENTIAL_LEN {
        bail!("Xiaomi certificate credential is too large");
    }
    Ok(encoded)
}

/// Byte-exact field layout recovered from Xiaomi's native
/// `TrustedDeviceInfoFrame::_InternalSerialize` implementation.
///
/// Fields intentionally retain the native semantic names. Optional and repeated
/// values default to absent/empty, matching protobuf generated-code behavior.
#[derive(Clone, PartialEq, Message)]
pub struct TrustedDeviceInfoFrame {
    #[prost(string, tag = "1")]
    pub device_name: String,
    #[prost(int32, tag = "2")]
    pub device_type: i32,
    #[prost(string, tag = "3")]
    pub device_id: String,
    #[prost(string, tag = "4")]
    pub account_id: String,
    #[prost(string, tag = "5")]
    pub br_mac: String,
    #[prost(string, tag = "6")]
    pub wifi_mac: String,
    #[prost(uint64, tag = "7")]
    pub softbus_features: u64,
    #[prost(uint32, tag = "8")]
    pub state_version: u32,
    #[prost(uint32, tag = "9")]
    pub mdns_online_code: u32,
    #[prost(int32, tag = "10")]
    pub os_type: i32,
    #[prost(string, tag = "11")]
    pub product_id: String,
    #[prost(string, tag = "12")]
    pub lyra_version: String,
    #[prost(bytes = "vec", tag = "13")]
    pub adv_key: Vec<u8>,
    #[prost(message, repeated, tag = "14")]
    pub business_services: Vec<BusinessServiceInfoFrame>,
    #[prost(message, optional, tag = "15")]
    pub trusted_group: Option<TrustedGroupInfoFrame>,
    #[prost(int32, tag = "16")]
    pub screen_state: i32,
    #[prost(map = "uint32, uint32", tag = "17")]
    pub online_codes: std::collections::HashMap<u32, u32>,
    #[prost(uint32, tag = "18")]
    pub mtu: u32,
    #[prost(string, tag = "19")]
    pub build_region: String,
    #[prost(string, tag = "20")]
    pub market_name: String,
    #[prost(uint32, tag = "21")]
    pub medium_types: u32,
    #[prost(message, repeated, tag = "22")]
    pub slave_devices: Vec<TrustedDeviceInfoFrame>,
    #[prost(string, tag = "23")]
    pub device_id_short: String,
    #[prost(string, tag = "24")]
    pub model_name: String,
    #[prost(uint32, tag = "25")]
    pub kcp_port: u32,
    #[prost(int32, tag = "26")]
    pub wifi_switch: i32,
    #[prost(int32, tag = "27")]
    pub wifi_connect_status: i32,
    #[prost(int32, tag = "28")]
    pub ble_switch: i32,
    #[prost(int32, tag = "29")]
    pub lyra_switch: i32,
    #[prost(string, tag = "30")]
    pub miss_ver: String,
    #[prost(string, tag = "31")]
    pub miss_did: String,
    #[prost(string, tag = "32")]
    pub uni_did: String,
    #[prost(uint32, tag = "33")]
    pub uid: u32,
    #[prost(string, tag = "34")]
    pub os_version: String,
    #[prost(string, tag = "35")]
    pub ip: String,
    #[prost(string, tag = "36")]
    pub ssid: String,
    #[prost(string, tag = "37")]
    pub bond_ble_mac: String,
    #[prost(uint32, tag = "38")]
    pub remote_mtu: u32,
    #[prost(string, tag = "39")]
    pub origin_account_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ChangeNotifyFrame {
    #[prost(bytes = "vec", tag = "1")]
    pub screen_state: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub name_change: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub service_info: Vec<u8>,
    #[prost(bytes = "vec", repeated, tag = "4")]
    pub props: Vec<Vec<u8>>,
    #[prost(bytes = "vec", tag = "5")]
    pub online_code: Vec<u8>,
}

/// Exact generated protobuf shape recovered from Xiaomi's macOS SDK.
///
/// The sole field is tag 1 and contains the MessageCenter topic-protocol bytes.
#[derive(Clone, PartialEq, Message)]
pub struct ScreenStateFrame {
    #[prost(bool, tag = "1")]
    pub is_screen_on: bool,
    #[prost(bool, tag = "2")]
    pub is_screen_locked: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct NameChangeFrame {
    #[prost(string, tag = "1")]
    pub name: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ServiceInfoChangeFrame {
    #[prost(string, tag = "1")]
    pub service_name: String,
    #[prost(bool, tag = "2")]
    pub is_online: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedChangeNotification {
    ScreenState { is_on: bool, is_locked: bool },
    NameChange(String),
    ServiceInfo { service_name: String, is_online: bool },
    DeviceInfo(TrustedDeviceInfoFrame),
    Raw { command: i32 },
}

pub fn parse_change_notify(bytes: &[u8]) -> anyhow::Result<ParsedChangeNotification> {
    if let Ok(outer) = DeviceChangeNotifyOuterWireFrame::decode(bytes) {
        if outer.command == SyncCommand::ChangeNotify as i32 {
            if let Some(inner) = outer.change_notify {
                if let Some(dev) = inner.dev {
                    if !dev.device_id.is_empty() || !dev.device_id_short.is_empty() {
                        return Ok(ParsedChangeNotification::DeviceInfo(dev));
                    }
                }
            }
        }
    }
    let sync = SyncNetworkingFrame::decode(bytes).context("decode SyncNetworkingFrame")?;
    if sync.command != SyncCommand::ChangeNotify as i32 {
        bail!("expected ChangeNotify command 3, got {}", sync.command);
    }
    let frame = match sync.frame {
        Some(sync_networking_frame::Frame::ChangeNotify(frame)) => frame,
        _ => bail!("SyncNetworkingFrame missing change_notify"),
    };
    if !frame.name_change.is_empty() {
        if let Ok(nc) = NameChangeFrame::decode(&frame.name_change[..]) {
            if !nc.name.is_empty() {
                return Ok(ParsedChangeNotification::NameChange(nc.name));
            }
        }
    }
    if !frame.screen_state.is_empty() {
        if let Ok(ss) = ScreenStateFrame::decode(&frame.screen_state[..]) {
            return Ok(ParsedChangeNotification::ScreenState {
                is_on: ss.is_screen_on,
                is_locked: ss.is_screen_locked,
            });
        }
    }
    if !frame.service_info.is_empty() {
        if let Ok(sc) = ServiceInfoChangeFrame::decode(&frame.service_info[..]) {
            return Ok(ParsedChangeNotification::ServiceInfo {
                service_name: sc.service_name,
                is_online: sc.is_online,
            });
        }
    }
    Ok(ParsedChangeNotification::Raw { command: sync.command })
}

#[derive(Clone, PartialEq, Message)]
pub struct MessageCenterFrame {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SyncFrame {
    #[prost(enumeration = "SyncType", tag = "1")]
    pub sync_type: i32,
    #[prost(oneof = "sync_frame::Frame", tags = "2, 3")]
    pub frame: Option<sync_frame::Frame>,
}

pub mod sync_frame {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Frame {
        #[prost(message, tag = "2")]
        Device(TrustedDeviceInfoFrame),
        #[prost(message, tag = "3")]
        AdvKey(AdvKeyFrame),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct ReplySyncFrame {
    #[prost(int32, tag = "1")]
    pub result: i32,
    #[prost(enumeration = "SyncType", tag = "2")]
    pub sync_type: i32,
    #[prost(oneof = "reply_sync_frame::Frame", tags = "3, 4")]
    pub frame: Option<reply_sync_frame::Frame>,
}

pub mod reply_sync_frame {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Frame {
        #[prost(message, tag = "3")]
        Device(TrustedDeviceInfoFrame),
        #[prost(message, tag = "4")]
        AdvKey(AdvKeyFrame),
    }
}

/// Recovered outer protobuf. Fields 2-4 are confirmed scalar varints, but their
/// semantic names are not needed by the advertising-key path and remain zero.
#[derive(Clone, PartialEq, Message)]
pub struct SyncNetworkingFrame {
    #[prost(enumeration = "SyncCommand", tag = "1")]
    pub command: i32,
    #[prost(uint32, tag = "2")]
    pub unknown_2: u32,
    #[prost(uint32, tag = "3")]
    pub unknown_3: u32,
    #[prost(uint32, tag = "4")]
    pub unknown_4: u32,
    #[prost(oneof = "sync_networking_frame::Frame", tags = "5, 6, 7, 8")]
    pub frame: Option<sync_networking_frame::Frame>,
}

pub mod sync_networking_frame {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Frame {
        #[prost(message, tag = "5")]
        Sync(SyncFrame),
        #[prost(message, tag = "6")]
        Reply(ReplySyncFrame),
        #[prost(message, tag = "7")]
        ChangeNotify(ChangeNotifyFrame),
        #[prost(message, tag = "8")]
        MessageCenter(MessageCenterFrame),
    }
}

/// Strictly validated advertising-key exchange payload.
///
/// This type intentionally has no `Debug` implementation so assertion/logging
/// cannot accidentally disclose live advertising keys.
#[derive(Clone, PartialEq, Eq)]
pub enum AdvKeyExchange {
    /// Xiaomi's current `RefreshRemoteAdvKey` call site sends an empty
    /// `AdvKeyFrame`; the requester does not disclose its own local key.
    Request,
    Reply {
        advertised_key: [u8; ADV_KEY_LEN],
    },
    ReplyError {
        result: i32,
    },
}

/// Trusted-device request/reply transported in command 1/2.
///
/// No `Debug` implementation is provided because the frame contains account
/// identifiers, device identifiers and credential material.
#[derive(Clone, PartialEq)]
pub enum DeviceInfoExchange {
    Request {
        device: TrustedDeviceInfoFrame,
    },
    Reply {
        result: i32,
        device: Option<TrustedDeviceInfoFrame>,
    },
}

/// Build Xiaomi's command-1 / sync-type-1 trusted-device announcement.
pub fn build_device_info_sync(device: TrustedDeviceInfoFrame) -> anyhow::Result<Vec<u8>> {
    validate_outgoing_device_info(&device)?;
    let encoded = SyncNetworkingFrame {
        command: SyncCommand::SyncDeviceInfo as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::Sync(SyncFrame {
            sync_type: SyncType::DeviceInfo as i32,
            frame: Some(sync_frame::Frame::Device(device)),
        })),
    }
    .encode_to_vec();
    if encoded.len() > MAX_DEVICE_INFO_SYNC_FRAME_LEN {
        bail!("Xiaomi trusted-device sync frame is too large");
    }
    Ok(encoded)
}

#[derive(Clone, PartialEq, Message)]
struct DeviceChangeNotifyInnerWireFrame {
    #[prost(int32, tag = "1")]
    pub change_type: i32,
    #[prost(string, tag = "3")]
    pub device_id: String,
    #[prost(message, optional, tag = "4")]
    pub dev: Option<TrustedDeviceInfoFrame>,
}

#[derive(Clone, PartialEq, Message)]
struct DeviceChangeNotifyOuterWireFrame {
    #[prost(int32, tag = "1")]
    pub command: i32,
    #[prost(message, optional, tag = "7")]
    pub change_notify: Option<DeviceChangeNotifyInnerWireFrame>,
}

/// Build a command-3 `ChangeNotifyFrame` (`change_type = 7`, offline) that
/// evicts any cached `TrustedDeviceInfoInner` in the peer's `RepoImpl`
/// `DeviceMap` so the immediately following `build_device_info_sync` inserts a
/// fresh record (including updated `device_type`).
pub fn build_device_offline_notify(device: &TrustedDeviceInfoFrame) -> anyhow::Result<Vec<u8>> {
    validate_outgoing_device_info(device)?;
    let mut dev = device.clone();
    dev.medium_types = 256 | 128 | 32 | 2;
    Ok(DeviceChangeNotifyOuterWireFrame {
        command: SyncCommand::ChangeNotify as i32,
        change_notify: Some(DeviceChangeNotifyInnerWireFrame {
            change_type: 7,
            device_id: device.device_id_short.clone(),
            dev: Some(dev),
        }),
    }
    .encode_to_vec())
}

/// Build Xiaomi's command-2 / sync-type-1 trusted-device reply.
pub fn build_device_info_reply(
    result: i32,
    device: Option<TrustedDeviceInfoFrame>,
) -> anyhow::Result<Vec<u8>> {
    if result == 0 {
        let value = device.as_ref().ok_or_else(|| {
            anyhow::anyhow!("successful trusted-device reply requires device info")
        })?;
        validate_outgoing_device_info(value)?;
    } else if device.is_some() {
        bail!("failed trusted-device reply must not contain device info");
    }
    let encoded = SyncNetworkingFrame {
        command: SyncCommand::ReplySyncDeviceInfo as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::Reply(ReplySyncFrame {
            result,
            sync_type: SyncType::DeviceInfo as i32,
            frame: device.map(reply_sync_frame::Frame::Device),
        })),
    }
    .encode_to_vec();
    if encoded.len() > MAX_DEVICE_INFO_SYNC_FRAME_LEN {
        bail!("Xiaomi trusted-device reply frame is too large");
    }
    Ok(encoded)
}

/// Parse command-1/2 trusted-device synchronization.
///
/// Unlike the AdvKey and MessageCenter parsers, this does not require canonical
/// re-encoding: phone builds may append fields newer than the recovered schema,
/// and `prost` intentionally skips those forward-compatible fields.
pub fn parse_device_info_exchange(bytes: &[u8]) -> anyhow::Result<DeviceInfoExchange> {
    if bytes.is_empty() || bytes.len() > MAX_DEVICE_INFO_SYNC_FRAME_LEN {
        bail!("Xiaomi trusted-device frame length is invalid");
    }
    let decoded =
        SyncNetworkingFrame::decode(bytes).context("decode Xiaomi trusted-device sync frame")?;
    match (decoded.command, decoded.frame) {
        (
            command,
            Some(sync_networking_frame::Frame::Sync(SyncFrame {
                sync_type,
                frame: Some(sync_frame::Frame::Device(device)),
            })),
        ) if command == SyncCommand::SyncDeviceInfo as i32
            && sync_type == SyncType::DeviceInfo as i32 =>
        {
            validate_received_device_info(&device)?;
            Ok(DeviceInfoExchange::Request { device })
        }
        (
            command,
            Some(sync_networking_frame::Frame::Reply(ReplySyncFrame {
                result,
                sync_type,
                frame,
            })),
        ) if command == SyncCommand::ReplySyncDeviceInfo as i32
            && sync_type == SyncType::DeviceInfo as i32 =>
        {
            let device = match frame {
                Some(reply_sync_frame::Frame::Device(device)) => {
                    validate_received_device_info(&device)?;
                    Some(device)
                }
                None => None,
                Some(reply_sync_frame::Frame::AdvKey(_)) => {
                    bail!("trusted-device reply contains the wrong oneof branch")
                }
            };
            if result == 0 && device.is_none() {
                bail!("successful trusted-device reply omits device info");
            }
            if result != 0 && device.is_some() {
                bail!("failed trusted-device reply unexpectedly contains device info");
            }
            Ok(DeviceInfoExchange::Reply { result, device })
        }
        _ => bail!("not a supported Xiaomi trusted-device exchange frame"),
    }
}

fn validate_outgoing_device_info(device: &TrustedDeviceInfoFrame) -> anyhow::Result<()> {
    validate_received_device_info(device)?;
    if device.adv_key.len() != ADV_KEY_LEN {
        bail!("Xiaomi trusted-device announcement requires a 32-byte AdvKey");
    }
    Ok(())
}

fn validate_received_device_info(device: &TrustedDeviceInfoFrame) -> anyhow::Result<()> {
    if device.device_id.is_empty() || device.device_id.len() > 512 {
        bail!("Xiaomi trusted-device frame has an invalid device id");
    }
    if device.device_name.len() > 512
        || device.account_id.len() > 512
        || device.origin_account_id.len() > 512
        || device.adv_key.len() > ADV_KEY_LEN
        || device.business_services.len() > 256
        || device.slave_devices.len() > 64
    {
        bail!("Xiaomi trusted-device frame exceeds supported field limits");
    }
    if let Some(group) = device.trusted_group.as_ref() {
        let credential_bytes = group.p2p_group_credential.len()
            + group.same_account_credential.len()
            + group.reserved_credential.len()
            + group.shared_account_credential.len();
        if credential_bytes > 48 * 1024 {
            bail!("Xiaomi trusted-group credentials are too large");
        }
    }
    Ok(())
}

/// Build the exact Xiaomi request created by the current
/// `RefreshRemoteAdvKey` -> `CreateAdvKeySyncFrame` path.
///
/// The nested `AdvKeyFrame` is present but empty. The receiver answers with its
/// local key; it does not import a key from this request.
pub fn build_adv_key_sync() -> Vec<u8> {
    SyncNetworkingFrame {
        command: SyncCommand::SyncDeviceInfo as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::Sync(SyncFrame {
            sync_type: SyncType::AdvKey as i32,
            frame: Some(sync_frame::Frame::AdvKey(AdvKeyFrame {
                adv_key: Vec::new(),
            })),
        })),
    }
    .encode_to_vec()
}

/// Build the exact Xiaomi reply created by `CreateReplyAdvKeySyncFrame`.
///
/// A zero result requires the responder's local key. Xiaomi omits the key for
/// non-zero results, so supplying one in that case is rejected rather than
/// silently producing an ambiguous payload.
pub fn build_adv_key_reply(
    result: i32,
    advertised_key: Option<&[u8; ADV_KEY_LEN]>,
) -> anyhow::Result<Vec<u8>> {
    let frame = match (result, advertised_key) {
        (0, Some(key)) => Some(reply_sync_frame::Frame::AdvKey(AdvKeyFrame {
            adv_key: key.to_vec(),
        })),
        (0, None) => bail!("successful Xiaomi adv-key reply requires a key"),
        (_, Some(_)) => bail!("failed Xiaomi adv-key reply must not contain a key"),
        (_, None) => None,
    };

    Ok(SyncNetworkingFrame {
        command: SyncCommand::ReplySyncDeviceInfo as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::Reply(ReplySyncFrame {
            result,
            sync_type: SyncType::AdvKey as i32,
            frame,
        })),
    }
    .encode_to_vec())
}

/// Decode only the canonical advertising-key request/reply shapes recovered
/// from Xiaomi's native implementation.
///
/// Re-encoding and comparing the bytes rejects duplicate fields, unknown fields,
/// non-canonical varints, unrelated oneof branches, and hidden data that a
/// permissive protobuf decoder would otherwise discard.
pub fn parse_adv_key_exchange(bytes: &[u8]) -> anyhow::Result<AdvKeyExchange> {
    if bytes.is_empty() || bytes.len() > MAX_ADV_SYNC_FRAME_LEN {
        bail!("Xiaomi sync frame length is invalid");
    }

    let decoded = SyncNetworkingFrame::decode(bytes).context("decode Xiaomi sync frame")?;
    if decoded.encode_to_vec() != bytes {
        bail!("Xiaomi sync frame is not canonical");
    }

    match (decoded.command, decoded.frame) {
        (
            command,
            Some(sync_networking_frame::Frame::Sync(SyncFrame {
                sync_type,
                frame: Some(sync_frame::Frame::AdvKey(frame)),
            })),
        ) if command == SyncCommand::SyncDeviceInfo as i32
            && sync_type == SyncType::AdvKey as i32 =>
        {
            if !frame.adv_key.is_empty() {
                bail!("Xiaomi adv-key request must contain an empty key frame");
            }
            Ok(AdvKeyExchange::Request)
        }
        (
            command,
            Some(sync_networking_frame::Frame::Reply(ReplySyncFrame {
                result: 0,
                sync_type,
                frame: Some(reply_sync_frame::Frame::AdvKey(frame)),
            })),
        ) if command == SyncCommand::ReplySyncDeviceInfo as i32
            && sync_type == SyncType::AdvKey as i32 =>
        {
            Ok(AdvKeyExchange::Reply {
                advertised_key: exact_key(frame.adv_key)?,
            })
        }
        (
            command,
            Some(sync_networking_frame::Frame::Reply(ReplySyncFrame {
                result,
                sync_type,
                frame: None,
            })),
        ) if command == SyncCommand::ReplySyncDeviceInfo as i32
            && sync_type == SyncType::AdvKey as i32
            && result != 0 =>
        {
            Ok(AdvKeyExchange::ReplyError { result })
        }
        _ => bail!("not a supported Xiaomi adv-key exchange frame"),
    }
}

/// Wrap MessageCenter topic-protocol bytes in Xiaomi's command-4
/// `SyncNetworkingFrame`.
pub fn build_message_center_sync(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    if data.is_empty() {
        bail!("Xiaomi MessageCenter data is empty");
    }
    if data.len() > MAX_MESSAGE_CENTER_DATA_LEN {
        bail!(
            "Xiaomi MessageCenter data is too large: {} bytes (max {})",
            data.len(),
            MAX_MESSAGE_CENTER_DATA_LEN
        );
    }

    Ok(SyncNetworkingFrame {
        command: SyncCommand::SyncMessageCenter as i32,
        unknown_2: 0,
        unknown_3: 0,
        unknown_4: 0,
        frame: Some(sync_networking_frame::Frame::MessageCenter(
            MessageCenterFrame {
                data: data.to_vec(),
            },
        )),
    }
    .encode_to_vec())
}

/// Parse only the canonical command-4 MessageCenter shape observed on Xiaomi's
/// authenticated logical channel.
///
/// Canonical re-encoding rejects unknown fields, duplicate fields, overlong
/// varints, unrelated oneof branches, and hidden bytes discarded by `prost`.
pub fn parse_message_center_sync(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_MESSAGE_CENTER_SYNC_FRAME_LEN {
        bail!("Xiaomi MessageCenter sync-frame length is invalid");
    }

    let decoded =
        SyncNetworkingFrame::decode(bytes).context("decode Xiaomi MessageCenter sync frame")?;
    if decoded.encode_to_vec() != bytes {
        bail!("Xiaomi MessageCenter sync frame is not canonical");
    }

    match (decoded.command, decoded.frame) {
        (
            command,
            Some(sync_networking_frame::Frame::MessageCenter(MessageCenterFrame { data })),
        ) if command == SyncCommand::SyncMessageCenter as i32 => {
            if data.is_empty() || data.len() > MAX_MESSAGE_CENTER_DATA_LEN {
                bail!("Xiaomi MessageCenter data length is invalid");
            }
            Ok(data)
        }
        _ => bail!("not a supported Xiaomi MessageCenter sync frame"),
    }
}

fn exact_key(bytes: Vec<u8>) -> anyhow::Result<[u8; ADV_KEY_LEN]> {
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Xiaomi advertising key has invalid length"))
}

/// Pure exchange helper for use at an already-authenticated and protected
/// transport boundary. No socket method is provided until that envelope is
/// confirmed byte-for-byte.
pub struct AdvKeyExchangeHandler;

impl AdvKeyExchangeHandler {
    pub fn build_request() -> Vec<u8> {
        build_adv_key_sync()
    }

    /// Validate a peer request and return a success reply containing our local
    /// key. Xiaomi's current receiver does not import the request's key; the
    /// requester learns the responder's key from this reply.
    pub fn respond(
        request_payload: &[u8],
        local_key: &[u8; ADV_KEY_LEN],
    ) -> anyhow::Result<Vec<u8>> {
        match parse_adv_key_exchange(request_payload)? {
            AdvKeyExchange::Request => build_adv_key_reply(0, Some(local_key)),
            _ => bail!("expected a Xiaomi adv-key sync request"),
        }
    }

    /// Extract the remote key from a successful reply without exposing it in
    /// diagnostics. Non-zero native result codes are surfaced numerically.
    pub fn accept_reply(reply_payload: &[u8]) -> anyhow::Result<[u8; ADV_KEY_LEN]> {
        match parse_adv_key_exchange(reply_payload)? {
            AdvKeyExchange::Reply { advertised_key } => Ok(advertised_key),
            AdvKeyExchange::ReplyError { result } => {
                bail!("Xiaomi adv-key synchronization failed with result {result}")
            }
            AdvKeyExchange::Request => bail!("expected a Xiaomi adv-key sync reply"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> [u8; ADV_KEY_LEN] {
        std::array::from_fn(|index| index as u8)
    }

    #[test]
    fn certificate_credential_matches_recovered_native_wire_shape() {
        let challenge = [0x11; CERTIFICATE_CHALLENGE_LEN];
        let certificate_der = [0x30, 0x01, 0x02];
        let signature_der = [0x30, 0x03];
        let encoded =
            encode_certificate_credential(&challenge, &certificate_der, &signature_der).unwrap();

        let mut expected = hex::decode("0803222b0a20").unwrap();
        expected.extend_from_slice(&challenge);
        expected.extend_from_slice(&hex::decode("12033001021a023003").unwrap());
        assert_eq!(encoded, expected);

        let decoded = CredentialFeatureFrame::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.credential_type, CERTIFICATE_CREDENTIAL_TYPE);
        match decoded.credential {
            Some(credential_feature_frame::Credential::Certificate(frame)) => {
                assert_eq!(frame.challenge, challenge);
                assert_eq!(frame.certificate_der, certificate_der);
                assert_eq!(frame.signature_der, signature_der);
            }
            None => panic!("expected certificate credential"),
        }
    }

    #[test]
    fn certificate_credential_rejects_invalid_material() {
        let challenge = [0x11; CERTIFICATE_CHALLENGE_LEN];
        assert!(encode_certificate_credential(&challenge[..31], &[1], &[2]).is_err());
        assert!(encode_certificate_credential(&challenge, &[], &[2]).is_err());
        assert!(encode_certificate_credential(&challenge, &[1], &[]).is_err());
    }

    #[test]
    fn request_matches_recovered_native_wire_bytes() {
        let expected = hex::decode("08012a0408021a00").unwrap();
        assert_eq!(build_adv_key_sync(), expected);
        assert!(matches!(
            parse_adv_key_exchange(&expected).unwrap(),
            AdvKeyExchange::Request
        ));
    }

    #[test]
    fn success_reply_matches_recovered_native_wire_bytes() {
        let key = key();
        let mut expected = hex::decode("08023226100222220a20").unwrap();
        expected.extend_from_slice(&key);
        assert_eq!(build_adv_key_reply(0, Some(&key)).unwrap(), expected);

        match parse_adv_key_exchange(&expected).unwrap() {
            AdvKeyExchange::Reply { advertised_key } => assert_eq!(advertised_key, key),
            _ => panic!("expected reply"),
        }
    }

    #[test]
    fn nonzero_reply_omits_key() {
        let bytes = build_adv_key_reply(7, None).unwrap();
        assert_eq!(hex::encode(&bytes), "0802320408071002");
        match parse_adv_key_exchange(&bytes).unwrap() {
            AdvKeyExchange::ReplyError { result } => assert_eq!(result, 7),
            _ => panic!("expected native error reply"),
        }
        assert!(build_adv_key_reply(0, None).is_err());
        assert!(build_adv_key_reply(7, Some(&key())).is_err());
    }

    #[test]
    fn responder_and_requester_helpers_round_trip() {
        let responder = [0x22; ADV_KEY_LEN];
        let request = AdvKeyExchangeHandler::build_request();
        let reply = AdvKeyExchangeHandler::respond(&request, &responder).unwrap();
        assert_eq!(
            AdvKeyExchangeHandler::accept_reply(&reply).unwrap(),
            responder
        );
    }

    #[test]
    fn rejects_wrong_type_case_and_key_length() {
        let wrong_type = SyncNetworkingFrame {
            command: SyncCommand::SyncDeviceInfo as i32,
            unknown_2: 0,
            unknown_3: 0,
            unknown_4: 0,
            frame: Some(sync_networking_frame::Frame::Sync(SyncFrame {
                sync_type: SyncType::DeviceInfo as i32,
                frame: Some(sync_frame::Frame::AdvKey(AdvKeyFrame {
                    adv_key: key().to_vec(),
                })),
            })),
        }
        .encode_to_vec();
        assert!(parse_adv_key_exchange(&wrong_type).is_err());

        let wrong_case = SyncNetworkingFrame {
            command: SyncCommand::SyncDeviceInfo as i32,
            unknown_2: 0,
            unknown_3: 0,
            unknown_4: 0,
            frame: Some(sync_networking_frame::Frame::Reply(ReplySyncFrame {
                result: 0,
                sync_type: SyncType::AdvKey as i32,
                frame: Some(reply_sync_frame::Frame::AdvKey(AdvKeyFrame {
                    adv_key: key().to_vec(),
                })),
            })),
        }
        .encode_to_vec();
        assert!(parse_adv_key_exchange(&wrong_case).is_err());

        let unexpected_request_key = [0x55; ADV_KEY_LEN];
        let bytes = SyncNetworkingFrame {
            command: SyncCommand::SyncDeviceInfo as i32,
            unknown_2: 0,
            unknown_3: 0,
            unknown_4: 0,
            frame: Some(sync_networking_frame::Frame::Sync(SyncFrame {
                sync_type: SyncType::AdvKey as i32,
                frame: Some(sync_frame::Frame::AdvKey(AdvKeyFrame {
                    adv_key: unexpected_request_key.to_vec(),
                })),
            })),
        }
        .encode_to_vec();
        assert!(parse_adv_key_exchange(&bytes).is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_noncanonical_encoding() {
        let mut unknown = build_adv_key_sync();
        unknown.extend_from_slice(&[0x48, 0x01]);
        assert!(parse_adv_key_exchange(&unknown).is_err());

        // command=1 encoded using an overlong varint.
        let mut noncanonical = build_adv_key_sync();
        noncanonical.splice(1..2, [0x81, 0x00]);
        assert!(parse_adv_key_exchange(&noncanonical).is_err());
    }

    #[test]
    fn message_center_wrapper_matches_observed_lengths_and_tags() {
        let mut topic_data = vec![0x00, 0x02, 0x25, 0x0B, 0xEC, 0x3C];
        topic_data.extend_from_slice(&[0; 60]);
        assert_eq!(topic_data.len(), 66);

        let encoded = build_message_center_sync(&topic_data).unwrap();
        assert_eq!(encoded.len(), 72);
        assert_eq!(&encoded[..6], &[0x08, 0x04, 0x42, 0x44, 0x0A, 0x42]);
        assert_eq!(&encoded[6..], topic_data);
        assert_eq!(parse_message_center_sync(&encoded).unwrap(), topic_data);
    }

    #[test]
    fn message_center_parser_rejects_wrong_shape_and_hidden_fields() {
        assert!(build_message_center_sync(&[]).is_err());
        assert!(build_message_center_sync(&vec![0; MAX_MESSAGE_CENTER_DATA_LEN + 1]).is_err());
        assert!(parse_message_center_sync(&build_adv_key_sync()).is_err());

        let mut unknown = build_message_center_sync(b"topic").unwrap();
        unknown.extend_from_slice(&[0x48, 0x01]);
        assert!(parse_message_center_sync(&unknown).is_err());

        let wrong_command = SyncNetworkingFrame {
            command: SyncCommand::ChangeNotify as i32,
            unknown_2: 0,
            unknown_3: 0,
            unknown_4: 0,
            frame: Some(sync_networking_frame::Frame::MessageCenter(
                MessageCenterFrame {
                    data: b"topic".to_vec(),
                },
            )),
        }
        .encode_to_vec();
        assert!(parse_message_center_sync(&wrong_command).is_err());
    }
}
