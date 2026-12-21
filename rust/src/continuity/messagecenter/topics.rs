//! Static/dynamic topic configuration for MessageCenter.
//!
//! Mirrors `com.xiaomi.continuity.messagecenter.statictopic` and
//! `DynamicTopicCache` from the decompiled `com.xiaomi.mi_connect_service`
//! APK:
//!
//! * `TopicConfigInfo` — one `<filter topicName="…" switch="…"/>` entry from
//!   an app's `static_topic_filter` XML resource
//!   (`statictopic/TopicConfigInfo.java`, `TopicConfigParser.java`).
//! * `StaticTopicConfig` — the built-in table of topics with fixed wire IDs.
//!   Only `universalClipboard` (2) and `relay` (3) are confirmed by the local
//!   `clipboard::message_center` codec; named topics such as `notifi_trans`
//!   and `shared_channel` travel through `publishV3` and the `0xfe` dynamic
//!   record so they are modelled as dynamic topics here.
//! * `DynamicTopicCache` — pkg-scoped dynamic topic registrations with
//!   `DYNAMIC_ADDED`/`STATIC_ADDED` origin flags (`DynamicTopicCache.java`).
//! * `NotifyTopicHelper` — static-topic subscription registry that resolves
//!   `SUPPORT_LINK` fragments through [`MsgPartReassembler`]
//!   (`statictopic/NotifyTopicHelper.java`).

use anyhow::{bail, ensure};
use std::collections::HashMap;
use std::sync::Mutex;

use crate::services::clipboard::message_center::{
    DYNAMIC_TOPIC_ID, RELAY_TOPIC_ID, UNIVERSAL_CLIPBOARD_TOPIC_ID,
};
use super::options::MessageDataV2;
use super::options::msg_data_type;
use super::wrapper::MsgPartReassembler;

// ── Built-in static topic table ─────────────────────────────────────────────

/// A statically provisioned topic: fixed wire ID plus optional switch
/// expression gating the subscription (`TopicConfigInfo.mSwitchStr`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticTopicConfig {
    pub topic_name: &'static str,
    /// Confirmed MessageCenter wire topic ID, if the topic travels as a
    /// static record. `None` marks built-in topics that go through the
    /// dynamic `0xfe` name-bearing record (publishV3 path).
    pub topic_id: Option<u8>,
    /// Optional `switch` attribute copied from `static_topic_filter` XML.
    pub switch: Option<&'static str>,
}

/// The topics provisioned by the Linux implementation. Wire IDs are only
/// listed where confirmed byte-for-byte by
/// `crate::services::clipboard::message_center`; everything else is a
/// dynamic (named) topic — see [`DynamicTopicRecord`].
pub const STATIC_TOPIC_TABLE: &[StaticTopicConfig] = &[
    StaticTopicConfig {
        topic_name: "universalClipboard",
        topic_id: Some(UNIVERSAL_CLIPBOARD_TOPIC_ID),
        switch: None,
    },
    StaticTopicConfig {
        topic_name: "relay",
        topic_id: Some(RELAY_TOPIC_ID),
        switch: None,
    },
    // Named topics observed on the phone via publishV3/MessageOptionsV3.
    // DynamicTopicCache marks these as dynamically provisioned; the wire
    // record uses topic id 0xfe.
    StaticTopicConfig { topic_name: "notifi_trans", topic_id: None, switch: None },
    StaticTopicConfig { topic_name: "shared_channel", topic_id: None, switch: None },
    StaticTopicConfig { topic_name: "crossDeviceMessenger", topic_id: None, switch: None },
    StaticTopicConfig { topic_name: "handoff", topic_id: None, switch: None },
    StaticTopicConfig { topic_name: "aiot_action", topic_id: None, switch: None },
];

/// `TopicConfigInfo` (`statictopic/TopicConfigInfo.java`): topicName +
/// optional switch string, parsed from `<filter>` XML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicConfigInfo {
    pub topic_name: String,
    pub switch: Option<String>,
}

