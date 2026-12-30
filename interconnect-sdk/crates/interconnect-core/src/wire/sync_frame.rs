//! 小米 `SyncNetworkingFrame` 编解码，用于受信任 `adv_key` 交换与 MessageCenter 投递。
//!
//! MessageCenter 广播密钥是独立生成的 32 字节随机 AES 密钥，仅在完成证书背书的
//! 同账号握手之后交换，不得由账号标识派生或替换为 Auth/AccountPair 会话密钥。
//!
//! 本模块刻意止步于已认证传输边界：仅构造并校验小米置于受保护通道内的 protobuf 载荷，
//! 不涉入外层 NetBus 会话密钥封套的成帧细节。

use anyhow::{bail, Context};
use prost::{Enumeration, Message, Oneof};
use rand::Rng;

use crate::identity::cert_enrol::DeviceIdentity;

pub use crate::auth::adv_key_store::ADV_KEY_LEN;
pub const SAME_ACCOUNT_TRUSTED_TYPE: u32 = 1;
pub(crate) const CERTIFICATE_CREDENTIAL_TYPE: i32 = 3;
pub(crate) const CERTIFICATE_CHALLENGE_LEN: usize = 32;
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

/// 受信任设备通告中嵌套的业务服务条目。
///
/// 还原自 HyperOS 手机端实时设备信息交换（42 条记录）：
/// `{1: service_name, 2: package_name, 3: service_data, 4: optional flag}`。
/// 接收端手机将其并入本地设备映射；`UniversalClipboardService` 仅向包含正确包名
/// （PC 为 `pcmanager`）下 `universalClipboard` 服务的设备同步剪贴板。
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

impl From<crate::domain::service::BusinessServiceInfo> for BusinessServiceInfoFrame {
    fn from(value: crate::domain::service::BusinessServiceInfo) -> Self {
        Self {
            service_name: value.service_name,
            package_name: value.package_name,
            service_data: value.service_data,
            flag: value.flag,
            customized_app_name: value.customized_app_name,
        }
    }
}

impl crate::domain::metadata::PeerMetadata {
    /// 从已验证的线路身份提取展示属性，不向 SDK 消费者暴露原始报文。
    pub(crate) fn from_device_info(verified_device_type: u32, frame: &TrustedDeviceInfoFrame) -> Self {
        use crate::domain::{peer::ShortDeviceId, service::BusinessServiceInfo};
        use std::net::{IpAddr, SocketAddr};
        let sanitize = |value: &str| value.trim().chars().filter(|ch| !ch.is_control()).take(128).collect::<String>();
        let advertised_device_id = ShortDeviceId::from_hex(&frame.device_id_short)
            .or_else(|| ShortDeviceId::from_hex(&frame.device_id)).map(|id| id.to_string());
        let wlan_endpoint = frame.ip.parse::<IpAddr>().ok().zip(u16::try_from(frame.kcp_port).ok())
            .filter(|(ip, port)| !ip.is_unspecified() && !ip.is_multicast() && *port != 0)
            .map(|(ip, port)| SocketAddr::new(ip, port));
        let mirror_support_screen_from = frame.business_services.iter().any(|service| {
            let bare = service.service_name.trim().rsplit(':').next().unwrap_or("");
            let pkg = service.package_name.trim();
            bare == "cast"
                && (pkg.is_empty() || pkg == "com.xiaomi.mirror")
                && service.service_data.get(3).is_some_and(|b| (b & 0x40) != 0)
        });
        Self {
            advertised_device_id,
            device_name: sanitize(&frame.device_name),
            device_type: verified_device_type,
            model_name: sanitize(&frame.model_name),
            market_name: sanitize(&frame.market_name),
            lyra_version: sanitize(&frame.lyra_version),
            ssid: sanitize(&frame.ssid),
            screen_state: Some(frame.screen_state),
            wlan_endpoint,
            business_services: frame.business_services.iter().filter_map(|service| {
                let service_name = sanitize(&service.service_name);
                if service_name.is_empty() { return None; }
                Some(BusinessServiceInfo {
                    service_name,
                    package_name: sanitize(&service.package_name),
                    flag: service.flag,
                    ..Default::default()
                })
            }).collect(),
            mirror_support_screen_from,
        }
    }
}


