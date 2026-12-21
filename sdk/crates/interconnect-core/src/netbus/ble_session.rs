//! BLE 物理同步及逻辑负载封装；业务服务自行选择超时、介质与路由。

use prost::Message;
use std::borrow::Cow;

/// 线路标识优先，其次证书短 ID；未登记时使用宿主注入的广播短 ID。
pub fn resolve_local_short_id(wire_id: Option<&str>, cert_did: Option<&str>, fallback: [u8;4]) -> String {
    use super::peer::ShortDeviceId;
    wire_id.and_then(ShortDeviceId::from_hex)
        .or_else(|| cert_did.and_then(ShortDeviceId::from_cert_did))
        .map(|id| id.to_string()).unwrap_or_else(|| hex::encode_upper(fallback))
}

use crate::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::auth::d2d_cipher::DirectionalD2dKeys;
use crate::identity::cert_enrol::DeviceIdentity;
use crate::wire::{
    logical_channel::{decode_connected_payload, decode_connected_raw_payload_v2},
    netbus_frame::{
        auth_handshake_inner_frame, decode_phys_reuse_payload_v2, AuthHandshakeFrame, DeviceInfo,
        LogiConnInnerFrame, LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions,
        PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
    },
    trans_packet::decode_trans_packet,
};

/// 一次 BLE 会话的同账号认证状态。调用方负责发送认证回复与后续业务请求，
/// 以及在认证成功的业务请求发出后安装协商出的线路密钥。
pub struct BleAuthentication {
    identity: Option<DeviceIdentity>,
    handshake: Option<SameAccountClientHandshake>,
    pub active_keys: Option<DirectionalD2dKeys>,
    pub peer_key_index: u32,
}

/// 两条 BLE 业务路由都使用相同的 MessageCenter 握手字段；认证后重发时需要确认。
pub fn message_center_request(further_confirm: bool) -> LogiConnInnerFrame {
    use crate::wire::netbus_frame::{request_inner_frame, LogiConnRequestFrame};
    request_inner_frame(LogiConnRequestFrame {
        further_confirm,
        service_name: "00150323".into(),
        private_data: Vec::new(),
        trust_level: 0x10,
        timeout: 10_000,
        request_conn_type: 2,
        field7_enabled: true,
        options: Vec::new(),
    })
}

/// 认证回复沿收到的逻辑连接返回；初次 SyncInfo 可能尚未分配双方逻辑 ID。
pub fn reply_route(
    frame: &crate::wire::netbus_frame::LogiConnFrame,
    message_center: bool,
    service_local_id: u8,
) -> (u8, u8, u32) {
    let local = if message_center {
        1
    } else if frame.remote_id != 0 {
        frame.remote_id as u8
    } else {
        service_local_id
    };
    (local, (frame.local_id as u8).max(1), frame.logi_conn_id)
}

pub fn encode_networking_packet(
    dest_id: u8,
    body: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    use crate::wire::{
        logical_channel::{
            encode_connected_module_payload_v2, encode_typed_module_payload, PayloadModule,
        },
        netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        trans_packet::encode_trans_packet,
    };
    let module = encode_typed_module_payload(PayloadModule::Networking, body)?;
    let connected = encode_connected_module_payload_v2(dest_id, &module, keys)?;
    encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)
}

/// 按 Channel SDK 的外层协议类型解码响应，不混用两种不同的字段布局。
pub fn decode_proxy_response(protocol_type: u8, payload: &[u8]) -> anyhow::Result<(u32, Vec<u8>)> {
    use crate::channel_rpc::{
        ResponseOfCreateProxyChannel, ResponseOfPeerPort,
        CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    };
    let (channel_id, key) = match protocol_type {
        CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL => {
            let response = ResponseOfCreateProxyChannel::decode(payload)?;
            // 手机代理响应字段 4 为 1 时仍可成功打开，不能按 PeerPort 的状态字段解释。
            (response.server_channel_id, response.user_security_key)
        }
        CHANNEL_PROTOCOL_RESPONSE_PEER_PORT => {
            let response = ResponseOfPeerPort::decode(payload)?;
            anyhow::ensure!(
                response.status == 0,
                "phone rejected peer port (status {})",
                response.status
            );
            (response.server_channel_id, response.user_security_key)
        }
        _ => anyhow::bail!("unexpected Channel SDK response type"),
    };
    anyhow::ensure!(
        channel_id != 0,
        "phone did not establish a valid proxy channel"
    );
    Ok((channel_id, key))
}

