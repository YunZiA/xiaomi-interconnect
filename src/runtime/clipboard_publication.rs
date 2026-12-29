//! 剪贴板出站历史、介质选择及发布回执由同一个业务代次持有。

use super::configuration::Configuration;
use crate::host::lock_policy::{CriticalMutex, LatchMutex};
use crate::services::clipboard::{
    history::{OUTBOUND_STAGING_DIR_NAME, OutboundClipboardHistory},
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
        ble::BleAdvertisementPublisher,
        topic::{StaticTopicRecord, encode_static_topic_message},
    },
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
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
    data_dir: PathBuf,
    sdk_generation: u64,
    identity_revision: u64,
    stop: StopToken,
    history: Arc<OutboundClipboardHistory>,
    publications: CriticalMutex<VecDeque<Publication>>,
    thumbnail_trim_timer: LatchMutex<Option<tokio::task::AbortHandle>>,
}

impl Drop for Generation {
    fn drop(&mut self) {
        if let Some(handle) = self.thumbnail_trim_timer.with(Option::take) {
            handle.abort();
        }
    }
}

impl Generation {
    /// 仅当出站历史中存在非空缩略图时挂载单个到期定时任务，在 10 分钟窗口过期后清理并归还空闲页。
    fn schedule_thumbnail_expiry_cleanup(self: &Arc<Self>) {
        let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
        let delay = self.history.next_thumbnail_expiry_delay(now_ms);
        if let Some(old) = self.thumbnail_trim_timer.with(Option::take) {
            old.abort();
        }
        let Some(delay) = delay else {
            return;
        };
        let weak_gen = Arc::downgrade(self);
        let handle = crate::host::async_rt::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(generation) = weak_gen.upgrade() else {
                return;
            };
            if generation.stop.is_stopped() {
                return;
            }
            generation.history.trim_idle_memory();
            if let Ok(mut publications) = generation.publications.lock() {
                publications.shrink_to_fit();
            }
            crate::host::memory::request_background_idle_relief("thumbnail_window_expired");
        });
        let abort_handle = handle.abort_handle();
        self.thumbnail_trim_timer.with(|slot| {
            if let Some(old) = slot.replace(abort_handle) {
                old.abort();
            }
        });
    }
}

pub(super) struct ClipboardPublisher {
    engine: Arc<InterconnectEngine>,
    settings: Arc<Configuration>,
    generation: CriticalMutex<Option<Arc<Generation>>>,
}

/// 出站历史跟随整个业务代次，实际投递则绑定选中 SDK 的独立代次。
/// 文件暂存期间即便重启了副身份，也不能把既有快照交给新的 SDK。
struct PublicationRoute {
    generation: Arc<Generation>,
    engine: Arc<InterconnectEngine>,
    sdk_generation: u64,
    primary: bool,
}

impl PublicationRoute {
    fn targets(
        &self,
        audience: TopicAudience,
        inline_a2: bool,
    ) -> Result<(bool, Option<BleAdvertisementPublisher>)> {
        let snapshot = self.engine.snapshot();
        ensure!(
            snapshot.generation == self.sdk_generation && snapshot.local_identity_ready,
            "剪贴板发布身份未就绪"
        );
        // 高级通道标志要求对端能反向发起数据请求。桌面原生 BLE 外设当前只提供 Topic。
        let can_reverse_pull = snapshot.wlan_endpoint.is_some();
        let ble = self.engine.ble_advertisement_publisher().filter(|publisher| {
            self.primary
                && publisher.generation() == self.sdk_generation
                && publisher.can_publish_a2()
                && (inline_a2 || can_reverse_pull)
        });
        let has_peer = snapshot.message_center_peers.iter().any(|peer| {
            audience == TopicAudience::All
                || peer.medium == interconnect_core::sdk::MediumKind::Wlan
        });
        Ok((has_peer, ble))
    }
}

