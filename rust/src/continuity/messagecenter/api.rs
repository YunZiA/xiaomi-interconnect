//! `IMessageCenter` equivalent — the publish/subscribe front-end of
//! MessageCenter.
//!
//! Mirrors `com.xiaomi.continuity.messagecenter.IMessageCenter` from the
//! decompiled `com.xiaomi.mi_connect_service` APK. Publishing encodes topic
//! records through [`crate::services::clipboard::message_center`] (the
//! confirmed static-topic codec) or [`DynamicTopicRecord`] for named topics,
//! then hands the wire bytes to a [`MessageCenterTransport`] supplied by the
//! session layer. `publishV3` filters the destination device set via
//! `dstDeviceList` and selects the medium with `sendType`; media the Linux
//! stack cannot drive return `MessageCenterError::Unsupported`.

use anyhow::{bail, ensure};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI16, Ordering};
use std::sync::{Arc, Mutex};

use crate::services::clipboard::message_center::{
    decode_topic_records, encode_static_topic_message, StaticTopicRecord, TopicRecord,
    DYNAMIC_TOPIC_ID, MAX_TOPIC_SEQUENCE,
};
use crate::continuity::session::multiplexer::NetBusTopicEvent;

use super::options::{
    msg_data_type, send_types, MessageData, MessageDataV2, MessageOptions,
    MessageOptionsV2, MessageOptionsV3, MESSAGE_DATA_LENGTH_LIMIT,
};
use super::topics::{
    is_static_topic, static_topic_id, DynamicTopicCache, DynamicTopicRecord,
    DYNAMIC_ADDED,
};
use super::wrapper::{split_message_data, MSG_DEFAULT_FIT_MTU};

/// `ResultCode`-style errors surfaced by [`MessageCenter`].
#[derive(Debug)]
pub enum MessageCenterError {
    /// Medium requested through `sendType` is not implemented on Linux
    /// (`SEND_REWLAN`, `SEND_REMOTE`, `SEND_USB`, …).
    Unsupported(i32),
    /// Publishing failed inside the transport.
    Transport(anyhow::Error),
}

impl std::fmt::Display for MessageCenterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(medium) => write!(f, "unsupported sendType/medium: {medium}"),
            Self::Transport(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for MessageCenterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error.as_ref()),
            Self::Unsupported(_) => None,
        }
    }
}

impl From<anyhow::Error> for MessageCenterError {
    fn from(error: anyhow::Error) -> Self {
        Self::Transport(error)
    }
}

/// Send half of the MessageCenter channel. The runtime plugs this into the
/// NetBus logical-channel writer; unit tests use [`LoopbackTransport`].
pub trait MessageCenterTransport: Send + Sync {
    /// Which peer device IDs are currently reachable.
    fn connected_devices(&self) -> Vec<String>;

    /// Send one encoded MessageCenter message to one device over `medium`
    /// (`send_types`/`medium_type` flags).
    fn send(&self, device_id: &str, medium: i32, payload: &[u8]) -> anyhow::Result<()>;
}

/// In-memory transport used by tests and by services that only subscribe.
#[derive(Default)]
pub struct LoopbackTransport {
    sent: Mutex<Vec<(String, i32, Vec<u8>)>>,
    devices: Mutex<Vec<String>>,
}

impl LoopbackTransport {
    pub fn with_devices(devices: &[&str]) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            devices: Mutex::new(devices.iter().map(|s| s.to_string()).collect()),
        }
    }

    /// Snapshot of `(device_id, medium, payload)` sends, oldest first.
    pub fn sent(&self) -> Vec<(String, i32, Vec<u8>)> {
        self.sent.lock().unwrap().clone()
    }
}

impl MessageCenterTransport for LoopbackTransport {
    fn connected_devices(&self) -> Vec<String> {
        self.devices.lock().unwrap().clone()
    }

    fn send(&self, device_id: &str, medium: i32, payload: &[u8]) -> anyhow::Result<()> {
        self.sent
            .lock()
            .unwrap()
            .push((device_id.to_string(), medium, payload.to_vec()));
        Ok(())
    }
}

/// `ISubscriberListenerV2` equivalent — inbound topic messages.
pub type SubscribeListenerV2 = Arc<dyn Fn(NetBusTopicEvent) + Send + Sync>;

/// `PublishResultV2` equivalent: success carries the arrive code, failure a
/// `reasonCode`.
pub type PublishResultListener = Arc<dyn Fn(std::result::Result<i32, i32>, &MessageDataV2) + Send + Sync>;