impl BleAuthentication {
    pub fn new(
        identity: Option<DeviceIdentity>,
        keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
    ) -> Self {
        let handshake = Self::create_handshake(identity.as_ref());
        Self {
            identity,
            handshake,
            active_keys: keys.cloned(),
            peer_key_index: peer_key_index.unwrap_or(1),
        }
    }

    fn create_handshake(identity: Option<&DeviceIdentity>) -> Option<SameAccountClientHandshake> {
        identity.and_then(|id| SameAccountClientHandshake::new(id.clone(), Vec::new(), None).ok())
    }

    pub fn not_started(&self) -> bool {
        self.handshake
            .as_ref()
            .is_none_or(|hs| hs.phase() == SameAccountClientPhase::NotStarted)
    }

    pub fn has_handshake(&self) -> bool {
        self.handshake.is_some()
    }

    /// 首次投屏同步可内联认证首包，其他业务等待对端 SyncInfo 再开始。
    pub fn start_payload(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.handshake.as_mut().map(|hs| hs.start()).transpose()
    }

    /// 既有业务对重复 SyncInfo 的处理不同：剪贴板保持进行中的认证，其他服务允许重建。
    pub fn start_from_sync(&mut self, restart: bool) -> Option<LogiConnInnerFrame> {
        if restart
            && self
                .handshake
                .as_ref()
                .is_none_or(|hs| hs.phase() != SameAccountClientPhase::NotStarted)
        {
            self.handshake = Self::create_handshake(self.identity.as_ref());
        }
        if !self.not_started() {
            return None;
        }
        self.start_payload()
            .ok()
            .flatten()
            .map(|data| auth_handshake_inner_frame(AuthHandshakeFrame { key_index: 1, data }))
    }

    pub fn receive(&mut self, auth: &AuthHandshakeFrame) -> Option<LogiConnInnerFrame> {
        if auth.key_index != 0 {
            self.peer_key_index = auth.key_index;
        }
        let data = self
            .handshake
            .as_mut()?
            .handle_server_payload(&auth.data)
            .ok()??;
        Some(auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.peer_key_index,
            data,
        }))
    }

    pub fn completed_key(&self) -> Option<[u8; 32]> {
        let hs = self.handshake.as_ref()?;
        if hs.phase() == SameAccountClientPhase::Complete {
            hs.session_key().copied()
        } else {
            None
        }
    }

    /// 仅返回已完成同账号证书认证的对端，不返回中途交换的展示属性。
    pub fn completed_peer(&self) -> Option<&crate::identity::x509::VerifiedXiaomiPeer> {
        self.handshake.as_ref()?.peer()
    }

    /// 某些 BLE 线路需在初始 SyncInfo 的私有数据内携带首个证书认证包，而不是等待对端触发认证。
    /// 返回 None 表示没有本机认证上下文；是否选择该兼容引导方式由调用方决定。
    pub fn initial_auth_sync_info(&mut self, timeout: u32, trust_level: u32, service: String, account_uid: &str)
        -> anyhow::Result<Option<LogiConnSyncInfoFrame>> {
        let Some(auth) = self.start_payload()? else { return Ok(None); };
        let field8_unknown = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 1, data: auth,
        }))?;
        Ok(Some(LogiConnSyncInfoFrame { timeout, trust_level, device_key: 0, service_name: service,
            uid_feature: UidFeatureInfo::for_account_uid(account_uid).ok(), encrypted_cred: Vec::new(),
            field7_unknown: 0, field8_unknown }))
    }
}