/// `TopicConfigParser` equivalent: extract `<filter topicName="…"
/// switch="…" localDeviceTypes="…"/>` nodes from a `topic_filters` XML
/// document. Returns only nodes whose `localDeviceTypes` accepts `local`
/// (`XmlResourceParser.checkDeviceValid` semantics: absent attribute means
/// valid; otherwise the `|`-separated list must contain the local type).
pub fn parse_topic_config_xml(xml: &str, local_device_types: &str) -> Vec<TopicConfigInfo> {
    let mut out = Vec::new();
    for element in xml_elements(xml, "filter") {
        let topic_name = element.attr("topicName");
        let Some(topic_name) = topic_name else { continue };
        if topic_name.is_empty() {
            continue;
        }
        if let Some(types) = element.attr("localDeviceTypes") {
            if !types.split('|').any(|t| t == local_device_types) {
                continue;
            }
        }
        out.push(TopicConfigInfo {
            topic_name: topic_name.to_string(),
            switch: element.attr("switch").map(str::to_string),
        });
    }
    out
}

/// Look up the confirmed wire topic ID for a name (`isStaticTopic`).
pub fn static_topic_id(topic_name: &str) -> Option<u8> {
    let normalized = topic_name.strip_prefix("topic.name:").unwrap_or(topic_name);
    STATIC_TOPIC_TABLE
        .iter()
        .find(|entry| entry.topic_name == normalized)
        .and_then(|entry| entry.topic_id)
}

/// `MessageCenterConfigParser.isStaticTopic`: is the topic provisioned in the
/// built-in table (static or reserved-dynamic)?
pub fn is_static_topic(topic_name: &str) -> bool {
    let normalized = topic_name.strip_prefix("topic.name:").unwrap_or(topic_name);
    STATIC_TOPIC_TABLE
        .iter()
        .any(|entry| entry.topic_name == normalized)
}

// ── Dynamic topic record (topic id 0xfe) ────────────────────────────────────

/// Name-bearing topic record used on the wire for dynamic topics.
///
/// Uses the confirmed wire layout from `clipboard::message_center`:
///
/// ```text
/// topic_id: u8 = 0xfe
/// topic_flags: u8 = (name_len << 4) | (sequence & 0x0f)
/// topic_name: [u8; name_len]
/// compact_len(extend_data)
/// extend_data: [u8]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DynamicTopicRecord {
    pub topic_name: String,
    pub sequence: u8,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

impl DynamicTopicRecord {
    const MAX_BASE_DATA_LEN: usize = 15;
    const MAX_SEQUENCE: u8 = 15;

    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        ensure!(self.sequence <= Self::MAX_SEQUENCE, "sequence exceeds 4 bits");
        let name = self.topic_name.as_bytes();
        ensure!(
            !name.is_empty() && name.len() <= Self::MAX_BASE_DATA_LEN,
            "invalid dynamic topic name length {} (expected 1..={})",
            name.len(),
            Self::MAX_BASE_DATA_LEN
        );
        let mut out = Vec::with_capacity(2 + name.len() + 2 + self.extend_data.len());
        out.push(DYNAMIC_TOPIC_ID);
        out.push(((name.len() as u8) << 4) | (self.sequence & 0x0F));
        out.extend_from_slice(name);
        encode_compact_length_to(&mut out, self.extend_data.len())?;
        out.extend_from_slice(&self.extend_data);
        Ok(out)
    }

    /// Decode one record starting at `bytes[0]`; `bytes[0]` must be `0xfe`.
    /// Returns the record plus consumed byte count.
    pub fn decode(bytes: &[u8]) -> anyhow::Result<(Self, usize)> {
        ensure!(!bytes.is_empty(), "empty dynamic topic record");
        ensure!(
            bytes[0] == DYNAMIC_TOPIC_ID,
            "expected dynamic topic id 0xfe, got 0x{:02X}",
            bytes[0]
        );
        ensure!(bytes.len() >= 2, "truncated dynamic topic header");
        let flags = bytes[1];
        let name_len = (flags >> 4) as usize;
        let sequence = flags & 0x0F;
        ensure!(
            name_len > 0 && name_len <= Self::MAX_BASE_DATA_LEN,
            "invalid dynamic topic name length {name_len}"
        );
        let mut pos = 2;
        ensure!(bytes.len() >= pos + name_len, "truncated dynamic topic name");
        let base_data = bytes[pos..pos + name_len].to_vec();
        let topic_name = String::from_utf8(base_data.clone())?;
        pos += name_len;
        let (extend_len, consumed) = decode_compact_length_from(&bytes[pos..])?;
        pos += consumed;
        ensure!(
            bytes.len() >= pos + extend_len,
            "truncated dynamic extend_data"
        );
        let extend_data = bytes[pos..pos + extend_len].to_vec();
        Ok((
            Self {
                topic_name,
                sequence,
                base_data,
                extend_data,
            },
            pos + extend_len,
        ))
    }
}