/// 随受信任设备通告附带的凭据特征集合。
///
/// 四个凭据槽位均为小米 `DeviceGroupManager` 生成的二进制 protobuf 块；由于原生
/// 序列化器不保证 UTF-8 且证书凭据含二进制签名，此处统一建模为字节数组。
/// `trusted_types` 为已填充槽位对应的位掩码（`1` 同账号，`2` 对等组，`8` 共享账号）。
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

/// 嵌套在 `CredFeature` oneof tag 4 中的小米证书凭据。
///
/// 三个字段在原生 protobuf 中虽声明为 `string`，但内容均为二进制（随机挑战、DER 证书、
/// DER ECDSA 签名），不保证为 UTF-8，因此刻意以字节数组表示。
#[derive(Clone, PartialEq, Message)]
pub struct CertificateCredentialFrame {
    #[prost(bytes = "vec", tag = "1")]
    pub challenge: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub certificate_der: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub signature_der: Vec<u8>,
}

/// 证书背书同账号信任所用小米 `CredFeature` 的最小还原结构。
/// 原生枚举值 3 对应证书凭据，oneof tag 4 携带 `CertificateCredentialFrame`。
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

/// 解码 `CredentialFeatureFrame` 并校验 `credential_type` 为 1（非空 `psk_credential`）、
/// 2（非空 `pub_key_credential`）或 3（有效证书凭据）。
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

/// 构造小米写入 `TrustedGroupInfoFrame.same_account_credential` 的证书凭据。
///
/// 原生 Lyra 生成 32 字节随机挑战，以已签发的 level-3 P-256 私钥对其 SHA-256 摘要
/// 签名，并附带 DER 编码的 level-3 证书；接收端据此校验签名、level-2 签发链及成对同账号主体。
pub fn build_same_account_certificate_credential(
    identity: &DeviceIdentity,
) -> anyhow::Result<Vec<u8>> {
    let mut challenge = [0_u8; CERTIFICATE_CHALLENGE_LEN];
    rand::rng().fill_bytes(&mut challenge);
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

/// 还原自小米原生 `TrustedDeviceInfoFrame::_InternalSerialize` 的逐字节字段布局。
///
/// 字段名保留原生语义；可选与重复字段默认缺省或为空，与 protobuf 生成代码行为一致。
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
    /// 对端 `DevRepo` 中记录的「当前在线介质集合」（并非本机支持能力掩码）。
    ///
    /// 小米原生 `micontinuity_sdk` 在 `SyncDeviceInfo` / `ReplySyncDeviceInfo` 中恒发 `0`，
    /// 由接收方按真实传输连接追加实际在线介质；仅 `ChangeNotify(change_type = 7)` 下线帧用于指定驱逐掩码。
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
    // 字段存在性本身具有语义：显式存在的空消息代表两个布尔字段均为 false（合法的息屏更新）。
    #[prost(message, optional, tag = "1")]
    pub screen_state: Option<ScreenStateFrame>,
    #[prost(bytes = "vec", tag = "2")]
    pub name_change: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub service_info: Vec<u8>,
    #[prost(bytes = "vec", repeated, tag = "4")]
    pub props: Vec<Vec<u8>>,
    #[prost(bytes = "vec", tag = "5")]
    pub online_code: Vec<u8>,
}

/// 组网 `ChangeNotify` 携带的屏幕亮灭与锁屏状态。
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
    ScreenState { state: i32 },
    NameChange(String),
    ServiceInfo { service_name: String, is_online: bool },
    DeviceInfo(TrustedDeviceInfoFrame),
    Raw { command: i32 },
}

