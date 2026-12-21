//! WLAN 入站快速认证的实际互惠 KCP 应答。

use super::super::{
    quick_auth::local_credential,
    server_auth::AuthenticatedLogicalContext,
    shared_routes::encode_quick_reciprocal_sync_info,
};
use crate::{identity::cert_enrol::DeviceIdentity, wire::{kcp::XiaomiKcpSession, netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL, trans_packet::encode_trans_packet}};
use anyhow::{Context, Result};
use prost::Message;

pub(super) fn send_quick_reciprocal(
    session: &mut XiaomiKcpSession,
    identity: &DeviceIdentity,
    authenticated: &AuthenticatedLogicalContext,
) -> Result<()> {
    let request = authenticated.pending_request.as_ref().context("快速连接遗漏已认证请求")?;
    let credential = local_credential(identity)?.encode_to_vec();
    let reciprocal = encode_quick_reciprocal_sync_info(
        authenticated.local_id, authenticated.peer_id, authenticated.logi_conn_id,
        &identity.uid, &authenticated.peer_service, authenticated.local_key_index,
        &credential, &authenticated.keys, request.timeout, request.trust_level,
    )?;
    session.send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?)
}