// ── Compact length codec ────────────────────────────────────────────────────

fn encode_compact_length_to(out: &mut Vec<u8>, value: usize) -> anyhow::Result<()> {
    // Same little-endian base-128 codec as `clipboard::message_center::encode_compact_length`:
    // one byte below 127, canonical two-byte form for 127 through 16383.
    const MAX_COMPACT_LENGTH: usize = 0x3FFF;
    if value > MAX_COMPACT_LENGTH {
        bail!("compact length exceeds {MAX_COMPACT_LENGTH}: {value}");
    }
    if value < 127 {
        out.push(value as u8);
    } else {
        out.push(((value & 0x7F) as u8) | 0x80);
        out.push((value >> 7) as u8);
    }
    Ok(())
}

fn decode_compact_length_from(bytes: &[u8]) -> anyhow::Result<(usize, usize)> {
    const MAX_COMPACT_LENGTH: usize = 0x3FFF;
    ensure!(!bytes.is_empty(), "missing compact length");
    let first = bytes[0];
    if first & 0x80 == 0 {
        let value = first as usize;
        ensure!(value < 127, "non-canonical one-byte compact length");
        return Ok((value, 1));
    }
    ensure!(bytes.len() >= 2, "truncated compact length");
    let second = bytes[1];
    ensure!(second & 0x80 == 0, "unsupported compact length wider than two bytes");
    let value = ((first & 0x7F) as usize) | ((second as usize) << 7);
    ensure!(
        (127..=MAX_COMPACT_LENGTH).contains(&value),
        "non-canonical compact length {value}"
    );
    Ok((value, 2))
}
// ── DynamicTopicCache ───────────────────────────────────────────────────────

/// `DynamicTopicCache.DYNAMIC_ADDED` — topic registered via `registerTopicConfig`.
pub const DYNAMIC_ADDED: i32 = 1;
/// `DynamicTopicCache.STATIC_ADDED` — topic added by the static-topic helper.
pub const STATIC_ADDED: i32 = 2;

/// Error code returned for duplicate/missing registrations
/// (`DynamicTopicCache.java:107,121` returns `3109000`).
pub const ERR_CODE_TOPIC_STATE: i32 = 3_109_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicTopicInfo {
    pub pkg: String,
    pub flags: i32,
}

/// `DynamicTopicCache` — per-package dynamic topic registry. Keys are
/// `"<topicName>:<pkg>"` (`getSubscribeKey`).
#[derive(Default)]
pub struct DynamicTopicCache {
    topics: Mutex<HashMap<String, DynamicTopicInfo>>,
}

