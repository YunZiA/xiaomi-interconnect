//! 已认证逻辑子路由的通用线路封装，具体服务准入由 Registry 管理。

use super::constants::{LOGICAL_SYNC_TIMEOUT_MS, MESSAGE_CENTER_SYNC_SERVICE, SAME_ACCOUNT_TRUST_LEVEL, WIFI_LAN_MEDIUM_GROUP};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::encode_protocol_miconnect_frame,
        netbus_frame::{
            disconnect_inner_frame, response_inner_frame, sync_info_inner_frame,
            LogiConnDisconnectFrame, LogiConnResponseFrame, LogiConnSyncInfoFrame, UidFeatureInfo,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{bail, Context};
use prost::Message;

/// MessageCenter 主端不携带 ConfirmInfo，也不等待 ResponseAck。
pub fn master_message_center_request() -> crate::wire::netbus_frame::LogiConnRequestFrame {
    crate::wire::netbus_frame::LogiConnRequestFrame {
        further_confirm: false,
        service_name: MESSAGE_CENTER_SYNC_SERVICE.into(),
        private_data: Vec::new(),
        trust_level: SAME_ACCOUNT_TRUST_LEVEL,
        timeout: LOGICAL_SYNC_TIMEOUT_MS,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    }
}

/// 判断对端 `SyncInfo` 携带的信任级别是否在允许的子路由信任集合内。
pub fn is_accepted_subroute_trust_level(received: u32, requested: u32) -> bool {
    received == requested || matches!(received, 0x10 | 0x20 | 0x28 | 0x30)
}

/// 共用 WLAN 客户端子路由的 SyncInfo 封装。调用方仍负责选择服务、信任级别和认证策略。
#[allow(clippy::too_many_arguments)]
pub fn encode_client_subroute_open(
    local_id: u8,
    logi_conn_id: u32,
    peer_key_index: u32,
    account_uid: &str,
    local_device_info: &crate::wire::sync_frame::TrustedDeviceInfoFrame,
    request: crate::wire::netbus_frame::LogiConnRequestFrame,
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    use crate::wire::netbus_frame::{
        encode_logi_conn_inner_frame, request_inner_frame,
    };
    let credential = local_device_info
        .trusted_group
        .as_ref()
        .context("missing local trusted-group credential")?
        .encode_to_vec();
    super::route_validation::validate_quick_credential(&credential, false).map_err(|_| anyhow::anyhow!("Xiaomi quick-connect credential is not a same-account credential"))?;
    let service_name = request.service_name.clone();
    let trust_level = request.trust_level;
    let timeout = request.timeout;
    let request = encode_logi_conn_inner_frame(&request_inner_frame(request))?;
    let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout,
        trust_level,
        // 这里的密钥索引属于接收方，来自已认证的 DeviceAuth 交换。
        device_key: peer_key_index,
        service_name,
        uid_feature: Some(UidFeatureInfo::for_account_uid(account_uid)?),
        encrypted_cred: keys.seal_outbound(&credential)?,
        field7_unknown: 0,
        field8_unknown: keys.seal_outbound(&request)?,
    });
    encode_protocol_miconnect_frame(local_id, 0, logi_conn_id, &sync_info, None)
}

pub fn encode_auth_reciprocal_sync_info(
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    account_uid: &str,
    peer_service: &str,
) -> anyhow::Result<Vec<u8>> {
    encode_auth_reciprocal_sync_info_with_profile(local_id, peer_id, logi_conn_id, account_uid,
        peer_service, LOGICAL_SYNC_TIMEOUT_MS, SAME_ACCOUNT_TRUST_LEVEL)
}

/// 已验证 SyncInfo 选中的根线路应原样回显对端非零超时与信任值，零值回落规范默认值。
pub(super) fn encode_auth_reciprocal_sync_info_with_profile(
    local_id: u8, peer_id: u8, logi_conn_id: u32, account_uid: &str, peer_service: &str,
    timeout: u32, trust_level: u32,
) -> anyhow::Result<Vec<u8>> {
    let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: if timeout > 0 {
            timeout
        } else {
            LOGICAL_SYNC_TIMEOUT_MS
        },
        trust_level: if trust_level != 0 {
            trust_level
        } else {
            SAME_ACCOUNT_TRUST_LEVEL
        },
        device_key: 0,
        service_name: peer_service.to_owned(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(account_uid)?),
        encrypted_cred: Vec::new(),
        field7_unknown: 0,
        field8_unknown: Vec::new(),
    });
    encode_protocol_miconnect_frame(local_id, peer_id, logi_conn_id, &inner, None)
}

#[allow(clippy::too_many_arguments)]
pub fn encode_quick_reciprocal_sync_info(
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    account_uid: &str,
    peer_service: &str,
    local_key_index: u32,
    local_credential: &[u8],
    keys: &DirectionalD2dKeys,
    timeout: u32,
    trust_level: u32,
) -> anyhow::Result<Vec<u8>> {
    if local_key_index == 0 {
        bail!("Xiaomi quick-connect local key index must not be zero");
    }
    super::route_validation::validate_quick_credential(local_credential, false).map_err(|_| anyhow::anyhow!("Xiaomi quick-connect credential is not a same-account credential"))?;
    let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: if timeout > 0 {
            timeout
        } else {
            LOGICAL_SYNC_TIMEOUT_MS
        },
        trust_level: if trust_level != 0 {
            trust_level
        } else {
            SAME_ACCOUNT_TRUST_LEVEL
        },
        device_key: local_key_index,
        service_name: peer_service.to_owned(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(account_uid)?),
        encrypted_cred: keys
            .seal_outbound(local_credential)
            .context("encrypt Xiaomi quick-connect local credential")?,
        field7_unknown: 0,
        field8_unknown: Vec::new(),
    });
    encode_protocol_miconnect_frame(local_id, peer_id, logi_conn_id, &inner, Some(keys))
}

pub fn send_subroute_accept_response_with_upgrade(
    session: &mut XiaomiKcpSession,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    keys: &DirectionalD2dKeys,
    upgrade: Option<crate::wire::netbus_frame::LogiConnUpgradeFrame>,
) -> anyhow::Result<()> {
    let outer = encode_subroute_accept_response(local_id, peer_id, logi_conn_id, keys, upgrade)?;
    let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
    session.send_message(&packet).context("send Xiaomi sub-route accept response")
}

/// 生成已认证的逻辑接受应答，实际发送可由 WLAN 或 GATT 承担。
pub fn encode_subroute_accept_response(
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    keys: &DirectionalD2dKeys,
    upgrade: Option<crate::wire::netbus_frame::LogiConnUpgradeFrame>,
) -> anyhow::Result<Vec<u8>> {
    let mut response = response_inner_frame(LogiConnResponseFrame {
        status: 0,
        private_data: Vec::new(),
        field3_enabled: true,
        tunnel_capacity: None,
        description: String::new(),
    });
    response.upgrade = upgrade;
    encode_protocol_miconnect_frame(local_id, peer_id, logi_conn_id, &response, Some(keys))
}

pub fn send_subroute_disconnect(
    session: &mut XiaomiKcpSession,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
) -> anyhow::Result<()> {
    let disconnect = disconnect_inner_frame(LogiConnDisconnectFrame {
        status: 0,
        reason: String::new(),
    });
    let outer =
        encode_protocol_miconnect_frame(local_id, peer_id, logi_conn_id, &disconnect, None)?;
    let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
    session
        .send_message(&packet)
        .context("send Xiaomi sub-route logical disconnect")
}