/// 旧中心角色允许没有完整快连材料时由对端发起证书认证；不生成半有效的加密 SyncInfo。
#[allow(clippy::too_many_arguments)]
pub fn optional_encrypted_sync_info(timeout: u32, trust_level: u32, service_name: String, request: &[u8],
    keys: Option<&DirectionalD2dKeys>, peer_key_index: Option<u32>, local_credential: Option<&(String, Vec<u8>)>,
) -> anyhow::Result<Option<LogiConnSyncInfoFrame>> {
    match (keys, peer_key_index, local_credential) {
        (Some(keys), Some(index), Some((uid, credential))) => Ok(Some(encrypted_sync_info(
            timeout, trust_level, service_name, index, keys, uid, credential, request,
        )?)),
        _ => Ok(None),
    }
}

/// 已有业务在设备信息交换之前使用的 BLE 物理引导封装。只提供线路字节，
/// 不管理业务握手超时，也不将物理应答视为业务认证成功。
pub struct BlePhysicalBootstrap {
    request: PhysConnSyncDeviceInfoRequestFrame,
    uid_feature: Vec<u8>,
}

impl BlePhysicalBootstrap {
    pub fn new(device_id: String, device_name: &str, account_uid: Option<&str>, private_data: Vec<u8>,
        include_p2p: bool, wifi_capabilities: u32) -> Self {
        let uid = account_uid.filter(|uid| !uid.is_empty());
        let uid_hash_hex = uid.map(|uid| hex::encode_upper(crate::identity::profile::account_hash_for_uid(uid))).unwrap_or_default();
        let uid_feature = uid.and_then(|uid| UidFeatureInfo::for_account_uid(uid).ok())
            .map(|feature| feature.encode_to_vec()).unwrap_or_default();
        Self { request: physical_sync_request(device_id, device_name, uid_hash_hex, private_data, include_p2p, wifi_capabilities), uid_feature }
    }

    pub fn sync_packet(self) -> anyhow::Result<Vec<u8>> {
        use crate::wire::{netbus_frame::{build_miconnect_physical_sync_request, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL}, trans_packet::encode_trans_packet};
        let frame = build_miconnect_physical_sync_request(1, self.request)?;
        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &frame)
    }

    /// 复用相同物理设备属性生成 UpdateDeviceInfo；需要此额外通知的线路由调用方选择发送时机。
    pub fn device_update_packet(&self) -> anyhow::Result<Option<Vec<u8>>> {
        use crate::wire::{netbus_frame::{MiConnectFrame, MiConnectVersion, V0Frame, PhysConnFrame,
            PhysConnFrameType, phys_conn_frame, PhysConnUpdateDeviceInfoFrame, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL}, trans_packet::encode_trans_packet};
        // 线路规范要求 UpdateDeviceInfo 的账号扩展非空；没有账号时仅保留初始物理同步。
        if self.uid_feature.is_empty() { return Ok(None); }
        let Some(device_info) = self.request.device_info.clone() else { return Ok(None); };
        let frame = MiConnectFrame { version: MiConnectVersion::V0 as i32, frame_v0: Some(V0Frame {
            logi_conn_frames: Vec::new(), phys_conn_frame: Some(PhysConnFrame {
                phys_conn_id: 1, frame_type: PhysConnFrameType::UpdateDeviceInfo as i32,
                frame: Some(phys_conn_frame::Frame::UpdateDeviceInfo(PhysConnUpdateDeviceInfoFrame {
                    device_info: Some(device_info), field3_unknown: self.uid_feature.clone(),
                })),
            }),
        }) };
        Ok(Some(encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &frame.encode_to_vec())?))
    }
}