impl DynamicTopicCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn subscribe_key(topic_name: &str, pkg: &str) -> String {
        format!("{topic_name}:{pkg}")
    }

    /// `registerTopicConfig(TopicConfig, pkg, flags)`. Returns `0` on success
    /// or `ERR_CODE_TOPIC_STATE` when the flags were already registered.
    pub fn register_topic_config(
        &self,
        topic_name: &str,
        pkg: &str,
        flags: i32,
    ) -> anyhow::Result<i32> {
        ensure!(!topic_name.is_empty(), "topic name is empty");
        let key = Self::subscribe_key(topic_name, pkg);
        let mut map = self.topics.lock().unwrap();
        match map.get_mut(&key) {
            Some(info) if info.flags & flags != 0 => {
                tracing::warn!("register topic dup: {key}");
                Ok(ERR_CODE_TOPIC_STATE)
            }
            Some(info) => {
                info.flags |= flags;
                Ok(0)
            }
            None => {
                map.insert(key, DynamicTopicInfo { pkg: pkg.to_string(), flags });
                Ok(0)
            }
        }
    }

    /// `unRegisterTopicConfig(pkg, topicName, flags)`.
    pub fn unregister_topic_config(
        &self,
        topic_name: &str,
        pkg: &str,
        flags: i32,
    ) -> anyhow::Result<i32> {
        let key = Self::subscribe_key(topic_name, pkg);
        let mut map = self.topics.lock().unwrap();
        match map.get_mut(&key) {
            Some(info) if info.flags & flags != 0 => {
                info.flags &= !flags;
                if info.flags == 0 {
                    map.remove(&key);
                }
                Ok(0)
            }
            _ => {
                tracing::warn!("topic already removed: {key}");
                Ok(ERR_CODE_TOPIC_STATE)
            }
        }
    }

    /// `clean(pkg, topicName)` — remove the registration entirely.
    pub fn clean(&self, pkg: &str, topic_name: &str) -> bool {
        self.topics
            .lock()
            .unwrap()
            .remove(&Self::subscribe_key(topic_name, pkg))
            .is_some()
    }

    pub fn contains(&self, topic_name: &str, pkg: &str) -> bool {
        self.topics
            .lock()
            .unwrap()
            .contains_key(&Self::subscribe_key(topic_name, pkg))
    }

    pub fn len(&self) -> usize {
        self.topics.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ── NotifyTopicHelper ───────────────────────────────────────────────────────

/// Delivery produced for a static-topic subscriber, equivalent to the extras
/// packed by `NotifyTopicHelper.TopicStaticSubscribeCallback` into the notify
/// intent (`StaticConfig.ACTION_STATIC_TOPIC_CONFIG` /
/// `ACTION_STATIC_TOPIC_LINK_CONFIG`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicDelivery {
    pub device_id: String,
    pub topic_name: String,
    /// `msgDataType` (`MSG_DATA_NORMAL_TYPE` or `MSG_DATA_SUPPORT_LINK_TYPE`).
    pub msg_data_type: i32,
    /// NORMAL: raw `MessageData` (base+extend as published). SUPPORT_LINK: the
    /// fully reassembled payload in `extend_data` (base_data empty), i.e. the
    /// bytes the APK copies into `lyra_subscribe_msg_file`.
    pub data: MessageDataV2,
}

/// `NotifyTopicHelper` equivalent: registry of static-topic subscribers plus
/// SUPPORT_LINK reassembly. `deliver` is invoked with the decoded message and
/// returns `Some(TopicDelivery)` when a complete payload is available.
pub struct NotifyTopicHelper {
    /// `(pkg, topicName)` → `component_key` ("pkg:service") of the subscriber.
    subscribers: HashMap<(String, String), String>,
    dynamic_topics: DynamicTopicCache,
    reassembler: MsgPartReassembler,
}

impl Default for NotifyTopicHelper {
    fn default() -> Self {
        Self::new()
    }
}

impl NotifyTopicHelper {
    pub fn new() -> Self {
        Self {
            subscribers: HashMap::new(),
            dynamic_topics: DynamicTopicCache::new(),
            reassembler: MsgPartReassembler::new(),
        }
    }

    /// `onProxyEnabled` — register `component_key` as subscriber of
    /// `(pkg, topic_name)`. Named topics are mirrored into the dynamic cache
    /// with `STATIC_ADDED`.
    pub fn add_subscriber(&mut self, pkg: &str, topic_name: &str, component_key: &str) -> anyhow::Result<()> {
        ensure!(!pkg.is_empty() && !topic_name.is_empty(), "pkg/topic name empty");
        self.subscribers
            .insert((pkg.to_string(), topic_name.to_string()), component_key.to_string());
        if static_topic_id(topic_name).is_none() {
            self.dynamic_topics
                .register_topic_config(topic_name, pkg, STATIC_ADDED)?;
        }
        Ok(())
    }

    /// `unRegisterTopic(pkg, topicName?)` — remove one or all topics of pkg.
    pub fn remove_subscriber(&mut self, pkg: &str, topic_name: Option<&str>) {
        let removed: Vec<String> = self
            .subscribers
            .keys()
            .filter(|(p, t)| p == pkg && topic_name.map_or(true, |n| t == n))
            .map(|(_, t)| t.clone())
            .collect();
        self.subscribers
            .retain(|(p, t), _| !(p == pkg && topic_name.map_or(true, |n| t == n)));
        for name in removed {
            if static_topic_id(&name).is_none() {
                self.dynamic_topics.clean(pkg, &name);
            }
        }
    }

