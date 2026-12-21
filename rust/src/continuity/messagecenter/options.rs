//! MessageCenter publish options and message data containers.
//!
//! Mirrors `com.xiaomi.continuity.messagecenter.{DispatchType, TrustedTypes,
//! SendTypes, MsgDataType, MessageOptions, MessageOptionsV2, MessageOptionsV3,
//! MessageData, MessageDataV2}` from the decompiled `com.xiaomi.mi_connect_service`
//! APK. The Android originals are `Parcelable`s; here they are plain structs
//! with a deterministic little-endian binary codec used for local persistence,
//! IPC between the daemon and helper processes, and tests. The codec layout
//! follows each Parcel's field order:
//!
//! ```text
//! MessageOptions{trustedTypes, dataDispatch, deviceListFilter}
//! MessageOptionsV2{localVer=0, trustedTypes, dataDispatch, deviceListFilter, sendType}
//! MessageOptionsV3{localVer=0, trustedTypes, dataDispatch, deviceListFilter, dstDeviceList, sendType}
//! MessageDataV2{localVer=0, baseData, extendData, msgDataType}
//!
//! Strings are length-prefixed (`i32` count of UTF-8 bytes, `-1` = absent);
//! byte arrays are `i32` length + payload.

use anyhow::{bail, ensure};

/// `DispatchType` — how a topic publication replaces queued data
/// (`DispatchType.java`; note the upstream typo `DISPATCH_APEEND`).
pub mod dispatch_type {
    /// Incoming message overwrites any pending data for the topic.
    pub const DISPATCH_COVER: i32 = 1;
    /// Incoming message is appended to pending topic data.
    pub const DISPATCH_APPEND: i32 = 2;
}

/// `TrustedTypes` — account trust requirement of a publish/subscribe
/// (`TrustedTypes.java`).
pub mod trusted_types {
    /// Peer must share the same Xiaomi account.
    pub const SAME_ACCOUNT_TYPE: i32 = 1;
    /// Peer may use a different Xiaomi account.
    pub const UN_SAME_ACCOUNT_TYPE: i32 = 2;
}

/// `SendTypes` — transport medium mask requested for a publish
/// (`SendTypes.java`). Values double as NetBus medium flags.
pub mod send_types {
    pub const SEND_NONE_TYPE: i32 = 0;
    pub const SEND_BLE_TYPE: i32 = 2;
    pub const SEND_WLAN_TYPE: i32 = 128;
    pub const SEND_REWLAN_TYPE: i32 = 65536;
    pub const SEND_REMOTE_TYPE: i32 = 262144;
    pub const SEND_USB_TYPE: i32 = 2097152;
}

/// `MsgDataType` — payload kind of [`MessageDataV2`] (`MsgDataType.java`).
pub mod msg_data_type {
    /// `baseData`/`extendData` are carried inline in the topic record.
    pub const MSG_DATA_NORMAL_TYPE: i32 = 0;
    /// `extendData` holds one large payload that is fragmented for the link
    /// layer; `baseData` carries the 6-byte `MsgPartInfo` header (see
    /// `super::wrapper`).
    pub const MSG_DATA_SUPPORT_LINK_TYPE: i32 = 1;
}

/// `MessageData`/`MessageDataV2.LENGTH_LIMIT` — both data halves are capped at
/// 1 MiB (`MessageDataV2.java:25`, `MessageData.java:22`).
pub const MESSAGE_DATA_LENGTH_LIMIT: usize = 1_048_576;

/// `MessageOptions` (`MessageOptions.java`): trustedTypes + dataDispatch +
/// deviceListFilter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageOptions {
    pub trusted_types: i32,
    pub data_dispatch: i32,
    pub device_list_filter: Vec<String>,
}

/// `MessageOptionsV2` (`MessageOptionsV2.java`): adds `sendType`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageOptionsV2 {
    pub trusted_types: i32,
    pub data_dispatch: i32,
    pub device_list_filter: Vec<String>,
    pub send_type: i32,
}

/// `MessageOptionsV3` (`MessageOptionsV3.java`): adds `dstDeviceList` for
/// directed publish.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageOptionsV3 {
    pub trusted_types: i32,
    pub data_dispatch: i32,
    pub device_list_filter: Vec<String>,
    pub send_type: i32,
    pub dst_device_list: Vec<String>,
}

/// `MessageData` (`MessageData.java`): inline base+extend data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageData {
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

/// `MessageDataV2` (`MessageDataV2.java`): inline data plus a `msgDataType`
/// discriminator (`localVer` is always `0` on the wire).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageDataV2 {
    pub msg_data_type: i32,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