pub fn physical_sync_request(
    device_id: String,
    device_name: &str,
    uid_hash_hex: String,
    conn_private_data: Vec<u8>,
    include_p2p: bool,
    wifi_capabilities: u32,
) -> PhysConnSyncDeviceInfoRequestFrame {
    let media = if include_p2p {
        &[2, 128, 32][..]
    } else {
        &[2, 128][..]
    };
    PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        device_info: Some(DeviceInfo {
            field1_unknown: 0,
            device_id,
            has_temp_device_id: !uid_hash_hex.is_empty(),
            temp_device_id: uid_hash_hex,
            device_type: 4,
            device_name: device_name.to_owned(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            wifi_capabilities: Some(WifiCapabilites {
                value: wifi_capabilities,
            }),
            field11_unknown: None,
            field12_unknown: None,
            field13_unknown: 0,
            field14_unknown: 0,
            field15_unknown: String::new(),
            field16_unknown: String::new(),
        }),
        local_medium_type: 2,
        conn_private_data,
        request_medium_group: 2,
        network_infos: media
            .iter()
            .map(|&medium_type| NetworkInfo {
                medium_type,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            })
            .collect(),
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    }
}

pub fn encrypted_sync_info(
    timeout: u32,
    trust_level: u32,
    service_name: String,
    key_idx: u32,
    keys: &DirectionalD2dKeys,
    account_uid: &str,
    credential: &[u8],
    request: &[u8],
) -> anyhow::Result<LogiConnSyncInfoFrame> {
    Ok(LogiConnSyncInfoFrame {
        timeout,
        trust_level,
        device_key: key_idx,
        service_name,
        uid_feature: UidFeatureInfo::for_account_uid(account_uid).ok(),
        encrypted_cred: keys.seal_outbound(credential)?,
        field7_unknown: 0,
        field8_unknown: keys.seal_outbound(request)?,
    })
}

/// 不同线路封装的兼容解包顺序，由调用方根据协商协议选择。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BlePayloadMode {
    LegacyInitial,
    Channel,
    RawCompatible,
}

impl BlePayloadMode {
    pub fn unwrap(self, raw: &[u8]) -> &[u8] {
        if self != Self::LegacyInitial {
            if let Ok(packet) = decode_trans_packet(raw) {
                return packet.payload;
            }
        }
        if raw.len() >= 4 && (raw[1] == 0x04 || raw[0] == 0x09 || raw[0] == 0x11) {
            return &raw[4..];
        }
        if self == Self::RawCompatible {
            raw
        } else {
            crate::channel_rpc::unwrap_packet_bytes(raw).unwrap_or(raw)
        }
    }