pub fn parse_change_notify(bytes: &[u8]) -> anyhow::Result<ParsedChangeNotification> {
    if let Ok(outer) = DeviceChangeNotifyOuterWireFrame::decode(bytes) {
        if outer.command == SyncCommand::ChangeNotify as i32 {
            if let Some(inner) = outer.change_notify {
                // HyperOS 在 `change_type = 4` 时将 `ScreenState` 枚举放在嵌套字段 7，
                // 而非字段 1 的一对布尔值。
                if inner.change_type == 4 {
                    if let Some(screen) = inner.screen_state {
                        return Ok(ParsedChangeNotification::ScreenState { state: screen.state });
                    }
                }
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
    if let Some(ss) = frame.screen_state {
        use crate::domain::screen_state;
        return Ok(ParsedChangeNotification::ScreenState {
            state: if ss.is_screen_on { screen_state::ON } else { screen_state::OFF },
        });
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

/// 还原的外层 protobuf。字段 2–4 已确认为标量 varint，但 `adv_key` 路径不使用其语义，保持为 0。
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

/// 经严格校验的广播密钥交换载荷。
///
/// 本类型刻意不实现 `Debug`，避免断言或日志意外泄露实时广播密钥。
#[derive(Clone, PartialEq, Eq)]
pub enum AdvKeyExchange {
    /// 小米当前 `RefreshRemoteAdvKey` 调用点发送空的 `AdvKeyFrame`；请求方不暴露自身密钥。
    Request,
    Reply {
        advertised_key: [u8; ADV_KEY_LEN],
    },
    ReplyError {
        result: i32,
    },
}

/// command 1/2 传输的受信任设备请求/响应。
///
/// 因包含账号标识、设备标识与凭据材料，本类型刻意不实现 `Debug`。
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

/// 构造小米 command-1 / sync-type-1 受信任设备通告。
pub fn build_device_info_sync(device: TrustedDeviceInfoFrame) -> anyhow::Result<Vec<u8>> {
    validate_outgoing_online_device_info(&device)?;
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
    #[prost(message, optional, tag = "7")]
    pub screen_state: Option<ScreenStateValueFrame>,
}

/// 与 `TrustedDeviceInfoFrame` 字段 16 共用的整型 `ScreenState` 值。
#[derive(Clone, PartialEq, Message)]
struct ScreenStateValueFrame {
    #[prost(int32, tag = "1")]
    pub state: i32,
}

#[derive(Clone, PartialEq, Message)]
struct DeviceChangeNotifyOuterWireFrame {
    #[prost(int32, tag = "1")]
    pub command: i32,
    #[prost(message, optional, tag = "7")]
    pub change_notify: Option<DeviceChangeNotifyInnerWireFrame>,
}

/// 构造 command-3 `ChangeNotifyFrame`（`change_type = 7`，下线通知），驱逐对端
/// `RepoImpl` `DeviceMap` 中缓存的 `TrustedDeviceInfoInner`，使紧随其后的
/// `build_device_info_sync` 写入包含最新 `device_type` 的全新记录。
pub fn build_device_offline_notify(device: &TrustedDeviceInfoFrame) -> anyhow::Result<Vec<u8>> {
    validate_outgoing_device_info(device)?;
    let mut dev = device.clone();
    // 本机设备快照的 `medium_types` 恒为 0；下线驱逐帧统一携带全量近场介质掩码（WLAN/P2P/BLE），
    // 以兼容旧版 HyperOS 按报文掩码清理缓存（新版 `micontinuity_sdk` 会直接移除 `DevRepo` 已缓存的全部介质）。
    dev.medium_types = 256 | 128 | 32 | 2;
    Ok(DeviceChangeNotifyOuterWireFrame {
        command: SyncCommand::ChangeNotify as i32,
        change_notify: Some(DeviceChangeNotifyInnerWireFrame {
            change_type: 7,
            device_id: device.device_id_short.clone(),
            dev: Some(dev),
            screen_state: None,
        }),
    }
    .encode_to_vec())
}

/// 构造小米 command-2 / sync-type-1 受信任设备响应。
pub fn build_device_info_reply(
    result: i32,
    device: Option<TrustedDeviceInfoFrame>,
) -> anyhow::Result<Vec<u8>> {
    if result == 0 {
        let value = device.as_ref().ok_or_else(|| {
            anyhow::anyhow!("successful trusted-device reply requires device info")
        })?;
        validate_outgoing_online_device_info(value)?;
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

/// 解析 command-1/2 受信任设备同步帧。
///
/// 与 AdvKey 和 MessageCenter 解析器不同，此处不要求规范重编码一致性：手机新版本可能
/// 追加超出已还原 schema 的字段，`prost` 会按前向兼容策略跳过这些未知字段。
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

/// 校验出站 `SyncDeviceInfo` / `ReplySyncDeviceInfo` 载荷。
///
/// 对端 `FromPb` 会把非零 `medium_types` 直接 OR 进 `DevRepo` 的在线介质集合；
/// 若本端写入未实际建链的 `BLE`（2）或 `WIFI_P2P`（32），WLAN 断开后对端无法清空
/// `medium_types_`，导致本设备永久滞留为 `non_wlan` 幽灵在线态。
fn validate_outgoing_online_device_info(device: &TrustedDeviceInfoFrame) -> anyhow::Result<()> {
    validate_outgoing_device_info(device)?;
    if device.medium_types != 0 {
        bail!(
            "Xiaomi trusted-device sync frame must set medium_types=0 (got {})",
            device.medium_types
        );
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

/// 构造当前 `RefreshRemoteAdvKey` -> `CreateAdvKeySyncFrame` 路径产生的标准请求。
///
/// 嵌套的 `AdvKeyFrame` 存在但内容为空；接收方应答自身本地密钥，不从请求中导入密钥。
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

/// 构造 `CreateReplyAdvKeySyncFrame` 产生的标准响应。
///
/// `result == 0` 时必须携带响应方本地密钥；非零结果时小米省略密钥，传入密钥将被拒绝
/// 以避免产生歧义载荷。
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

/// 仅解码从小米原生实现还原的规范编码广播密钥请求/响应形态。
///
/// 通过重编码并逐字节比对，拒绝重复字段、未知字段、非规范 varint、无关 oneof 分支
/// 以及宽松解码器会默默丢弃的隐藏数据。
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

/// 将 MessageCenter 主题协议字节封装为小米 command-4 `SyncNetworkingFrame`。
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

/// 仅解析小米已认证逻辑通道上观测到的规范编码 command-4 MessageCenter 形态。
///
/// 规范重编码校验用于拒绝未知字段、重复字段、超长 varint、无关 oneof 分支及被
/// `prost` 静默丢弃的隐藏字节。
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

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_local_device_info() -> TrustedDeviceInfoFrame {
        TrustedDeviceInfoFrame {
            device_name: "Demo-PC".to_owned(),
            device_type: 4,
            device_id: "CAFEBABE".to_owned(),
            device_id_short: "DEADBEEF".to_owned(),
            build_region: "cn".to_owned(),
            adv_key: vec![0xAB; ADV_KEY_LEN],
            medium_types: 0,
            ..Default::default()
        }
    }

    #[test]
    fn sync_and_reply_reject_nonzero_medium_types() {
        let mut missing_adv_key = valid_local_device_info();
        missing_adv_key.adv_key.clear();
        assert!(
            build_device_info_sync(missing_adv_key).is_err(),
            "缺少 32 字节 AdvKey 的设备宣告必须被编码器拒绝"
        );

        for bad_medium in [2, 32, 128, 128 | 2, 128 | 32 | 2] {
            let mut frame = valid_local_device_info();
            frame.medium_types = bad_medium;
            assert!(
                build_device_info_sync(frame.clone()).is_err(),
                "build_device_info_sync 必须拒绝非零 medium_types={bad_medium}"
            );
            assert!(
                build_device_info_reply(0, Some(frame)).is_err(),
                "build_device_info_reply 必须拒绝非零 medium_types={bad_medium}"
            );
        }
    }

    #[test]
    fn sync_and_reply_accept_zero_medium_types_and_round_trip() {
        let frame = valid_local_device_info();
        let sync_wire = build_device_info_sync(frame.clone()).expect("encode SyncDeviceInfo");
        match parse_device_info_exchange(&sync_wire).expect("decode SyncDeviceInfo") {
            DeviceInfoExchange::Request { device } => assert_eq!(device.medium_types, 0),
            _ => panic!("expected DeviceInfoExchange::Request"),
        }

        let reply_wire = build_device_info_reply(0, Some(frame)).expect("encode ReplySyncDeviceInfo");
        match parse_device_info_exchange(&reply_wire).expect("decode ReplySyncDeviceInfo") {
            DeviceInfoExchange::Reply {
                result: 0,
                device: Some(device),
            } => assert_eq!(device.medium_types, 0),
            _ => panic!("expected DeviceInfoExchange::Reply"),
        }
    }

    #[test]
    fn offline_notify_encodes_change_type_7_with_full_eviction_mask() {
        let frame = valid_local_device_info();
        let wire = build_device_offline_notify(&frame).expect("encode offline notify");
        let decoded = DeviceChangeNotifyOuterWireFrame::decode(wire.as_slice())
            .expect("decode offline notify");
        assert_eq!(decoded.command, SyncCommand::ChangeNotify as i32);
        let notify = decoded.change_notify.expect("change_notify payload");
        assert_eq!(notify.change_type, 7);
        assert_eq!(notify.device_id, "DEADBEEF");
        let dev = notify.dev.expect("inner device");
        assert_eq!(dev.medium_types, 256 | 128 | 32 | 2);
    }
}