impl MessageData {
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_data_len("baseData", self.base_data.len())?;
        validate_data_len("extendData", self.extend_data.len())?;
        Ok(())
    }
}

impl MessageDataV2 {
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.msg_data_type == msg_data_type::MSG_DATA_NORMAL_TYPE
                || self.msg_data_type == msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
            "unsupported msgDataType {}",
            self.msg_data_type
        );
        validate_data_len("baseData", self.base_data.len())?;
        validate_data_len("extendData", self.extend_data.len())?;
        Ok(())
    }

    /// Deterministic little-endian codec; see module docs for the layout.
    /// Field order follows `MessageDataV2.readFromParcel`.
    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        self.validate()?;
        let mut out = Vec::with_capacity(16 + self.base_data.len() + self.extend_data.len());
        out.extend_from_slice(&0i32.to_le_bytes()); // localVer
        encode_bytes(&mut out, &self.base_data);
        encode_bytes(&mut out, &self.extend_data);
        out.extend_from_slice(&self.msg_data_type.to_le_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut cur = Cursor(bytes);
        let local_ver = cur.i32()?;
        ensure!(local_ver == 0, "unsupported MessageDataV2 localVer {local_ver}");
        let base_data = cur.byte_array()?;
        let extend_data = cur.byte_array()?;
        let msg_data_type = cur.i32()?;
        ensure!(cur.remaining() == 0, "trailing bytes in MessageDataV2");
        let data = Self { msg_data_type, base_data, extend_data };
        data.validate()?;
        Ok(data)
    }
}

impl MessageOptions {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.trusted_types.to_le_bytes());
        out.extend_from_slice(&self.data_dispatch.to_le_bytes());
        encode_string_list(&mut out, &self.device_list_filter);
        out
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut cur = Cursor(bytes);
        let trusted_types = cur.i32()?;
        let data_dispatch = cur.i32()?;
        let device_list_filter = cur.string_list()?;
        ensure!(cur.remaining() == 0, "trailing bytes in MessageOptions");
        Ok(Self { trusted_types, data_dispatch, device_list_filter })
    }
}

impl MessageOptionsV2 {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8]; // localVer = 0
        out.extend_from_slice(&self.as_v1().encode());
        out.extend_from_slice(&self.send_type.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut cur = Cursor(bytes);
        let local_ver = cur.u8()?;
        ensure!(local_ver == 0, "unsupported MessageOptionsV2 localVer {local_ver}");
        let trusted_types = cur.i32()?;
        let data_dispatch = cur.i32()?;
        let device_list_filter = cur.string_list()?;
        let send_type = cur.i32()?;
        ensure!(cur.remaining() == 0, "trailing bytes in MessageOptionsV2");
        Ok(Self { trusted_types, data_dispatch, device_list_filter, send_type })
    }

    fn as_v1(&self) -> MessageOptions {
        MessageOptions {
            trusted_types: self.trusted_types,
            data_dispatch: self.data_dispatch,
            device_list_filter: self.device_list_filter.clone(),
        }
    }
}

impl MessageOptionsV3 {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8]; // localVer = 0
        out.extend_from_slice(&self.trusted_types.to_le_bytes());
        out.extend_from_slice(&self.data_dispatch.to_le_bytes());
        encode_string_list(&mut out, &self.device_list_filter);
        encode_string_list(&mut out, &self.dst_device_list);
        out.extend_from_slice(&self.send_type.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut cur = Cursor(bytes);
        let local_ver = cur.u8()?;
        ensure!(local_ver == 0, "unsupported MessageOptionsV3 localVer {local_ver}");
        let trusted_types = cur.i32()?;
        let data_dispatch = cur.i32()?;
        let device_list_filter = cur.string_list()?;
        let dst_device_list = cur.string_list()?;
        let send_type = cur.i32()?;
        ensure!(cur.remaining() == 0, "trailing bytes in MessageOptionsV3");
        Ok(Self { trusted_types, data_dispatch, device_list_filter, send_type, dst_device_list })
    }
}

fn validate_data_len(name: &str, len: usize) -> anyhow::Result<()> {
    if len >= MESSAGE_DATA_LENGTH_LIMIT {
        bail!("{name} exceeds MessageData LENGTH_LIMIT: {len} >= {MESSAGE_DATA_LENGTH_LIMIT}");
    }
    Ok(())
}

