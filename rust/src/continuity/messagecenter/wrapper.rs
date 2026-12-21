//! Large-message fragmentation protocol used by MessageCenter's
//! `MSG_DATA_SUPPORT_LINK_TYPE` publications.
//!
//! Mirrors `com.xiaomi.continuity.messagecenter.msgwrapper` from the
//! decompiled `com.xiaomi.mi_connect_service` APK:
//!
//! * `MsgWrapperTask.generateMessageData` splits `extendData` into
//!   `fitableMtu`-sized parts. Every part carries a fixed 6-byte `baseData`
//!   header of three big-endian shorts: `[msgId, totalPart, currentPartNum]`
//!   with `currentPartNum` in `1..=totalPart` (`MsgWrapperTask.java:276-282`).
//! * `MsgPartInfo.parseMsgPartInfo` decodes that header; the reassembly key is
//!   `partId = "<topicName>:<msgId>"` (`MsgPartInfo.java:22-46`).
//! * `NotifyTopicHelper.handleSupportDataType` buffers parts per `partId` and
//!   concatenates them in `currentPartNum` order once all `totalPart` parts
//!   arrived; a 2 s timeout purges incomplete sets
//!   (`NotifyTopicHelper.java:152-195`).
//! * Delivered payloads move through shared-memory files named
//!   `lyra_publish_msg_file` (send side) / `lyra_subscribe_msg_file`
//!   (receive side).

use anyhow::{bail, ensure};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::options::{msg_data_type, MessageDataV2, MESSAGE_DATA_LENGTH_LIMIT};

/// `PACKET_HEADER_PART_SIZE` (`MsgPartInfo.java:11`).
pub const PACKET_HEADER_PART_SIZE: usize = 6;

/// Shared-memory segment name used on the subscribe/receive path
/// (`MsgWrapperUtils.java:20`).
pub const LYRA_SUBSCRIBE_MSG_FILE: &str = "lyra_subscribe_msg_file";

/// Shared-memory segment name used on the publish/send path.
pub const LYRA_PUBLISH_MSG_FILE: &str = "lyra_publish_msg_file";

/// `MSG_PACKET_REMOVE_TIME` (`NotifyTopicHelper.java:39`) — incomplete part
/// sets are dropped after this delay.
pub const MSG_PACKET_REMOVE_TIME: Duration = Duration::from_millis(2_000);

/// `MEM_MSG_MAX_SIZE` (`MsgWrapperTask.java:28`).
pub const MEM_MSG_MAX_SIZE: usize = MESSAGE_DATA_LENGTH_LIMIT;

/// `MSG_DEFAULT_FIT_MTU` — used when the link layer reports no preferable MTU;
/// capped at `16_000` so fragments fit inside `MAX_MESSAGE_CENTER_DATA_LEN = 16_383`.
pub const MSG_DEFAULT_FIT_MTU: usize = 16_000;

/// One received message part, decoded from a `SUPPORT_LINK` `MessageDataV2`.
///
/// Equivalent of `msgwrapper/MsgPartInfo.java`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsgPartInfo {
    /// Reassembly key: `"<deviceId>:<msgId>"` (`<scope_key>:<msgId>` per `NotifyTopicHelper.java:154, 213`).
    pub part_id: String,
    pub msg_id: i16,
    pub total_part: i16,
    pub current_part_num: i16,
    /// Part payload (`MessageData.extendData`).
    pub msg_content: Vec<u8>,
}

impl MsgPartInfo {
    /// `MsgPartInfo.parseMsgPartInfo` — decode the 6-byte `baseData` header of
    /// a `SUPPORT_LINK` message; `scope_key` (`deviceId` per `NotifyTopicHelper.java:154, 213`) seeds `part_id`.
    pub fn parse(message: &MessageDataV2, scope_key: &str) -> anyhow::Result<Self> {
        ensure!(
            message.msg_data_type == msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
            "MsgPartInfo requires msgDataType SUPPORT_LINK, got {}",
            message.msg_data_type
        );
        let header = message.base_data.as_slice();
        ensure!(
            header.len() == PACKET_HEADER_PART_SIZE,
            "MsgPartInfo packet header error: {} bytes",
            header.len()
        );
        let msg_id = i16::from_be_bytes([header[0], header[1]]);
        let total_part = i16::from_be_bytes([header[2], header[3]]);
        let current_part_num = i16::from_be_bytes([header[4], header[5]]);
        ensure!(
            total_part >= 0 && current_part_num >= 0 && total_part >= current_part_num,
            "MsgPartInfo error total: {total_part}, current: {current_part_num}"
        );
        ensure!(current_part_num >= 1, "MsgPartInfo currentPartNum is 0");
        Ok(Self {
            part_id: format!("{scope_key}:{msg_id}"),
            msg_id,
            total_part,
            current_part_num,
            msg_content: message.extend_data.clone(),
        })
    }

