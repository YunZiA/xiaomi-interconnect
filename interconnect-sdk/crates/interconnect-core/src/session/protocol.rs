//! 物理连接初始逻辑同步的结构校验及双向公共协议工具。

use super::constants::MESSAGE_CENTER_SYNC_SERVICE;
use super::route_validation::{
    is_accepted_message_center_timeout, is_accepted_message_center_trust_level,
};
use crate::auth::d2d_cipher::DirectionalD2dKeys;
use crate::domain::failure::{HandshakeError, HandshakeErrorKind, HandshakeRejectStage};
use crate::identity::cert_enrol::DeviceIdentity;
use crate::wire::netbus_frame::{decode_logi_conn_inner_frame, decode_miconnect_frame, logi_conn_inner_frame, LogiConnFrame, LogiConnRequestFrame, LogiConnSyncInfoFrame};
use anyhow::{bail, Context};
use rand::Rng;

#[derive(Clone)]
pub struct InitialLogicalSync {
    pub logical: LogiConnFrame,
    pub sync_info: LogiConnSyncInfoFrame,
}

impl InitialLogicalSync {
    pub fn decode(private_data: &[u8], identity: &DeviceIdentity, service_allowed: impl Fn(&str) -> bool) -> anyhow::Result<Self> {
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
        if !service_allowed(&sync_info.service_name) {
            return Err(HandshakeError::local_gate(
                HandshakeErrorKind::NotSupported,
                HandshakeRejectStage::ServiceNotAdmitted,
                "Xiaomi initial logical sync-info targets an unsupported service",
            )
            .into());
        }
        if sync_info.service_name == MESSAGE_CENTER_SYNC_SERVICE {
            if !is_accepted_message_center_trust_level(sync_info.trust_level, true) {
                return Err(HandshakeError::local_gate(
                    HandshakeErrorKind::InvalidArgument,
                    HandshakeRejectStage::SyncInfoMismatch,
                    "Xiaomi initial logical sync-info uses an unsupported trust level",
                )
                .into());
            }
            if !is_accepted_message_center_timeout(sync_info.timeout) {
                return Err(HandshakeError::local_gate(
                    HandshakeErrorKind::InvalidArgument,
                    HandshakeRejectStage::SyncInfoMismatch,
                    "Xiaomi initial logical sync-info uses an unsupported timeout",
                )
                .into());
            }
        }
        if !sync_info
            .uid_feature
            .as_ref()
            .is_some_and(|feature| feature.matches_account_uid(&identity.uid))
        {
            return Err(HandshakeError::local_gate(
                HandshakeErrorKind::AuthenticationFailed,
                HandshakeRejectStage::AccountMismatch,
                "Xiaomi initial logical sync-info account feature does not match local identity",
            )
            .into());
        }
        Ok(Self { logical, sync_info })
    }

    pub fn peer_id(&self) -> u8 {
        self.logical.local_id as u8
    }
}

pub fn peer_initial_sync_info(
    logical: &LogiConnFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> Option<LogiConnSyncInfoFrame> {
    if logical.local_id == 0 || logical.logi_conn_id == 0 {
        return None;
    }
    let inner =
        crate::wire::logical_channel::decode_protocol_logical_frame(logical, keys)
            .ok()?;
    let logi_conn_inner_frame::Frame::SyncInfo(sync_info) = inner.frame? else {
        return None;
    };
    Some(sync_info)
}

pub fn decode_authenticated_request(bytes: &[u8], service_allowed: impl Fn(&str) -> bool) -> anyhow::Result<LogiConnRequestFrame> {
    let (request, _) = super::route_validation::decode_request(bytes).map_err(|_| {
        HandshakeError::local_gate(
            HandshakeErrorKind::InvalidArgument,
            HandshakeRejectStage::RequestParamsMismatch,
            "decode authenticated Xiaomi logical request private data",
        )
    })?;
    super::route_validation::validate_request(&request, false, service_allowed).map_err(|_| {
        HandshakeError::local_gate(
            HandshakeErrorKind::InvalidArgument,
            HandshakeRejectStage::RequestParamsMismatch,
            "Xiaomi logical Request is not canonical or targets an unsupported service",
        )
    })?;
    Ok(request)
}

pub fn current_lyra_state_version() -> anyhow::Result<i16> {
    let seconds = crate::util::clock::unix_seconds();
    if seconds <= 0 {
        bail!("system clock is invalid for Xiaomi Lyra state version");
    }
    let version = (30000 + (seconds % 2700)) as i16;
    Ok(version)
}

pub fn random_nonzero_u32() -> u32 {
    loop {
        let value = rand::rng().next_u32();
        if value != 0 { return value; }
    }
}
pub use crate::util::clock::{linux_monotonic_ms, protocol_unix_ms as unix_timestamp_ms};

pub fn random_nonzero_u8() -> u8 {
    loop {
        let value = random_u8();
        if value != 0 {
            return value;
        }
    }
}

pub fn random_u8() -> u8 {
    (rand::rng().next_u32() & 0xff) as u8
}