/// `IMessageCenter` service facade. Owns the dynamic topic cache, subscriber
/// table and the per-topic sequence counters (`MAX_TOPIC_SEQUENCE` bits of
/// the record flag byte).
pub struct MessageCenter {
    transport: Arc<dyn MessageCenterTransport>,
    dynamic_topics: DynamicTopicCache,
    subscribers: Mutex<HashMap<String, Vec<SubscribeListenerV2>>>,
    sequences: Mutex<HashMap<String, u8>>,
    /// `MsgCenterWrapper` task counter feeding `msgId` (`MsgWrapperTask`).
    task_counter: AtomicI16,
    /// Registered-but-not-yet-published persistent topics (`unPublish`
    /// removes them).
    published: Mutex<Vec<String>>,
    /// Fitable MTU reported by the link layer; defaults to
    /// [`MSG_DEFAULT_FIT_MTU`] like `DevRepoNative.getFitableMtu() == 0`.
    fitable_mtu: Mutex<usize>,
}

impl MessageCenter {
    pub fn new(transport: Arc<dyn MessageCenterTransport>) -> Self {
        Self {
            transport,
            dynamic_topics: DynamicTopicCache::new(),
            subscribers: Mutex::new(HashMap::new()),
            sequences: Mutex::new(HashMap::new()),
            task_counter: AtomicI16::new(0),
            published: Mutex::new(Vec::new()),
            fitable_mtu: Mutex::new(MSG_DEFAULT_FIT_MTU),
        }
    }

    /// `DevRepoNative.getFitableMtu` hook for the session layer.
    pub fn set_fitable_mtu(&self, mtu: usize) {
        *self.fitable_mtu.lock().unwrap() = mtu.max(1);
    }

    /// `IMessageCenter.publish(pkg, topicName, MessageOptions, MessageData)`.
    /// Sends to every connected device (V1 has no directed list).
    pub fn publish(
        &self,
        topic_name: &str,
        options: &MessageOptions,
        data: &MessageData,
    ) -> Result<i32, MessageCenterError> {
        let options_v2 = MessageOptionsV2 {
            trusted_types: options.trusted_types,
            data_dispatch: options.data_dispatch,
            device_list_filter: options.device_list_filter.clone(),
            send_type: send_types::SEND_NONE_TYPE,
        };
        self.publish_v2(
            topic_name,
            &options_v2,
            &MessageDataV2 {
                msg_data_type: msg_data_type::MSG_DATA_NORMAL_TYPE,
                base_data: data.base_data.clone(),
                extend_data: data.extend_data.clone(),
            },
        )
    }

    /// `IMessageCenter.publishV2(pkg, topicName, MessageOptionsV2, MessageDataV2, …)`.
    ///
    /// Broadcasts to every connected device (no `dstDeviceList` on V2).
    /// `sendType` narrows the medium when set.
    pub fn publish_v2(
        &self,
        topic_name: &str,
        options: &MessageOptionsV2,
        data: &MessageDataV2,
    ) -> Result<i32, MessageCenterError> {
        let options_v3 = MessageOptionsV3 {
            trusted_types: options.trusted_types,
            data_dispatch: options.data_dispatch,
            device_list_filter: options.device_list_filter.clone(),
            send_type: options.send_type,
            dst_device_list: Vec::new(),
        };
        self.publish_v3(topic_name, &options_v3, data)
    }

    /// `IMessageCenter.publishV3` — directed publish. `dstDeviceList` filters
    /// the send targets (empty = all connected); `sendType` selects the
    /// medium. Media not implemented on Linux return
    /// [`MessageCenterError::Unsupported`].
    pub fn publish_v3(
        &self,
        topic_name: &str,
        options: &MessageOptionsV3,
        data: &MessageDataV2,
    ) -> Result<i32, MessageCenterError> {
        data.validate().map_err(MessageCenterError::Transport)?;
        ensure_topic_name(topic_name)?;
        let medium = resolve_send_medium(options.send_type)?;

        let mut targets = self.transport.connected_devices();
        if !options.dst_device_list.is_empty() {
            targets.retain(|id| options.dst_device_list.contains(id));
        }
        if !options.device_list_filter.is_empty() {
            targets.retain(|id| options.device_list_filter.contains(id));
        }
        if targets.is_empty() {
            tracing::warn!("publishV3 {topic_name}: no destination device matches filter");
            return Ok(0);
        }

        let payloads = self.build_records(topic_name, options.data_dispatch, data)?;
        let mut sent = 0i32;
        for device_id in &targets {
            for payload in &payloads {
                self.transport
                    .send(device_id, medium, payload)
                    .map_err(MessageCenterError::Transport)?;
                sent += 1;
            }
        }
        self.published
            .lock()
            .unwrap()
            .push(topic_name.to_string());
        Ok(sent)
    }