fn encode_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as i32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_string_list(out: &mut Vec<u8>, list: &[String]) {
    // `writeSerializable(List)` is replaced by a deterministic list encoding:
    // i32 count followed by per-string i32 length + UTF-8 bytes.
    out.extend_from_slice(&(list.len() as i32).to_le_bytes());
    for item in list {
        out.extend_from_slice(&(item.len() as i32).to_le_bytes());
        out.extend_from_slice(item.as_bytes());
    }
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn remaining(&self) -> usize {
        self.0.len()
    }

    fn take(&mut self, n: usize) -> anyhow::Result<&'a [u8]> {
        if self.0.len() < n {
            bail!("buffer underflow: need {n} bytes, have {}", self.0.len());
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> anyhow::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn i32(&mut self) -> anyhow::Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn byte_array(&mut self) -> anyhow::Result<Vec<u8>> {
        let len = self.i32()?;
        if len <= 0 {
            ensure!(len == 0, "negative byte array length {len}");
            return Ok(Vec::new());
        }
        Ok(self.take(len as usize)?.to_vec())
    }

    fn string_list(&mut self) -> anyhow::Result<Vec<String>> {
        let count = self.i32()?;
        ensure!(count >= 0, "negative string list length {count}");
        let mut list = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let len = self.i32()?;
            ensure!(len >= 0, "negative string length {len}");
            let raw = self.take(len as usize)?;
            list.push(String::from_utf8(raw.to_vec())?);
        }
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_options_roundtrip() {
        let options = MessageOptions {
            trusted_types: trusted_types::SAME_ACCOUNT_TYPE,
            data_dispatch: dispatch_type::DISPATCH_APPEND,
            device_list_filter: vec!["devA".into(), "devB".into()],
        };
        assert_eq!(MessageOptions::decode(&options.encode()).unwrap(), options);
    }

    #[test]
    fn message_options_v2_roundtrip() {
        let options = MessageOptionsV2 {
            trusted_types: trusted_types::UN_SAME_ACCOUNT_TYPE,
            data_dispatch: dispatch_type::DISPATCH_COVER,
            device_list_filter: vec!["devA".into()],
            send_type: send_types::SEND_WLAN_TYPE,
        };
        let encoded = options.encode();
        assert_eq!(encoded[0], 0u8);
        assert_eq!(MessageOptionsV2::decode(&encoded).unwrap(), options);
    }

    #[test]
    fn message_options_v3_roundtrip() {
        let options = MessageOptionsV3 {
            trusted_types: trusted_types::SAME_ACCOUNT_TYPE,
            data_dispatch: dispatch_type::DISPATCH_COVER,
            device_list_filter: vec!["f1".into()],
            send_type: send_types::SEND_BLE_TYPE,
            dst_device_list: vec!["dst1".into(), "dst2".into()],
        };
        let encoded = options.encode();
        assert_eq!(encoded[0], 0u8);
        // send_type is the trailing i32 (after dst_device_list)
        assert_eq!(
            &encoded[encoded.len() - 4..],
            &send_types::SEND_BLE_TYPE.to_le_bytes()
        );
        assert_eq!(MessageOptionsV3::decode(&encoded).unwrap(), options);
    }

    #[test]
    fn message_data_v2_roundtrip() {
        let data = MessageDataV2 {
            msg_data_type: msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
            base_data: vec![0, 1, 0, 3, 0, 2],
            extend_data: vec![0xAB; 4096],
        };
        assert_eq!(MessageDataV2::decode(&data.encode().unwrap()).unwrap(), data);
    }

    #[test]
    fn message_data_v2_rejects_oversized_fields() {
        let data = MessageDataV2 {
            msg_data_type: msg_data_type::MSG_DATA_NORMAL_TYPE,
            base_data: vec![0u8; MESSAGE_DATA_LENGTH_LIMIT],
            extend_data: vec![],
        };
        assert!(data.validate().is_err());
        assert!(data.encode().is_err());
    }

    #[test]
    fn message_data_v2_rejects_unknown_data_type() {
        let data = MessageDataV2 {
            msg_data_type: 7,
            base_data: vec![],
            extend_data: vec![],
        };
        assert!(data.validate().is_err());
    }

    #[test]
    fn send_type_constants_match_apk() {
        assert_eq!(send_types::SEND_BLE_TYPE, 2);
        assert_eq!(send_types::SEND_WLAN_TYPE, 128);
        assert_eq!(send_types::SEND_REWLAN_TYPE, 65_536);
        assert_eq!(send_types::SEND_REMOTE_TYPE, 262_144);
        assert_eq!(send_types::SEND_USB_TYPE, 2_097_152);
    }
}