    /// Encode the fixed 6-byte `baseData` header (big-endian shorts).
    pub fn encode_header(msg_id: i16, total_part: i16, current_part_num: i16) -> [u8; 6] {
        let mut header = [0u8; PACKET_HEADER_PART_SIZE];
        header[0..2].copy_from_slice(&msg_id.to_be_bytes());
        header[2..4].copy_from_slice(&total_part.to_be_bytes());
        header[4..6].copy_from_slice(&current_part_num.to_be_bytes());
        header
    }
}

/// `MsgWrapperTask.generateMessageData` — build one `SUPPORT_LINK` part
/// message carrying `content` with the 6-byte part header.
pub fn generate_message_data(
    msg_id: i16,
    total_part: i16,
    current_part_num: i16,
    content: &[u8],
) -> MessageDataV2 {
    MessageDataV2 {
        msg_data_type: msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
        base_data: MsgPartInfo::encode_header(msg_id, total_part, current_part_num).to_vec(),
        extend_data: content.to_vec(),
    }
}

/// Split `data` into `MsgWrapperTask`-style `SUPPORT_LINK` parts of at most
/// `fitable_mtu` bytes (`MsgWrapperTask.executePublishLinkData`). A payload
/// that fits in one part still gets the 6-byte header with
/// `totalPart = currentPartNum = 1`, matching the Java `iLimit <= fitableMtu`
/// branch which also wraps the message.
pub fn split_message_data(msg_id: i16, data: &[u8], fitable_mtu: usize) -> anyhow::Result<Vec<MessageDataV2>> {
    ensure!(fitable_mtu > 0, "fitable mtu must be positive");
    ensure!(
        !data.is_empty() && data.len() <= MEM_MSG_MAX_SIZE,
        "shared memory size error: {} bytes",
        data.len()
    );
    let total = data.len().div_ceil(fitable_mtu);
    ensure!(total <= i16::MAX as usize, "message splits into too many parts: {total}");
    let total_part = total as i16;
    let mut parts = Vec::with_capacity(total);
    for index in 0..total {
        let start = index * fitable_mtu;
        let end = (start + fitable_mtu).min(data.len());
        parts.push(generate_message_data(
            msg_id,
            total_part,
            (index + 1) as i16,
            &data[start..end],
        ));
    }
    Ok(parts)
}

/// `MsgWrapperUtils.generateMsgCodeToHandler` — Java `String.hashCode`
/// semantics (`s[i]*31^(n-1-i)`, int overflow) plus `msgId`.
pub fn generate_msg_code_to_handler(scope_key: &str, msg_id: i16) -> i32 {
    let hash = scope_key
        .encode_utf16()
        .fold(0i32, |acc, unit| acc.wrapping_mul(31).wrapping_add(unit as i32));
    hash.wrapping_add(msg_id as i32)
}

/// `MsgWrapperUtils.generateSourceData` — concatenate part payloads sorted by
/// `current_part_num`.
pub fn generate_source_data(parts: &mut Vec<MsgPartInfo>) -> Vec<u8> {
    parts.sort_by_key(|part| part.current_part_num);
    let total: usize = parts.iter().map(|part| part.msg_content.len()).sum();
    let mut out = Vec::with_capacity(total);
    for part in parts.iter() {
        out.extend_from_slice(&part.msg_content);
    }
    out
}

struct PendingParts {
    parts: Vec<MsgPartInfo>,
    updated_at: Instant,
}

/// Receive-side part reassembler, equivalent to
/// `NotifyTopicHelper.msgPartInfoMap` with its 2 s purge timer.
///
/// Pushing the final part of a set returns the fully reassembled payload;
/// incomplete sets expire after [`MSG_PACKET_REMOVE_TIME`].
#[derive(Default)]
pub struct MsgPartReassembler {
    pending: HashMap<String, PendingParts>,
}

