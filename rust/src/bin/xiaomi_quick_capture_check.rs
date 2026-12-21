//! Privacy-safe offline validator for a captured HyperOS quick-connect request.
//!
//! It prints only candidate/stage counts and never identifiers, ciphertext,
//! plaintext credentials, keys, addresses, names, or clipboard contents.

use anyhow::{bail, Context};
use clipboard_sync_native::continuity::{
    auth::{d2d_store::D2dKeyStore, peer_store::TrustedPeerStore},
    identity::bootstrap::{load_enrolled_identity, BootstrapPaths},
    wire::{
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            decode_logi_conn_inner_frame, decode_miconnect_frame, logi_conn_inner_frame,
            phys_conn_frame, ConfirmInfoFrame, LogiConnRequestFrame, PhysConnFrameType,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        sync_frame::{TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE},
        trans_packet::decode_trans_packet,
    },
};
use prost::Message;
use std::path::PathBuf;

const MESSAGE_CENTER_SYNC_SERVICE: &str = "00150323";
const SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;
const LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;
const WIFI_LAN_MEDIUM_GROUP: u32 = 0x80;

fn main() -> anyhow::Result<()> {
    let capture = std::env::var_os("XIAOMI_CAPTURE_FILE")
        .map(PathBuf::from)
        .context("XIAOMI_CAPTURE_FILE is not set")?;
    let data_dir = std::env::var_os("XIAOMI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or(default_data_dir()?);
    let identity = load_enrolled_identity(&data_dir)?;
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let trusted = TrustedPeerStore::load(&paths.trusted_peers, &identity)?;
    let d2d = D2dKeyStore::load(&paths.d2d_keys, &identity, &trusted)?;

    let bytes = std::fs::read(capture).context("read private Xiaomi capture")?;
    let packet = decode_trans_packet(&bytes).context("decode Xiaomi TransPack")?;
    let logical_bytes = match packet.data_type {
        TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
            let outer = decode_miconnect_frame(packet.payload)?;
            let physical = outer
                .frame_v0
                .and_then(|v0| v0.phys_conn_frame)
                .context("capture omitted physical frame")?;
            if PhysConnFrameType::try_from(physical.frame_type).ok()
                != Some(PhysConnFrameType::SyncDeviceInfoRequest)
            {
                bail!("capture is not a Xiaomi physical sync request");
            }
            match physical.frame {
                Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)) => {
                    request.conn_private_data
                }
                _ => bail!("capture omitted Xiaomi physical sync request body"),
            }
        }
        TRANS_DATA_TYPE_LOGICAL_PROTOCOL => packet.payload.to_vec(),
        _ => bail!("capture is neither a Xiaomi physical nor logical protocol message"),
    };
    let logical_outer = decode_miconnect_frame(&logical_bytes)?;
    let logical = logical_outer
        .frame_v0
        .and_then(|v0| v0.logi_conn_frames.into_iter().next())
        .context("quick capture omitted logical frame")?;
    let inner = decode_protocol_logical_frame(&logical, None)?;
    let sync = match inner.frame {
        Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) => sync,
        _ => bail!("quick capture omitted SyncInfo"),
    };

    let candidates = d2d.inbound_authentication_candidates(sync.device_key);
    let candidate_count = candidates.len();
    let mut credential_auth = 0usize;
    let mut credential_canonical = 0usize;
    let mut credential_same_account = 0usize;
    let mut request_auth = 0usize;
    let mut request_inner_decode = 0usize;
    let mut request_raw_decode = 0usize;
    let mut request_valid = 0usize;
    let mut request_profiles = Vec::new();

    for stored in candidates {
        let Ok(credential) = stored.keys().open_inbound(&sync.encrypted_cred) else {
            continue;
        };
        credential_auth += 1;
        let Ok(group) = TrustedGroupInfoFrame::decode(credential.as_slice()) else {
            continue;
        };
        if group.encode_to_vec() != credential {
            continue;
        }
        credential_canonical += 1;
        if group.trusted_types & SAME_ACCOUNT_TRUSTED_TYPE == 0
            || group.same_account_credential.is_empty()
        {
            continue;
        }
        credential_same_account += 1;

        let Ok(plaintext) = stored.keys().open_inbound(&sync.field8_unknown) else {
            continue;
        };
        request_auth += 1;
        if let Ok(inner) = decode_logi_conn_inner_frame(&plaintext) {
            request_inner_decode += 1;
            if let Some(logi_conn_inner_frame::Frame::Request(request)) = inner.frame {
                request_profiles.push(safe_request_profile(&request));
                if validate_request(&request).is_ok() {
                    request_valid += 1;
                }
            }
        }
        if let Ok(request) = LogiConnRequestFrame::decode(plaintext.as_slice()) {
            if request.encode_to_vec() == plaintext {
                request_raw_decode += 1;
                request_profiles.push(safe_request_profile(&request));
                if validate_request(&request).is_ok() {
                    request_valid += 1;
                }
            }
        }
    }

    println!(
        "快速连接离线验证：device_key={}，存储记录={}，索引候选={}，凭据认证={}，凭据规范解析={}，同账号凭据={}，Request 认证={}，内层解析={}，裸解析={}，旧配置完整有效={}。",
        sync.device_key,
        d2d.len(),
        candidate_count,
        credential_auth,
        credential_canonical,
        credential_same_account,
        request_auth,
        request_inner_decode,
        request_raw_decode,
        request_valid,
    );
    request_profiles.sort();
    request_profiles.dedup();
    for profile in request_profiles {
        println!("Request 脱敏结构：{profile}");
    }
    Ok(())
}

fn safe_request_profile(request: &LogiConnRequestFrame) -> String {
    let service = match request.service_name.as_str() {
        "00150323" => "message-center",
        "pcmanager:universalClipboard" => "pcmanager-clipboard",
        "com.milink.service:universalClipboard" => "milink-clipboard",
        _ => "other",
    };
    format!(
        "service={service} service_name={:?} service_len={} private_len={} trust={} timeout={} conn_type={} fixed={} confirm={} options={}",
        request.service_name,
        request.service_name.len(),
        request.private_data.len(),
        request.trust_level,
        request.timeout,
        request.request_conn_type,
        request.field7_enabled,
        request.further_confirm,
        !request.options.is_empty(),
    )
}

fn validate_request(request: &LogiConnRequestFrame) -> anyhow::Result<()> {
    if request.service_name != MESSAGE_CENTER_SYNC_SERVICE
        || request.trust_level != SAME_ACCOUNT_TRUST_LEVEL
        || request.timeout != LOGICAL_SYNC_TIMEOUT_MS
        || request.request_conn_type != WIFI_LAN_MEDIUM_GROUP
        || !request.field7_enabled
        || request.further_confirm
        || !request.options.is_empty()
    {
        bail!("unsupported Xiaomi MessageCenter request profile");
    }
    if !request.private_data.is_empty() {
        let confirm = ConfirmInfoFrame::decode(request.private_data.as_slice())?;
        if confirm.encode_to_vec() != request.private_data
            || confirm != ConfirmInfoFrame::generic_local_slave()
        {
            bail!("non-canonical Xiaomi MessageCenter generic-slave confirm-info");
        }
    }
    Ok(())
}

fn default_data_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/clipboard-sync"))
}