    /// `IMessageCenter.unPublish(pkg, topicName)` — drop the topic from the
    /// published table. Returns `0`; unknown topics are a no-op like the APK.
    pub fn un_publish(&self, topic_name: &str) -> i32 {
        self.published
            .lock()
            .unwrap()
            .retain(|name| name != topic_name);
        0
    }

    /// `addSubscribeListenerV2(pkg, topicName, listener)` — subscribe to one
    /// static or named topic. Inbound [`NetBusTopicEvent`]s decoded by the
    /// session layer are routed through [`Self::dispatch_inbound`].
    pub fn add_subscribe_listener_v2(
        &self,
        topic_name: &str,
        listener: SubscribeListenerV2,
    ) -> anyhow::Result<i32> {
        ensure_topic_name(topic_name)?;
        self.subscribers
            .lock()
            .unwrap()
            .entry(topic_name.to_string())
            .or_default()
            .push(listener);
        Ok(0)
    }

    /// `removeSubscribeListener(pkg, topicName)` — drop all listeners of the
    /// topic (the APK drops the per-pkg listener; this registry is
    /// single-process so it clears the whole list).
    pub fn remove_subscribe_listener(&self, topic_name: &str) -> i32 {
        self.subscribers.lock().unwrap().remove(topic_name);
        0
    }

    /// `registerTopicConfig(pkg, TopicConfig)` — mark `topic_name` as a
    /// dynamic topic registered by `pkg` (`DYNAMIC_ADDED`).
    pub fn register_topic_config(&self, topic_name: &str, pkg: &str) -> anyhow::Result<i32> {
        self.dynamic_topics
            .register_topic_config(topic_name, pkg, DYNAMIC_ADDED)
    }

    /// `unRegisterTopicConfig(pkg, topicName)`.
    pub fn unregister_topic_config(&self, topic_name: &str, pkg: &str) -> anyhow::Result<i32> {
        self.dynamic_topics
            .unregister_topic_config(topic_name, pkg, DYNAMIC_ADDED)
    }

    /// Route a decoded inbound topic event to the registered listeners.
    /// Returns the number of listeners notified.
    pub fn dispatch_inbound(&self, topic_name: &str, event: &NetBusTopicEvent) -> usize {
        let map = self.subscribers.lock().unwrap();
        match map.get(topic_name) {
            Some(listeners) => {
                for listener in listeners {
                    listener(event.clone());
                }
                listeners.len()
            }
            None => 0,
        }
    }

    /// Decode an inbound wire message into topic records (handling both
    /// static numeric topics and `0xFE` dynamic named topics).
    pub fn decode_inbound(bytes: &[u8]) -> anyhow::Result<Vec<StaticTopicRecord>> {
        Ok(decode_topic_records(bytes)?
            .into_iter()
            .map(|record| match record {
                TopicRecord::Static(record) => record,
                TopicRecord::Dynamic(dynamic) => StaticTopicRecord {
                    topic_id: DYNAMIC_TOPIC_ID,
                    sequence: dynamic.sequence,
                    base_data: dynamic.topic_name.into_bytes(),
                    extend_data: dynamic.extend_data,
                },
            })
            .collect())
    }

    pub fn dynamic_topics(&self) -> &DynamicTopicCache {
        &self.dynamic_topics
    }