    pub fn connected_payload<'a>(
        self,
        payload: &'a [u8],
        keys: Option<&DirectionalD2dKeys>,
    ) -> Cow<'a, [u8]> {
        if let Ok((_dest, false, user_data)) = decode_phys_reuse_payload_v2(payload) {
            return Cow::Borrowed(user_data);
        }
        if let Some(keys) = keys {
            let decoded = decode_connected_raw_payload_v2(payload, keys).or_else(|err| {
                if self == Self::RawCompatible {
                    decode_connected_payload(payload, keys)
                } else {
                    Err(err)
                }
            });
            if let Ok((_dest, plaintext)) = decoded {
                return Cow::Owned(plaintext);
            }
        }
        Cow::Borrowed(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_bootstrap_preserves_device_fields_and_account_feature() {
        use crate::wire::netbus_frame::{decode_miconnect_frame, phys_conn_frame, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL};
        let account = "fixture-account";
        let bootstrap = BlePhysicalBootstrap::new("1234ABCD".into(), "测试设备", Some(account), vec![1, 2], true, 0x31);
        let update = bootstrap.device_update_packet().unwrap().unwrap();
        let sync = bootstrap.sync_packet().unwrap();
        let read_physical = |packet: &[u8]| {
            let packet = decode_trans_packet(packet).unwrap();
            assert_eq!(packet.data_type, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL);
            decode_miconnect_frame(packet.payload).unwrap().frame_v0.unwrap().phys_conn_frame.unwrap()
        };
        let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(sync)) = read_physical(&sync).frame else { panic!("缺少物理同步请求"); };
        let Some(phys_conn_frame::Frame::UpdateDeviceInfo(update)) = read_physical(&update).frame else { panic!("缺少设备信息更新"); };
        assert!(sync.device_info == update.device_info);
        assert_eq!(sync.conn_private_data, vec![1, 2]);
        assert_eq!(sync.network_infos.into_iter().map(|network| network.medium_type).collect::<Vec<_>>(), [2, 128, 32]);
        assert_eq!(sync.device_info.unwrap().temp_device_id, hex::encode_upper(crate::identity::profile::account_hash_for_uid(account)));
        assert!(UidFeatureInfo::decode(update.field3_unknown.as_slice()).unwrap().matches_account_uid(account));
        let bootstrap = BlePhysicalBootstrap::new("1234ABCD".into(), "测试设备", None, vec![], false, 0);
        assert!(bootstrap.device_update_packet().unwrap().is_none());
    }

    #[test]
    fn optional_quick_and_inline_certificate_bootstrap_keep_distinct_shapes() {
        use crate::wire::netbus_frame::{decode_logi_conn_inner_frame, encode_logi_conn_inner_frame, logi_conn_inner_frame::Frame};
        let request = encode_logi_conn_inner_frame(&message_center_request(false)).unwrap();
        let key = DirectionalD2dKeys::from_shared_session_key([7; 32]);
        let credential = ("fixture-account".into(), b"fixture-credential".to_vec());
        assert!(optional_encrypted_sync_info(10_000, 0x10, "00150323".into(), &request, Some(&key), None, Some(&credential)).unwrap().is_none());
        let quick = optional_encrypted_sync_info(15_000, 0x30, "fixture.service".into(), &request, Some(&key), Some(13), Some(&credential)).unwrap().unwrap();
        assert_eq!((quick.timeout, quick.trust_level, quick.device_key), (15_000, 0x30, 13));
        assert_eq!(quick.service_name, "fixture.service");
        assert_eq!(key.open_inbound(&quick.encrypted_cred).unwrap(), credential.1);
        assert_eq!(key.open_inbound(&quick.field8_unknown).unwrap(), request);
        let mut absent = BleAuthentication::new(None, None, None);
        assert!(absent.initial_auth_sync_info(20_000, 0x10, "00150323".into(), &credential.0).unwrap().is_none());
        let (_, identity) = crate::identity::cert_enrol::local_test_identity::TestAuthority::new().identity(&credential.0);
        let mut auth = BleAuthentication::new(Some(identity), None, None);
        let inline = auth.initial_auth_sync_info(20_000, 0x10, "00150323".into(), &credential.0).unwrap().unwrap();
        assert_eq!((inline.timeout, inline.trust_level, inline.device_key), (20_000, 0x10, 0));
        assert!(inline.encrypted_cred.is_empty());
        assert!(matches!(decode_logi_conn_inner_frame(&inline.field8_unknown).unwrap().frame, Some(Frame::AuthHandshake(auth)) if auth.key_index == 1 && !auth.data.is_empty()));
        assert!(auth.completed_peer().is_none());
    }

    #[test]
    fn medium_list_preserves_service_policy() {
        for (p2p, expected) in [(false, vec![2, 128]), (true, vec![2, 128, 32])] {
            let request = physical_sync_request(
                "1234ABCD".into(),
                "测试电脑",
                String::new(),
                vec![1, 2],
                p2p,
                crate::wire::netbus_frame::WIFI_CAPABILITIES_BASE,
            );
            assert_eq!(request.local_medium_type, 2);
            assert_eq!(
                request
                    .network_infos
                    .iter()
                    .map(|n| n.medium_type)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(request.device_info.unwrap().device_type, 4);
            assert_eq!(request.conn_private_data, vec![1, 2]);
        }
    }
}
