//! protocol responsibilities of the Xiaomi inbound service.
use super::constants::LOGICAL_SYNC_TIMEOUT_MS;
use super::constants::MESSAGE_CENTER_SYNC_SERVICE;
use super::constants::MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE;
use super::constants::SAME_ACCOUNT_TRUST_LEVEL;
use super::constants::UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE;
use super::diagnostics::capture_message;
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::netbus_frame::decode_logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::decode_miconnect_frame;
use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;
use crate::continuity::wire::netbus_frame::ConfirmInfoFrame;
use crate::continuity::wire::netbus_frame::LogiConnFrame;
use crate::continuity::wire::netbus_frame::LogiConnRequestFrame;
use crate::continuity::wire::netbus_frame::LogiConnSyncInfoFrame;
use crate::continuity::wire::sync_frame;
use crate::continuity::wire::sync_frame::TrustedGroupInfoFrame;
use crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE;
use anyhow::bail;
use anyhow::Context;
use prost::Message;
use rand::rngs::OsRng;
use rand::RngCore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SupportedLogicalService {
    MessageCenter,
    UniversalClipboard,
    DistDatabase,
    MiShare,
    CrossFileShare,
    /// Business services hosted by the plugin runtime (`shared_channel`,
    /// `deviceprofile`, `ringfind`, `miMessenger`, `miHandoff`). The concrete
    /// name stays in `ConnectedLogicalSession::peer_service`.
    Plugin,
}

#[derive(Clone)]
pub(super) struct InitialLogicalSync {
    pub(super) logical: LogiConnFrame,
    pub(super) sync_info: LogiConnSyncInfoFrame,
}

impl InitialLogicalSync {
    pub(super) fn decode(private_data: &[u8], identity: &DeviceIdentity) -> anyhow::Result<Self> {
        let outer = decode_miconnect_frame(private_data)
            .context("decode Xiaomi physical private logical sync-info")?;
        let mut logical_frames = outer
            .frame_v0
            .context("Xiaomi initial logical wrapper is missing V0")?
            .logi_conn_frames;
        if logical_frames.len() != 1 {
            bail!("Xiaomi initial physical private data must contain exactly one logical frame");
        }
        let logical = logical_frames.pop().expect("length checked");
        if logical.encrypt {
            bail!("Xiaomi initial logical sync-info must be plaintext");
        }
        let peer_id = u8::try_from(logical.local_id)
            .context("Xiaomi peer logical-network id does not fit one byte")?;
        if peer_id == 0 || logical.logi_conn_id == 0 {
            bail!("Xiaomi initial logical route contains a zero identifier");
        }
        if logical.remote_id != 0 {
            bail!("Xiaomi initial logical sync-info unexpectedly names a remote id");
        }

        let inner = decode_logi_conn_inner_frame(&logical.data)
            .context("decode Xiaomi initial logical sync-info")?;
        let sync_info = match inner.frame {
            Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => sync_info,
            _ => bail!("Xiaomi initial logical frame is not sync-info"),
        };
        let service = supported_logical_service(&sync_info.service_name)
            .context("Xiaomi initial logical sync-info targets an unsupported service")?;
        if service == SupportedLogicalService::MessageCenter {
            if sync_info.trust_level != SAME_ACCOUNT_TRUST_LEVEL {
                bail!("Xiaomi initial logical sync-info uses an unsupported trust level");
            }
            if sync_info.timeout != LOGICAL_SYNC_TIMEOUT_MS {
                bail!("Xiaomi initial logical sync-info uses an unsupported timeout");
            }
        }
        if !sync_info
            .uid_feature
            .as_ref()
            .is_some_and(|feature| feature.matches_account_uid(&identity.uid))
        {
            bail!("Xiaomi initial logical sync-info account feature does not match local identity");
        }
        Ok(Self { logical, sync_info })
    }

    pub(super) fn peer_id(&self) -> u8 {
        self.logical.local_id as u8
    }
}

#[cfg(test)]
pub(super) fn non_target_initial_sync_service(logical: &LogiConnFrame) -> Option<String> {
    let sync_info = peer_initial_sync_info(logical, None)?;
    (sync_info.service_name != MESSAGE_CENTER_SYNC_SERVICE).then_some(sync_info.service_name)
}

pub(super) fn peer_initial_sync_info(
    logical: &LogiConnFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> Option<LogiConnSyncInfoFrame> {
    if logical.local_id == 0 || logical.logi_conn_id == 0 {
        return None;
    }
    let inner =
        crate::continuity::wire::logical_channel::decode_protocol_logical_frame(logical, keys)
            .ok()?;
    let logi_conn_inner_frame::Frame::SyncInfo(sync_info) = inner.frame? else {
        return None;
    };
    Some(sync_info)
}

pub(super) fn decode_authenticated_request(bytes: &[u8]) -> anyhow::Result<LogiConnRequestFrame> {
    let request = decode_authenticated_request_frame(bytes)?;
    validate_message_center_request(&request)?;
    Ok(request)
}

pub(super) fn decode_authenticated_request_frame(
    bytes: &[u8],
) -> anyhow::Result<LogiConnRequestFrame> {
    let (req, _) = decode_authenticated_request_with_upgrade(bytes)?;
    Ok(req)
}

pub(super) fn decode_authenticated_request_with_upgrade(
    bytes: &[u8],
) -> anyhow::Result<(
    LogiConnRequestFrame,
    Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
)> {
    // Probe-only capture is private (0700 directory / 0600 file) and lets the
    // offline decoder distinguish native wrapper variants without logging any
    // service payload or identity material.
    capture_message("authenticated_request_plaintext", bytes, 9_000);
    if let Ok(inner) = decode_logi_conn_inner_frame(bytes) {
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(request)) => {
                return Ok((request, inner.upgrade));
            }
            Some(_) => bail!("authenticated Xiaomi private data is not a logical Request"),
            None => bail!("authenticated Xiaomi logical wrapper omitted its inner frame"),
        }
    }

    // Older native paths pass the request body without LogiConnInnerFrame.
    let request = LogiConnRequestFrame::decode(bytes)
        .context("decode authenticated Xiaomi logical request private data")?;
    Ok((request, None))
}

