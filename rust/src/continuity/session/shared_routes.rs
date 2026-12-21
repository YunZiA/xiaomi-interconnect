//! Shared secondary logical-route protocol types and builders used by both
//! phone-initiated (`inbound/`) and PC-initiated (`outbound/`) KCP sessions.

use crate::services::clipboard::topic_payload::{FileAdvertisement, MimeCode};
use crate::continuity::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{
        clipboard_file_receive_diagnostic_code, persist_received_clipboard_file,
        UniversalClipboardChannelClient,
    },
    session::ipc_bus::{
        emit_xiaomi_clipboard_event, emit_xiaomi_clipboard_file_event,
        emit_xiaomi_service_diagnostic,
    },
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::encode_protocol_miconnect_frame,
        netbus_frame::{
            disconnect_inner_frame, response_ack_inner_frame, response_inner_frame,
            sync_info_inner_frame, LogiConnDisconnectFrame, LogiConnResponseAckFrame,
            LogiConnResponseFrame, LogiConnSyncInfoFrame, UidFeatureInfo,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        sync_frame::{validate_credential_feature_bytes, TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE},
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{bail, Context};
use std::{
    net::IpAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

pub const SHARED_LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;
pub const SHARED_SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;

/// Target payload to fetch over a reverse `com.milink.service:universalClipboard` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardFetchTarget {
    File(FileAdvertisement),
    Text {
        sequence_id: u8,
        item_id: i32,
        mime_code: MimeCode,
    },
}

impl ClipboardFetchTarget {
    pub fn sequence_id(&self) -> u8 {
        match self {
            Self::File(advertisement) => advertisement.sequence_id,
            Self::Text { sequence_id, .. } => *sequence_id,
        }
    }
}

pub fn encode_auth_reciprocal_sync_info(
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    account_uid: &str,
    peer_service: &str,
) -> anyhow::Result<Vec<u8>> {
    let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: SHARED_LOGICAL_SYNC_TIMEOUT_MS,
        trust_level: SHARED_SAME_ACCOUNT_TRUST_LEVEL,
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
    validate_quick_device_credential(local_credential)?;
    let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: if timeout > 0 {
            timeout
        } else {
            SHARED_LOGICAL_SYNC_TIMEOUT_MS
        },
        trust_level: if trust_level != 0 { trust_level } else { SHARED_SAME_ACCOUNT_TRUST_LEVEL },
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

pub fn send_subroute_accept_response(
    session: &mut XiaomiKcpSession,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<()> {
    send_subroute_accept_response_with_upgrade(session, local_id, peer_id, logi_conn_id, keys, None)
}

pub fn send_subroute_accept_response_with_upgrade(
    session: &mut XiaomiKcpSession,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    keys: &DirectionalD2dKeys,
    upgrade: Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
) -> anyhow::Result<()> {
    let mut response = response_inner_frame(LogiConnResponseFrame {
        status: 0,
        private_data: Vec::new(),
        field3_enabled: true,
        tunnel_capacity: None,
        description: String::new(),
    });
    response.upgrade = upgrade;
    let outer = encode_protocol_miconnect_frame(
        local_id,
        peer_id,
        logi_conn_id,
        &response,
        Some(keys),
    )?;
    let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
    session
        .send_message(&packet)
        .context("send Xiaomi sub-route accept response")
}

pub fn send_subroute_response_ack(
    session: &mut XiaomiKcpSession,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<()> {
    let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
        status: 0,
        private_data: Vec::new(),
        first_sequence: 0,
        options: None,
    });
    let outer =
        encode_protocol_miconnect_frame(local_id, peer_id, logi_conn_id, &ack, Some(keys))?;
    let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
    session
        .send_message(&packet)
        .context("send Xiaomi sub-route response ack")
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

#[allow(clippy::too_many_arguments)]
pub fn spawn_reverse_clipboard_receiver(
    thread_name: &str,
    channel: UniversalClipboardChannelClient,
    peer_ip: IpAddr,
    open_plaintext: Vec<u8>,
    target: ClipboardFetchTarget,
    data_dir: PathBuf,
    source_device_id: String,
    source_device_name: String,
    source_device_type: String,
    transfer_done: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            match target {
                ClipboardFetchTarget::File(advertisement) => {
                    let files = channel.fetch_all_files(
                        peer_ip,
                        &open_plaintext,
                        advertisement.sequence_id,
                        &advertisement.file_name,
                        advertisement.mime_code.to_mime_str(),
                    );
                    match files {
                        Ok(file_list) => {
                            let mut any_success = false;
                            for file in file_list {
                                if let Ok((path, file_name, mime_type)) = persist_received_clipboard_file(&data_dir, file) {
                                    let _ = emit_xiaomi_clipboard_file_event(
                                        &path,
                                        &file_name,
                                        &mime_type,
                                        &source_device_id,
                                        &source_device_name,
                                        &source_device_type,
                                    );
                                    any_success = true;
                                }
                            }
                            if any_success {
                                emit_xiaomi_service_diagnostic("clipboard_file_received");
                            } else {
                                emit_xiaomi_service_diagnostic("clipboard_file_persist_failed");
                            }
                        }
                        Err(error) => {
                            emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(&error));
                        }
                    }
                }
                ClipboardFetchTarget::Text {
                    sequence_id,
                    item_id,
                    mime_code,
                } => {
                    let result = channel
                        .fetch_text_item(peer_ip, &open_plaintext, sequence_id, item_id, mime_code)
                        .and_then(|text| {
                            emit_xiaomi_clipboard_event(
                                &text,
                                &source_device_id,
                                &source_device_name,
                                &source_device_type,
                            )
                        });
                    if let Err(error) = result {
                        emit_xiaomi_service_diagnostic(clipboard_file_receive_diagnostic_code(
                            &error,
                        ));
                    }
                }
            }
            transfer_done.store(true, Ordering::Release);
        })
        .context("start Xiaomi reverse clipboard receiver")?;
    Ok(())
}

pub fn validate_quick_device_credential(bytes: &[u8]) -> anyhow::Result<()> {
    use prost::Message;
    if validate_credential_feature_bytes(bytes).is_ok() {
        return Ok(());
    }
    let credential = TrustedGroupInfoFrame::decode(bytes)
        .context("decode authenticated Xiaomi quick-connect credential")?;
    if credential.trusted_types & SAME_ACCOUNT_TRUSTED_TYPE == 0
        || credential.same_account_credential.is_empty()
    {
        bail!("Xiaomi quick-connect credential is not a same-account credential");
    }
    Ok(())
}