impl ClipboardPublisher {
    pub(super) fn new(engine: Arc<InterconnectEngine>, settings: Arc<Configuration>) -> Self {
        Self {
            engine,
            settings,
            generation: CriticalMutex::new(None, "剪贴板出站代次"),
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
        if let Ok(mut slot) = self.generation.lock() {
            *slot = Some(Arc::new(Generation {
                data_dir: data_dir.to_path_buf(),
                sdk_generation,
                identity_revision,
                stop,
                history: history.clone(),
                publications: CriticalMutex::new(VecDeque::new(), "剪贴板出站回执"),
                thumbnail_trim_timer: LatchMutex::new(None),
            }));
        }
        history
    }

    pub(super) fn clear(&self) {
        self.generation.teardown(|slot| {
            slot.take();
        });
    }

    /// 收缩当前出站代次的过期/超预算缩略图与内部队列容量。
    pub(super) fn trim_idle_memory(&self) {
        let generation = self.generation.lock().ok().and_then(|slot| slot.clone());
        if let Some(generation) = generation {
            generation.history.trim_idle_memory();
            if let Ok(mut publications) = generation.publications.lock() {
                publications.shrink_to_fit();
            }
        }
    }

    fn generation(&self) -> Result<Arc<Generation>> {
        let generation = self
            .generation
            .lock()?
            .clone()
            .ok_or_else(|| anyhow::anyhow!("剪贴板出站代次尚未启动"))?;
        generation.stop.check()?;
        Ok(generation)
    }

    pub(super) fn snapshots(&self) -> Vec<ClipboardPublicationSnapshot> {
        let Ok(generation) = self.generation() else {
            return Vec::new();
        };
        let Ok(publications) = generation.publications.lock()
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

    fn route(
        &self,
        resolve: impl FnOnce() -> Option<Arc<InterconnectEngine>>,
    ) -> Result<PublicationRoute> {
        let generation = self.generation()?;
        let engine = resolve().ok_or_else(|| anyhow::anyhow!("剪贴板身份未就绪"))?;
        let primary = Arc::ptr_eq(&self.engine, &engine);
        let sdk_generation = if primary {
            generation.sdk_generation
        } else {
            engine.snapshot().generation
        };
        Ok(PublicationRoute { generation, engine, sdk_generation, primary })
    }

    pub(super) fn text(
        &self,
        text: &str,
        resolve: impl FnOnce() -> Option<Arc<InterconnectEngine>>,
        allowed: impl Fn(u64) -> bool,
    ) -> Result<bool> {
        let route = self.route(resolve)?;
        let audience = if route.primary && text.len() <= INLINE_TEXT_LIMIT_BYTES {
            TopicAudience::All
        } else {
            TopicAudience::StreamCapable
        };
        self.publish(
            &route,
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
        resolve: impl FnOnce() -> Option<Arc<InterconnectEngine>>,
        allowed: impl Fn(u64) -> bool,
    ) -> Result<bool> {
        let route = self.route(resolve)?;
        let generation = &route.generation;
        {
            let settings = self.settings.read()?;
            ensure!(
                settings.cross_device_flow_enabled
                    && settings.clipboard_sync_enabled
                    && allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
        }
        // 前置可达性快速预检：无可用流式对端或 BLE A2 广播能力时直接返回，
        // 避免无谓地创建最多 7 个磁盘快照并触发缩略图解码峰值。
        if !generation.stop.with_running(|| {
            let (has_peer, ble) = route.targets(TopicAudience::StreamCapable, false)?;
            Ok(has_peer || ble.is_some())
        })? {
            return Ok(false);
        }
        let staging_dir = generation.data_dir.join(OUTBOUND_STAGING_DIR_NAME);
        let immutable_roots = [
            generation.data_dir.join("clipboard_images"),
            generation.data_dir.join("clipboard_runtime_images"),
        ];
        let files = publication::stage_files(Some(&staging_dir), &immutable_roots, files)?;
        let accepted = self.publish(
            &route,
            allowed,
            TopicAudience::StreamCapable,
            false,
            |history| publication::prepare_files(history, files),
            |sequence| {
                let (name, mime) = ble_single?;
                TopicMessage::new_file(sequence, &shortened_name(name), mime).ok()
            },
        )?;
        generation.schedule_thumbnail_expiry_cleanup();
        Ok(accepted)
    }

    fn publish(
        &self,
        route: &PublicationRoute,
        allowed: impl Fn(u64) -> bool,
        audience: TopicAudience,
        inline_a2: bool,
        prepare: impl FnOnce(&OutboundClipboardHistory) -> Result<TopicEnvelope>,
        announcement: impl FnOnce(u8) -> Option<TopicMessage>,
    ) -> Result<bool> {
        let generation = &route.generation;
        generation.stop.with_running(|| {
            ensure!(
                allowed(generation.identity_revision),
                "剪贴板发布权限已变更"
            );
            let (has_peer, ble) = route.targets(audience, inline_a2)?;
            if !has_peer && ble.is_none() {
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
            let mut ledger = generation.publications.lock()?;
            let deliveries = route
                .engine
                .broadcast_topic_for_generation(route.sdk_generation, topic, audience)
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