    /// Whether `(pkg, topic)` currently has a subscriber (`containSubscribeKey`).
    pub fn has_subscriber(&self, pkg: &str, topic_name: &str) -> bool {
        self.subscribers
            .contains_key(&(pkg.to_string(), topic_name.to_string()))
    }

    /// Feed one inbound `MessageDataV2` addressed to `topic_name` from
    /// `device_id`. NORMAL data returns a delivery immediately; SUPPORT_LINK
    /// fragments return `Ok(None)` until the set completes.
    pub fn deliver(
        &mut self,
        device_id: &str,
        topic_name: &str,
        message: &MessageDataV2,
    ) -> anyhow::Result<Option<TopicDelivery>> {
        ensure!(!device_id.is_empty() && !topic_name.is_empty(), "deviceId/topicName empty");
        match message.msg_data_type {
            msg_data_type::MSG_DATA_NORMAL_TYPE => Ok(Some(TopicDelivery {
                device_id: device_id.to_string(),
                topic_name: topic_name.to_string(),
                msg_data_type: message.msg_data_type,
                data: message.clone(),
            })),
            msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE => {
                let assembled = self.reassembler.accept(message, device_id)?;
                Ok(assembled.map(|payload| TopicDelivery {
                    device_id: device_id.to_string(),
                    topic_name: topic_name.to_string(),
                    msg_data_type: message.msg_data_type,
                    data: MessageDataV2 {
                        msg_data_type: message.msg_data_type,
                        base_data: Vec::new(),
                        extend_data: payload,
                    },
                }))
            }
            other => bail!("unsupported msgDataType {other}"),
        }
    }

    pub fn dynamic_topics(&self) -> &DynamicTopicCache {
        &self.dynamic_topics
    }

}

// ── Minimal XML helpers ─────────────────────────────────────────────────────

pub(crate) struct XmlElement<'a> {
    raw: &'a str,
}

impl<'a> XmlElement<'a> {
    pub(crate) fn attr(&self, name: &str) -> Option<&'a str> {
        for needle in [format!("{name}=\""), format!("{name}='")] {
            if let Some(start) = self.raw.find(&needle) {
                let value_start = start + needle.len();
                let quote = self.raw[start + needle.len() - 1..].chars().next()?;
                if let Some(end) = self.raw[value_start..].find(quote) {
                    return Some(&self.raw[value_start..value_start + end]);
                }
            }
        }
        None
    }
}