impl MsgPartReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one received part. Returns `Some(reassembled)` exactly once when
    /// the last missing part of the set arrives; `None` while incomplete.
    /// Returns `Err` on a malformed part (kept out of the pending map).
    /// Feed one received part (`scope_key` is `<deviceId>` per `NotifyTopicHelper.java:154, 213`).
    pub fn accept(&mut self, message: &MessageDataV2, scope_key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.push(message, scope_key)
    }

    pub fn push(&mut self, message: &MessageDataV2, scope_key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let part = MsgPartInfo::parse(message, scope_key)?;
        if part.total_part == 1 && part.current_part_num == 1 {
            // Single-part link message is delivered whole
            // (`NotifyTopicHelper.java:159-161`).
            return Ok(Some(part.msg_content));
        }
        self.purge_expired();

        let entry = self
            .pending
            .entry(part.part_id.clone())
            .or_insert_with(|| PendingParts { parts: Vec::new(), updated_at: Instant::now() });
        entry.updated_at = Instant::now();
        entry.parts.push(part.clone());
        if entry.parts.len() < part.total_part as usize {
            return Ok(None);
        }

        let mut parts = std::mem::take(&mut entry.parts);
        self.pending.remove(&part.part_id);
        ensure!(
            parts.len() == part.total_part as usize,
            "reassembled part count mismatch for {}",
            part.part_id
        );
        Ok(Some(generate_source_data(&mut parts)))
    }

    /// Drop part sets that timed out. Called automatically by [`Self::push`];
    /// also exposed so callers can purge on a timer.
    pub fn purge_expired(&mut self) {
        let now = Instant::now();
        self.pending
            .retain(|_, pending| now.duration_since(pending.updated_at) < MSG_PACKET_REMOVE_TIME);
    }

    /// Number of in-flight part sets (for diagnostics/tests).
    pub fn pending_sets(&self) -> usize {
        self.pending.len()
    }

    /// `SharedMemory` is an Android primitive; on Linux the equivalent is an
    /// anonymous `memfd` named like the APK segment. Exposed for the IPC
    /// layer; plain byte buffers are used everywhere else.
    #[cfg(target_os = "linux")]
    pub fn generate_memory(data: &[u8]) -> anyhow::Result<std::os::unix::io::OwnedFd> {
        use std::io::Write;
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        let name = std::ffi::CString::new(LYRA_SUBSCRIBE_MSG_FILE)?;
        let fd = unsafe { libc::memfd_create(name.as_ptr(), 0) };
        if fd < 0 {
            bail!("memfd_create failed: {}", std::io::Error::last_os_error());
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(data)?;
        let raw = file.into_raw_fd();
        Ok(unsafe { std::os::unix::io::OwnedFd::from_raw_fd(raw) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(msg_id: i16, total: i16, current: i16, content: &[u8]) -> MessageDataV2 {
        generate_message_data(msg_id, total, current, content)
    }

    #[test]
    fn part_info_roundtrip() {
        let message = part(7, 3, 2, b"chunk");
        let info = MsgPartInfo::parse(&message, "notifi_trans").unwrap();
        assert_eq!(info.part_id, "notifi_trans:7");
        assert_eq!(info.msg_id, 7);
        assert_eq!(info.total_part, 3);
        assert_eq!(info.current_part_num, 2);
        assert_eq!(info.msg_content, b"chunk");
    }

    #[test]
    fn part_info_rejects_bad_header() {
        let bad = MessageDataV2 {
            msg_data_type: msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
            base_data: vec![0; 4],
            extend_data: vec![],
        };
        assert!(MsgPartInfo::parse(&bad, "t").is_err());

        let inverted = part(1, 1, 3, b"x"); // total < current
        assert!(MsgPartInfo::parse(&inverted, "t").is_err());

        let normal = MessageDataV2 {
            msg_data_type: msg_data_type::MSG_DATA_NORMAL_TYPE,
            base_data: vec![0; 6],
            extend_data: vec![],
        };
        assert!(MsgPartInfo::parse(&normal, "t").is_err());
    }

    #[test]
    fn split_and_reassemble_roundtrip() {
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let parts = split_message_data(42, &payload, 1024).unwrap();
        assert_eq!(parts.len(), 10);
        let mut reassembler = MsgPartReassembler::new();
        let mut out = None;
        for message in &parts {
            out = reassembler.push(message, "topicA").unwrap().or(out);
        }
        assert_eq!(out.unwrap(), payload);
        assert_eq!(reassembler.pending_sets(), 0);
    }

    #[test]
    fn reassemble_out_of_order() {
        let parts = vec![
            part(9, 3, 2, b"B"),
            part(9, 3, 1, b"A"),
            part(9, 3, 3, b"C"),
        ];
        let mut reassembler = MsgPartReassembler::new();
        assert!(reassembler.push(&parts[0], "t").unwrap().is_none());
        assert!(reassembler.push(&parts[1], "t").unwrap().is_none());
        let done = reassembler.push(&parts[2], "t").unwrap();
        assert_eq!(done.unwrap(), b"ABC");
    }

    #[test]
    fn single_part_link_message_delivers_immediately() {
        let mut reassembler = MsgPartReassembler::new();
        let done = reassembler
            .push(&part(5, 1, 1, b"whole"), "t")
            .unwrap();
        assert_eq!(done.unwrap(), b"whole");
        assert_eq!(reassembler.pending_sets(), 0);
    }

    #[test]
    fn msg_code_uses_java_string_hash() {
        // "abc".hashCode() == 96354 in Java.
        assert_eq!(generate_msg_code_to_handler("abc", 0), 96_354);
        assert_eq!(generate_msg_code_to_handler("abc", 10), 96_364);
    }

    #[test]
    fn split_rejects_empty_and_huge() {
        assert!(split_message_data(1, &[], 1024).is_err());
        assert!(split_message_data(1, &[1, 2, 3], 0).is_err());
        assert!(split_message_data(1, &[0u8; MEM_MSG_MAX_SIZE + 1], 1024).is_err());
    }
}