    /// Build the per-device wire payloads for one publish. `SUPPORT_LINK`
    /// messages are fragmented via [`split_message_data`]; each part becomes
    /// one record. `DISPATCH_COVER`/`APPEND` only select the sequence counter
    /// behaviour locally — Xiaomi carries dispatch hints out of band, so both
    /// map to identical wire records.
    fn build_records(
        &self,
        topic_name: &str,
        data_dispatch: i32,
        data: &MessageDataV2,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        // Expand into per-part messages for link data.
        let parts: Vec<MessageDataV2> = match data.msg_data_type {
            msg_data_type::MSG_DATA_NORMAL_TYPE => vec![data.clone()],
            msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE => {
                let msg_id = self.next_msg_id();
                split_message_data(msg_id, &data.extend_data, *self.fitable_mtu.lock().unwrap())?
            }
            other => bail!("unsupported msgDataType {other}"),
        };

        let mut payloads = Vec::with_capacity(parts.len());
        for part in parts {
            let sequence = self.next_sequence(topic_name, data_dispatch);
            match static_topic_id(topic_name) {
                Some(topic_id) => {
                    let record = StaticTopicRecord {
                        topic_id,
                        sequence,
                        base_data: part.base_data,
                        extend_data: part.extend_data,
                    };
                    payloads.push(encode_static_topic_message(&[record])?);
                }
                None => {
                    let normalized = topic_name.strip_prefix("topic.name:").unwrap_or(topic_name);
                    ensure!(
                        is_static_topic(normalized)
                            || self.dynamic_topics.contains(normalized, "self")
                            || !normalized.is_empty(),
                        "invalid topic"
                    );
                    let record = DynamicTopicRecord {
                        topic_name: normalized.to_string(),
                        sequence,
                        base_data: normalized.as_bytes().to_vec(),
                        extend_data: part.extend_data,
                    };
                    // One dynamic record per wire message, preceded by the
                    // same leading data-type byte as static messages.
                    let mut body = record.encode()?;
                    let mut payload = Vec::with_capacity(body.len() + 1);
                    payload.push(
                        crate::services::clipboard::message_center::NORMAL_MESSAGE_DATA_TYPE,
                    );
                    payload.append(&mut body);
                    payloads.push(payload);
                }
            }
        }
        Ok(payloads)
    }

    /// Four-bit per-topic rolling sequence (`topic_flags` low nibble).
    fn next_sequence(&self, topic_name: &str, _data_dispatch: i32) -> u8 {
        let mut seqs = self.sequences.lock().unwrap();
        let entry = seqs.entry(topic_name.to_string()).or_insert(0);
        let value = *entry;
        *entry = (*entry + 1) & MAX_TOPIC_SEQUENCE;
        value
    }

    /// `MsgWrapperTask.generateMsgId` — wraps at `i16::MAX` back to 0.
    fn next_msg_id(&self) -> i16 {
        loop {
            let value = self.task_counter.fetch_add(1, Ordering::Relaxed);
            if value == i16::MAX {
                self.task_counter.store(0, Ordering::Relaxed);
                return value;
            }
            if value >= 0 {
                return value;
            }
            self.task_counter.store(0, Ordering::Relaxed);
        }
    }
}

/// `sendType` → medium selection. `SEND_NONE` means "any implemented
/// medium"; only BLE/WLAN are drivable today — REWLAN/REMOTE/USB are
/// Android-only paths in the APK and return `Unsupported` here.
fn resolve_send_medium(send_type: i32) -> Result<i32, MessageCenterError> {
    const IMPLEMENTED: i32 = send_types::SEND_BLE_TYPE | send_types::SEND_WLAN_TYPE;
    match send_type {
        send_types::SEND_NONE_TYPE => Ok(send_types::SEND_WLAN_TYPE),
        t if t & IMPLEMENTED != 0 => Ok(t & IMPLEMENTED),
        other => Err(MessageCenterError::Unsupported(other)),
    }
}

fn ensure_topic_name(topic_name: &str) -> anyhow::Result<()> {
    ensure!(!topic_name.is_empty(), "topicName is empty");
    ensure!(
        topic_name.len() <= u8::MAX as usize,
        "topicName too long: {} bytes",
        topic_name.len()
    );
    Ok(())
}

/// `MessageDataV2` payload limit re-exported for callers building messages.
pub const MAX_PUBLISH_PAYLOAD: usize = MESSAGE_DATA_LENGTH_LIMIT;

#[cfg(test)]
mod tests {
    use super::*;

    fn transport() -> Arc<LoopbackTransport> {
        Arc::new(LoopbackTransport::with_devices(&["devA", "devB"]))
    }

    fn normal_data(content: &[u8]) -> MessageDataV2 {
        MessageDataV2 {
            msg_data_type: msg_data_type::MSG_DATA_NORMAL_TYPE,
            base_data: vec![1, 2, 3],
            extend_data: content.to_vec(),
        }
    }