/// Iterator-free element extraction: returns raw `<tag …>` open tags,
/// skipping closing tags and the XML prolog. Sufficient for the flat
/// `topic_filters`/`networking_service_filters` resources used by the APK.
pub(crate) fn xml_elements<'a>(xml: &'a str, tag: &str) -> Vec<XmlElement<'a>> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let mut search = xml;
    let mut offset = 0usize;
    while let Some(pos) = search.find(&open) {
        let abs = offset + pos;
        let after = &xml[abs + open.len()..];
        let next = after.chars().next().unwrap_or(' ');
        if next.is_whitespace() || next == '/' || next == '>' {
            if let Some(end) = after.find('>') {
                out.push(XmlElement { raw: &xml[abs + open.len()..abs + open.len() + end] });
            }
        }
        offset = abs + open.len();
        search = &xml[offset..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::clipboard::message_center::NORMAL_MESSAGE_DATA_TYPE;

    #[test]
    fn static_table_exposes_confirmed_ids() {
        assert_eq!(static_topic_id("universalClipboard"), Some(2));
        assert_eq!(static_topic_id("topic.name:universalClipboard"), Some(2));
        assert_eq!(static_topic_id("relay"), Some(3));
        assert_eq!(static_topic_id("topic.name:relay"), Some(3));
        assert_eq!(static_topic_id("notifi_trans"), None);
        assert!(is_static_topic("shared_channel"));
        assert!(is_static_topic("topic.name:shared_channel"));
        assert!(!is_static_topic("unknown_topic"));
    }

    #[test]
    fn dynamic_record_roundtrip() {
        let record = DynamicTopicRecord {
            topic_name: "notifi_trans".to_string(),
            sequence: 9,
            base_data: b"notifi_trans".to_vec(),
            extend_data: vec![0xAB; 300],
        };
        let bytes = record.encode().unwrap();
        assert_eq!(bytes[0], DYNAMIC_TOPIC_ID);
        assert_eq!(bytes[1], ((b"notifi_trans".len() as u8) << 4) | 9);
        let (decoded, consumed) = DynamicTopicRecord::decode(&bytes).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, record);
    }

    #[test]
    fn dynamic_record_rejects_static_id() {
        let bytes = [NORMAL_MESSAGE_DATA_TYPE, 2u8, 0x10];
        assert!(DynamicTopicRecord::decode(&bytes).is_err());
    }

    #[test]
    fn topic_config_xml_parse() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
            <topic_filters>
                <filter topicName="notifi_trans" switch="miui_bt:ble" localDeviceTypes="pc|other_pc"/>
                <filter topicName="handoff"/>
                <filter localDeviceTypes="phone"/>
                <filter topicName="skip_me" localDeviceTypes="phone"/>
            </topic_filters>"#;
        let parsed = parse_topic_config_xml(xml, "pc");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].topic_name, "notifi_trans");
        assert_eq!(parsed[0].switch.as_deref(), Some("miui_bt:ble"));
        assert_eq!(parsed[1].topic_name, "handoff");
        assert_eq!(parsed[1].switch, None);
    }

    #[test]
    fn dynamic_topic_cache_flags() {
        let cache = DynamicTopicCache::new();
        assert_eq!(cache.register_topic_config("t1", "pkg.a", DYNAMIC_ADDED).unwrap(), 0);
        assert!(cache.contains("t1", "pkg.a"));
        // Duplicate flag registration is rejected.
        assert_eq!(
            cache.register_topic_config("t1", "pkg.a", DYNAMIC_ADDED).unwrap(),
            ERR_CODE_TOPIC_STATE
        );
        // A different origin flag merges.
        assert_eq!(cache.register_topic_config("t1", "pkg.a", STATIC_ADDED).unwrap(), 0);
        assert_eq!(cache.unregister_topic_config("t1", "pkg.a", DYNAMIC_ADDED).unwrap(), 0);
        // Still present via STATIC_ADDED.
        assert!(cache.contains("t1", "pkg.a"));
        assert!(cache.clean("pkg.a", "t1"));
        assert!(!cache.contains("t1", "pkg.a"));
        assert_eq!(
            cache.unregister_topic_config("t1", "pkg.a", DYNAMIC_ADDED).unwrap(),
            ERR_CODE_TOPIC_STATE
        );
    }

    #[test]
    fn notify_helper_delivers_normal_and_link() {
        use super::super::wrapper::split_message_data;
        let mut helper = NotifyTopicHelper::new();
        helper.add_subscriber("pkg.a", "notifi_trans", "pkg.a/.Svc").unwrap();
        assert!(helper.has_subscriber("pkg.a", "notifi_trans"));
        assert!(helper.dynamic_topics().contains("notifi_trans", "pkg.a"));

        let normal = MessageDataV2 {
            msg_data_type: msg_data_type::MSG_DATA_NORMAL_TYPE,
            base_data: vec![1],
            extend_data: vec![2],
        };
        let delivery = helper.deliver("dev1", "notifi_trans", &normal).unwrap().unwrap();
        assert_eq!(delivery.data.base_data, vec![1]);
        assert_eq!(delivery.data.extend_data, vec![2]);

        let payload = b"fragmented-message".to_vec();
        let parts = split_message_data(3, &payload, 8).unwrap();
        let mut assembled = None;
        for part in &parts {
            assembled = helper.deliver("dev1", "notifi_trans", part).unwrap().or(assembled);
        }
        assert_eq!(assembled.unwrap().data.extend_data, payload);

        helper.remove_subscriber("pkg.a", Some("notifi_trans"));
        assert!(!helper.has_subscriber("pkg.a", "notifi_trans"));
        assert!(!helper.dynamic_topics().contains("notifi_trans", "pkg.a"));
    }
}