pub(super) fn validate_message_center_request(
    request: &LogiConnRequestFrame,
) -> anyhow::Result<()> {
    let service = supported_logical_service(&request.service_name)
        .context("Xiaomi logical Request targets an unsupported service")?;

    match service {
        SupportedLogicalService::MessageCenter => {
            if request.trust_level != SAME_ACCOUNT_TRUST_LEVEL
                || request.timeout != LOGICAL_SYNC_TIMEOUT_MS
                || !request.field7_enabled
                || !request.options.is_empty()
                || request.further_confirm
            {
                bail!("Xiaomi MessageCenter request is not canonical");
            }
            // A master omits private_data. A generic non-watch slave sends
            // the native ConfirmInfo(0, 0) wire form `08 00 10 00`.
            if !request.private_data.is_empty() {
                let confirm = ConfirmInfoFrame::decode(request.private_data.as_slice())
                    .context("decode Xiaomi MessageCenter confirm-info")?;
                if confirm.encode_to_vec() != request.private_data
                    || confirm != ConfirmInfoFrame::generic_local_slave()
                {
                    bail!(
                        "Xiaomi MessageCenter confirm-info is not the canonical generic-slave form"
                    );
                }
            }
        }
        SupportedLogicalService::UniversalClipboard
        | SupportedLogicalService::DistDatabase
        | SupportedLogicalService::MiShare
        | SupportedLogicalService::CrossFileShare
        | SupportedLogicalService::Plugin => {
            // Business services allow options, flexible timeouts, P2P/WLAN mediums, and further_confirm.
        }
    }
    Ok(())
}

/// Business services mounted by [`crate::runtime::plugins`].
pub(super) fn is_plugin_service(service_name: &str) -> bool {
    let bare = service_name.rsplit(':').next().unwrap_or(service_name);
    matches!(
        bare,
        "shared_channel"
            | "deviceprofile"
            | "ringfind"
            | "miMessenger"
            | "miHandoff"
            | "notifi_trans"
            | "NotificationTrans"
            | "aiAction"
    )
}

pub(super) fn supported_logical_service(service_name: &str) -> Option<SupportedLogicalService> {
    if is_plugin_service(service_name) {
        return Some(SupportedLogicalService::Plugin);
    }
    if service_name.contains("universalClipboard") {
        return Some(SupportedLogicalService::UniversalClipboard);
    }
    if service_name.contains("DistDatabaseService") {
        return Some(SupportedLogicalService::DistDatabase);
    }
    if service_name.contains("CrossFileShare") {
        return Some(SupportedLogicalService::CrossFileShare);
    }
    if service_name.contains("miLyraShare")
        || service_name.contains("milyraShare")
        || service_name.contains("miShare")
        || service_name.contains("mishare")
        || service_name.contains("ExpressChannel")
        || service_name.contains("miOneHopShare")
        || service_name.contains("pcmanager")
        || service_name.contains("Transfer")
        || service_name.contains("Share")
        || service_name.contains("00270525")
        || service_name.contains("00370E2E")
    {
        return Some(SupportedLogicalService::MiShare);
    }
    match service_name {
        MESSAGE_CENTER_SYNC_SERVICE => Some(SupportedLogicalService::MessageCenter),
        UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE | MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE => {
            Some(SupportedLogicalService::UniversalClipboard)
        }
        _ => None,
    }
}

pub(super) fn validate_quick_device_credential(bytes: &[u8]) -> anyhow::Result<()> {
    if sync_frame::validate_credential_feature_bytes(bytes).is_ok() {
        return Ok(());
    }
    let credential = TrustedGroupInfoFrame::decode(bytes)
        .context("decode authenticated Xiaomi quick-connect credential")?;
    if credential.trusted_types & SAME_ACCOUNT_TRUSTED_TYPE == 0
        || credential.same_account_credential.is_empty()
    {
        bail!("Xiaomi quick-connect credential lacks same-account trust");
    }
    if sync_frame::validate_credential_feature_bytes(&credential.same_account_credential).is_err()
        && credential.encode_to_vec() != bytes
    {
        bail!("Xiaomi quick-connect credential is invalid");
    }
    Ok(())
}

pub(super) fn current_lyra_state_version() -> anyhow::Result<i16> {
    let seconds = chrono::Utc::now().timestamp();
    if seconds <= 0 {
        bail!("system clock is invalid for Xiaomi Lyra state version");
    }
    let version = (30000 + (seconds % 2700)) as i16;
    Ok(version)
}

pub(super) fn unix_timestamp_ms() -> anyhow::Result<u64> {
    let value = chrono::Utc::now().timestamp_millis();
    if value <= 0 {
        bail!("system clock is invalid for Xiaomi protocol timestamp");
    }
    Ok(value as u64)
}

pub(super) fn linux_monotonic_ms() -> Option<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds = uptime.split_whitespace().next()?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1000.0) as u64)
}

pub(super) fn random_nonzero_u32() -> u32 {
    loop {
        let value = OsRng.next_u32();
        if value != 0 {
            return value;
        }
    }
}

pub(super) fn random_nonzero_u8() -> u8 {
    loop {
        let value = random_u8();
        if value != 0 {
            return value;
        }
    }
}

pub(super) fn random_u8() -> u8 {
    (OsRng.next_u32() & 0xff) as u8
}