    #[test]
    fn publish_static_topic_roundtrips_wire_records() {
        let transport = transport();
        let center = MessageCenter::new(transport.clone());
        let sent = center
            .publish_v3(
                "universalClipboard",
                &MessageOptionsV3 {
                    send_type: send_types::SEND_WLAN_TYPE,
                    ..Default::default()
                },
                &normal_data(b"clip"),
            )
            .unwrap();
        assert_eq!(sent, 2); // two devices × one record
        for (_, medium, payload) in transport.sent() {
            assert_eq!(medium, send_types::SEND_WLAN_TYPE);
            let records = MessageCenter::decode_inbound(&payload).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].topic_id, 2);
            assert_eq!(records[0].base_data, vec![1, 2, 3]);
            assert_eq!(records[0].extend_data, b"clip");
        }
    }

    #[test]
    fn publish_v3_filters_dst_device_list() {
        let transport = transport();
        let center = MessageCenter::new(transport.clone());
        let sent = center
            .publish_v3(
                "universalClipboard",
                &MessageOptionsV3 {
                    dst_device_list: vec!["devB".to_string()],
                    ..Default::default()
                },
                &normal_data(b"x"),
            )
            .unwrap();
        assert_eq!(sent, 1);
        assert_eq!(transport.sent()[0].0, "devB");
    }

    #[test]
    fn unsupported_send_type_fails() {
        let center = MessageCenter::new(transport());
        let err = center
            .publish_v3(
                "universalClipboard",
                &MessageOptionsV3 {
                    send_type: send_types::SEND_USB_TYPE,
                    ..Default::default()
                },
                &normal_data(b"x"),
            )
            .unwrap_err();
        assert!(matches!(err, MessageCenterError::Unsupported(_)));
    }

    #[test]
    fn named_topic_uses_dynamic_record() {
        let transport = transport();
        let center = MessageCenter::new(transport.clone());
        center
            .register_topic_config("my_topic", "self")
            .unwrap();
        center
            .publish_v3(
                "my_topic",
                &MessageOptionsV3::default(),
                &normal_data(b"hello"),
            )
            .unwrap();
        let (_, _, payload) = transport.sent().remove(0);
        let (record, consumed) = DynamicTopicRecord::decode(&payload[1..]).unwrap();
        assert_eq!(consumed, payload.len() - 1);
        assert_eq!(record.topic_name, "my_topic");
        assert_eq!(record.extend_data, b"hello");
        let inbound = MessageCenter::decode_inbound(&payload).unwrap();
        assert_eq!(inbound.len(), 1);
        assert_eq!(inbound[0].topic_id, DYNAMIC_TOPIC_ID);
        assert_eq!(inbound[0].base_data, b"my_topic");
        assert_eq!(inbound[0].extend_data, b"hello");
    }

    #[test]
    fn support_link_is_fragmented() {
        let transport = Arc::new(LoopbackTransport::with_devices(&["devA"]));
        let center = MessageCenter::new(transport.clone());
        center.set_fitable_mtu(64);
        let payload = vec![0xAA; 200];
        center
            .publish_v3(
                "universalClipboard",
                &MessageOptionsV3::default(),
                &MessageDataV2 {
                    msg_data_type: msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
                    base_data: vec![],
                    extend_data: payload.clone(),
                },
            )
            .unwrap();
        let sent = transport.sent();
        assert_eq!(sent.len(), 4); // 200/64 → 4 parts
        let mut reassembler = super::super::wrapper::MsgPartReassembler::new();
        let mut out = None;
        for (idx, (_, _, bytes)) in sent.iter().enumerate() {
            let records = MessageCenter::decode_inbound(bytes).unwrap();
            assert_eq!(records[0].sequence, idx as u8);
            for record in records {
                let message = MessageDataV2 {
                    msg_data_type: msg_data_type::MSG_DATA_SUPPORT_LINK_TYPE,
                    base_data: record.base_data,
                    extend_data: record.extend_data,
                };
                out = reassembler.accept(&message, "devA").unwrap().or(out);
            }
        }
        assert_eq!(out.unwrap(), payload);
    }

    #[test]
    fn subscribe_listeners_receive_events() {
        let center = MessageCenter::new(transport());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        center
            .add_subscribe_listener_v2(
                "notifi_trans",
                Arc::new(move |_event| {
                    counter.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .unwrap();
        let event = NetBusTopicEvent {
            peer_id: "devA".into(),
            topic_id: 0xfe,
            sequence: 1,
            base_data: vec![],
            extend_data: vec![7],
        };
        assert_eq!(center.dispatch_inbound("notifi_trans", &event), 1);
        assert_eq!(count.load(Ordering::Relaxed), 1);
        center.remove_subscribe_listener("notifi_trans");
        assert_eq!(center.dispatch_inbound("notifi_trans", &event), 0);
    }

    #[test]
    fn topic_config_register_unregister() {
        let center = MessageCenter::new(transport());
        assert_eq!(center.register_topic_config("t", "pkg.a").unwrap(), 0);
        assert!(center.dynamic_topics().contains("t", "pkg.a"));
        assert_eq!(center.unregister_topic_config("t", "pkg.a").unwrap(), 0);
        assert!(!center.dynamic_topics().contains("t", "pkg.a"));
    }
}
