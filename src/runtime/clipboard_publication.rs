//! 剪贴板出站历史、介质选择及发布回执由同一个业务代次持有。

use super::configuration::Configuration;
use crate::host::lock_policy::lock_required;
use crate::services::clipboard::{
    history::OutboundClipboardHistory,
    publication::{self, ClipboardFilePublication},
    topic_payload::{
        BaseMessage, ExtendMessage, INLINE_TEXT_LIMIT_BYTES, MessageDataPayload, MimeCode,
        TopicMessage,
    },
    topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID,
};
use anyhow::{Result, ensure};
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        DeliveryReceipt, DeliveryState, InterconnectEngine, ShortDeviceId, TopicAudience,
        TopicEnvelope,
        topic::{StaticTopicRecord, encode_static_topic_message},
    },
};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
};

const BLE_INLINE_LIMIT: usize = 40;
const MAX_RECENT_PUBLICATIONS: usize = 32;

struct Publication {
    sequence: u8,
    deliveries: Vec<(ShortDeviceId, DeliveryReceipt)>,
    ble_advertisement_submitted: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct ClipboardPublicationSnapshot {
    pub sequence: u8,
    pub peers: Vec<(String, &'static str)>,
    pub ble_advertisement_submitted: bool,
}

struct Generation {
    sdk_generation: u64,
    identity_revision: u64,
    stop: StopToken,
    history: Arc<OutboundClipboardHistory>,
    publications: Mutex<VecDeque<Publication>>,
}

pub(super) struct ClipboardPublisher {
    engine: Arc<InterconnectEngine>,
    settings: Arc<Configuration>,
    generation: Mutex<Option<Arc<Generation>>>,
}

impl ClipboardPublisher {
    pub(super) fn new(engine: Arc<InterconnectEngine>, settings: Arc<Configuration>) -> Self {
        Self {
            engine,
            settings,
            generation: Mutex::new(None),
        }
    }

    /// 原生和专用反向拉取处理器共用本次生成业务序号的历史实例。
    pub(super) fn install(
        &self,
        data_dir: &Path,
        sdk_generation: u64,
        identity_revision: u64,
        stop: StopToken,
    ) -> Arc<OutboundClipboardHistory> {
        let history = Arc::new(OutboundClipboardHistory::with_data_dir(data_dir));
        *self
            .generation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(Generation {
            sdk_generation,
            identity_revision,
            stop,
            history: history.clone(),
            publications: Default::default(),
        }));
        history
    }

    pub(super) fn clear(&self) {
        self.generation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }

    fn generation(&self) -> Result<Arc<Generation>> {
        let generation = lock_required(&self.generation, "剪贴板出站代次")?
            .clone()
            .ok_or_else(|| anyhow::anyhow!("剪贴板出站代次尚未启动"))?;
        generation.stop.check()?;
        Ok(generation)
    }

    pub(super) fn snapshots(&self) -> Vec<ClipboardPublicationSnapshot> {
        let Ok(generation) = self.generation() else {
            return Vec::new();
        };
        let Ok(publications) = lock_required(&generation.publications, "剪贴板出站回执")
        else {
            return Vec::new();
        };
        publications
            .iter()
            .map(|publication| ClipboardPublicationSnapshot {
                sequence: publication.sequence,
                peers: publication
                    .deliveries
                    .iter()
                    .map(|(peer, receipt)| {
                        (
                            peer.to_string(),
                            match receipt.snapshot().state {
                                DeliveryState::Queued => "queued",
                                DeliveryState::Claimed => "claimed",
                                DeliveryState::Submitted => "submitted",
                                DeliveryState::NotSent => "not_sent",
                                DeliveryState::OutcomeUnknown => "outcome_unknown",
                            },
                        )
                    })
                    .collect(),
                ble_advertisement_submitted: publication.ble_advertisement_submitted,
            })
            .collect()
    }

    /// 为纯 BLE 按需短连推送构造与 WLAN 字节级一致的静态 `topic_id = 2` 文本主题帧。
    pub(super) fn prepare_text_envelope(
        &self,
        text: &str,
        allowed: impl Fn(u64) -> bool,
    ) -> Result<TopicEnvelope> {
        ensure!(
            text.len() <= INLINE_TEXT_LIMIT_BYTES,
            "纯 BLE 按需推送仅支持内联文本上限以内的内容"
        );
        let generation = self.generation()?;
        generation.stop.with_running(|| {
            ensure!(
                allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
            let settings = self.settings.read()?;
            ensure!(
                settings.cross_device_flow_enabled
                    && settings.clipboard_sync_enabled
                    && allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
            publication::prepare_text(generation.history.as_ref(), text)
        })
    }

    pub(super) fn text(&self, text: &str, allowed: impl Fn(u64) -> bool) -> Result<bool> {
        let generation = self.generation()?;
        let audience = if text.len() <= INLINE_TEXT_LIMIT_BYTES {
            TopicAudience::All
        } else {
            TopicAudience::StreamCapable
        };
        self.publish(
            &generation,
            allowed,
            audience,
            text.len() < BLE_INLINE_LIMIT,
            |history| publication::prepare_text(history, text),
            |sequence| {
                Some(if text.len() < BLE_INLINE_LIMIT {
                    TopicMessage::new_text(sequence, text)
                } else {
                    TopicMessage {
                        base: BaseMessage {
                            sequence_id: sequence,
                            is_need_advance_channel: true,
                            mime_codes: vec![MimeCode::Text],
                        },
                        extend: ExtendMessage::Empty,
                    }
                })
            },
        )
    }

    pub(super) fn files(
        &self,
        files: Vec<ClipboardFilePublication>,
        ble_single: Option<(&str, MimeCode)>,
        allowed: impl Fn(u64) -> bool,
    ) -> Result<bool> {
        let generation = self.generation()?;
        {
            let settings = self.settings.read()?;
            ensure!(
                settings.cross_device_flow_enabled
                    && settings.clipboard_sync_enabled
                    && allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
        }
        let files = publication::read_files(files)?;
        self.publish(
            &generation,
            allowed,
            TopicAudience::StreamCapable,
            false,
            |history| publication::prepare_files(history, files),
            |sequence| {
                let (name, mime) = ble_single?;
                TopicMessage::new_file(sequence, &shortened_name(name), mime).ok()
            },
        )
    }

    fn publish(
        &self,
        generation: &Generation,
        allowed: impl Fn(u64) -> bool,
        audience: TopicAudience,
        inline_a2: bool,
        prepare: impl FnOnce(&OutboundClipboardHistory) -> Result<TopicEnvelope>,
        announcement: impl FnOnce(u8) -> Option<TopicMessage>,
    ) -> Result<bool> {
        generation.stop.with_running(|| {
            ensure!(
                allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
            let snapshot = self.engine.snapshot();
            ensure!(
                snapshot.generation == generation.sdk_generation && snapshot.local_identity_ready,
                "剪贴板发布身份未就绪"
            );
            // 广播中的高级通道标志要求对端能反向发起数据请求。桌面原生 BLE 外设当前只提供 Topic。
            let can_reverse_pull = snapshot.wlan_endpoint.is_some();
            let ble = self
                .engine
                .ble_advertisement_publisher()
                .filter(|publisher| {
                    publisher.generation() == generation.sdk_generation
                        && publisher.can_publish_a2()
                        && (inline_a2 || can_reverse_pull)
                });
            if ble.is_none()
                && !snapshot.message_center_peers.iter().any(|peer| {
                    audience == TopicAudience::All
                        || peer.medium == interconnect_core::sdk::MediumKind::Wlan
                })
            {
                return Ok(false);
            }

            let topic = prepare(&generation.history)?;
            let message = TopicMessage::from_message_data(&MessageDataPayload {
                base_data: topic.base_data.clone(),
                extend_data: topic.extend_data.clone(),
            })?;
            let sequence = message.base.sequence_id;
            // 配置写入先提交新快照，再切换 SDK 注册表。持有读锁可避免开关关闭时提交旧许可。
            let settings = self.settings.read()?;
            ensure!(
                settings.cross_device_flow_enabled
                    && settings.clipboard_sync_enabled
                    && allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
            generation.stop.check()?;
            let mut ledger = lock_required(&generation.publications, "剪贴板出站回执")?;
            let deliveries = self
                .engine
                .broadcast_topic_for_generation(generation.sdk_generation, topic, audience)
                .unwrap_or_else(|error| {
                    tracing::debug!(%error, "SDK 剪贴板主题未入队");
                    Vec::new()
                });
            let ble_advertisement_submitted =
                ble.zip(announcement(sequence))
                    .is_some_and(|(publisher, message)| {
                        let result = encode_announcement(message)
                            .and_then(|bytes| Ok(publisher.publish_encrypted_a2(&bytes)?));
                        if let Err(error) = result {
                            tracing::debug!(%error, "BLE 剪贴板广播业务字节未提交");
                            return false;
                        }
                        true
                    });
            let accepted = !deliveries.is_empty() || ble_advertisement_submitted;
            if ledger.len() == MAX_RECENT_PUBLICATIONS {
                ledger.pop_front();
            }
            ledger.push_back(Publication {
                sequence,
                deliveries,
                ble_advertisement_submitted,
            });
            Ok(accepted)
        })
    }
}

fn encode_announcement(message: TopicMessage) -> Result<Vec<u8>> {
    let payload = message.to_message_data()?;
    let record = StaticTopicRecord {
        topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
        sequence: message.base.sequence_id & 0x0f,
        base_data: payload.base_data,
        extend_data: payload.extend_data,
    };
    let mut bytes = encode_static_topic_message(&[record])?;
    if bytes.first() == Some(&0) {
        bytes.remove(0);
    }
    Ok(bytes)
}

fn shortened_name(name: &str) -> String {
    const LIMIT: usize = 30;
    if name.len() <= LIMIT {
        return name.into();
    }
    if let Some((stem, extension)) = name.rsplit_once('.') {
        let suffix_len = extension.len() + 1;
        if suffix_len < LIMIT {
            return format!(
                "{}.{extension}",
                &stem[..stem.floor_char_boundary(LIMIT - suffix_len)]
            );
        }
    }
    name[..name.floor_char_boundary(LIMIT)].into()
}
