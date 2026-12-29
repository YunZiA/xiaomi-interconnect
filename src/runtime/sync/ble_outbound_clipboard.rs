//! 无扩展广播平台（如 macOS）上的纯 BLE 按需短连剪贴板文本推送。
//!
//! 职责与不变量：
//! - 仅针对无活跃 WLAN/BLE `MessageCenter` 会话的已准入 BLE 手机，按需临时建立一次
//!   `00150323` 会话并发送静态 `topic_id = 2` 内联文本（≤ 16,000 字节）；
//! - 推送期间若用户连续复制，采用「最新覆盖合并」并在同一已建立会话上顺带发出，不并发争抢 GATT；
//! - 发送完成并短暂排空 ATT 队列后立即关闭连接，避免长期占用手机 GATT 槽位阻塞入站拉取。

use crate::host::lock_policy::CacheMutex;
use crate::runtime::Runtime;
use crate::host::logging::{Operation, Reason, Stage, Timer, Trace};
use crate::services::clipboard::topic_payload::INLINE_TEXT_LIMIT_BYTES;
use interconnect_core::driver_api::{BleEndpoint, StopToken};
use interconnect_core::sdk::{
    ConnectionState, DeliveryState, MediumKind, ShortDeviceId, TopicEnvelope,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 建链等待上限。
const CONNECT_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// 等待对端 `TrustedDeviceInfoFrame` 以补全 `destination_alias` 的上限。
const METADATA_WAIT_TIMEOUT: Duration = Duration::from_millis(1500);
/// 等待主题帧提交到底层 GATT 链路的上限。
const PUBLISH_SUBMIT_TIMEOUT: Duration = Duration::from_secs(3);
/// 提交后短暂留给 ATT 分片排空与对端处理的宽限期，随后立即释放 GATT 槽位。
const POST_SUBMIT_DRAIN: Duration = Duration::from_millis(600);
/// 异步状态轮询步长。
const POLL_STEP: Duration = Duration::from_millis(50);

struct PendingBlePush {
    /// 复用同一连接时，后续剪贴板仍按各自的发布操作追踪。
    trace: Trace,
    topic: TopicEnvelope,
    text_len: usize,
}

#[derive(Default)]
struct OutboundQueueState {
    inflight: HashSet<String>,
    pending: HashMap<String, PendingBlePush>,
}

/// 归属于单个 [`Runtime`] 的按需 BLE 出站推送单飞与最新合并状态。
pub(in crate::runtime) struct BleOutboundClipboardState {
    queue: Arc<CacheMutex<OutboundQueueState>>,
}

impl Default for BleOutboundClipboardState {
    fn default() -> Self {
        Self {
            queue: Arc::new(CacheMutex::new_default("BLE 出站剪贴板队列")),
        }
    }
}

struct InflightGuard {
    queue: Arc<CacheMutex<OutboundQueueState>>,
    key: String,
    released: bool,
}

impl InflightGuard {
    /// 取出在途期间合并进来的最新文本；若已无待发条目则原子释放占槽。
    fn take_next_or_release(&mut self) -> Option<PendingBlePush> {
        let mut state = self.queue.lock();
        if let Some(next) = state.pending.remove(&self.key) {
            return Some(next);
        }
        state.inflight.remove(&self.key);
        self.released = true;
        None
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.released {
            let mut state = self.queue.lock();
            state.inflight.remove(&self.key);
            state.pending.remove(&self.key);
        }
    }
}

impl BleOutboundClipboardState {
    /// 若该设备当前空闲则占槽并返回执行守卫；若已在推送中则仅覆盖最新待发条目。
    fn enqueue_or_start(
        &self,
        device_id_upper: &str,
        job: PendingBlePush,
    ) -> Option<(InflightGuard, PendingBlePush)> {
        let mut state = self.queue.lock();
        let key = device_id_upper.to_owned();
        if state.inflight.contains(&key) {
            state.pending.insert(key, job);
            return None;
        }
        state.inflight.insert(key.clone());
        Some((
            InflightGuard {
                queue: Arc::clone(&self.queue),
                key,
                released: false,
            },
            job,
        ))
    }
}

fn is_canonical_short_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn has_active_mc_session(
    peers: &[interconnect_core::sdk::MessageCenterPeer],
    id_upper: &str,
    alias: Option<ShortDeviceId>,
    expected: Option<ShortDeviceId>,
) -> bool {
    peers.iter().any(|entry| {
        entry.peer.short_id.to_string().eq_ignore_ascii_case(id_upper)
            || alias.is_some_and(|id| entry.peer.short_id == id)
            || expected.is_some_and(|id| entry.peer.short_id == id)
    })
}

impl Runtime {
    /// 当本机不支持 BLE 5.0 扩展广播（如 macOS）时，向无活跃 `MessageCenter` 会话的已准入
    /// BLE 手机发起按需短连推送，发送完成后立即断开归还 GATT 链路。
    pub(super) fn dispatch_ble_only_clipboard_text(self: &Arc<Self>, text: &str) -> bool {
        if text.is_empty()
            || text.len() > INLINE_TEXT_LIMIT_BYTES
            || !self.ble_clipboard_enabled()
        {
            return false;
        }
        if self
            .engine
            .ble_advertisement_publisher()
            .is_some_and(|publisher| publisher.can_publish_a2())
        {
            return false;
        }
        let Some(stop) = self.engine.stop_token() else {
            return false;
        };
        let snapshot = self.engine.snapshot();
        if !snapshot.local_identity_ready {
            return false;
        }
        if self.plugin_host.ringfind.impl_handle().is_ringing()
            || self.plugin_host.ringfind.impl_handle().has_remote_activity()
        {
            return false;
        }

        let aliases = self
            .transport
            .current_generation()
            .and_then(|generation| {
                generation
                    .peers
                    .read()
                    .ok()
                    .map(|peers| peers.sdk_peer_aliases.clone())
            })
            .unwrap_or_default();
        let mut candidates: Vec<(String, BleEndpoint, Option<ShortDeviceId>)> = Vec::new();
        for (raw_id, endpoint) in self.admitted_ble_endpoints() {
            let id_upper = raw_id.trim().to_ascii_uppercase();
            if !is_canonical_short_id(&id_upper) {
                continue;
            }
            let alias = aliases.get(&id_upper).copied();
            let expected = self.resolve_expected_cert_short_id(&id_upper);
            if has_active_mc_session(&snapshot.message_center_peers, &id_upper, alias, expected) {
                continue;
            }
            if self.plugin_host.cast.is_device_active(&id_upper)
                || self.plugin_host.cast.is_operation_active(&id_upper)
            {
                continue;
            }
            candidates.push((id_upper, endpoint, expected));
        }
        if candidates.is_empty() {
            return false;
        }

        let Ok(topic) = self
            .clipboard
            .outbound
            .prepare_text_envelope(text, |revision| self.clipboard_publication_allowed(revision))
        else {
            return false;
        };

        let text_len = text.len();
        let trace = Trace::background(Operation::Clipboard);
        for (id_upper, endpoint, expected) in candidates {
            // 切换身份时，旧连接不能合并或清理新代次对同一部手机的推送。
            let key = format!("{}:{id_upper}", snapshot.generation);
            let job = PendingBlePush {
                trace,
                topic: topic.clone(),
                text_len,
            };
            if let Some((inflight_guard, initial_job)) = self
                .transport
                .ble_outbound_clipboard
                .enqueue_or_start(&key, job)
            {
                let runtime = Arc::clone(self);
                let stop = stop.clone();
                crate::host::async_rt::spawn(trace.scope(async move {
                    push_clipboard_over_ephemeral_ble(
                        runtime,
                        stop,
                        endpoint,
                        expected,
                        inflight_guard,
                        initial_job,
                    )
                    .await;
                }));
            }
        }
        true
    }
}

async fn push_clipboard_over_ephemeral_ble(
    runtime: Arc<Runtime>,
    stop: StopToken,
    endpoint: BleEndpoint,
    expected: Option<ShortDeviceId>,
    mut inflight_guard: InflightGuard,
    initial_job: PendingBlePush,
) {
    if stop.is_stopped() || !runtime.ble_clipboard_enabled() {
        return;
    }
    let connect_timer = Timer::start(Stage::Connect);
    let task = match runtime.engine.connect_ble_endpoint(endpoint, expected) {
        Ok(task) => task,
        Err(error) => {
            connect_timer.finish(Some(Reason::from_code(error.code().as_str()).unwrap_or(Reason::Unavailable)));
            tracing::info!(
                code = error.code().as_str(),
                %error,
                "BLE 按需剪贴板推送无法发起连接"
            );
            return;
        }
    };

    let connect_deadline = Instant::now() + CONNECT_READY_TIMEOUT;
    let peer = loop {
        let snap = task.snapshot();
        if snap.state == ConnectionState::Ready {
            break snap.peer;
        }
        if snap.state.is_terminal() || Instant::now() >= connect_deadline {
            let reason = snap.failure.as_ref().and_then(|f| Reason::from_code(f.code.as_str()))
                .unwrap_or(if snap.state.is_terminal() { Reason::Unavailable } else { Reason::Timeout });
            connect_timer.finish(Some(reason));
            tracing::info!(
                state = ?snap.state,
                failure = ?snap.failure.as_ref().map(|f| f.code.as_str()),
                "BLE 按需剪贴板推送建链未就绪"
            );
            let _ = task.close();
            return;
        }
        tokio::time::sleep(POLL_STEP).await;
    };

    let Some(peer) = peer else {
        connect_timer.finish(Some(Reason::Authentication));
        tracing::info!("BLE 按需剪贴板推送缺少已认证对端身份");
        let _ = task.close();
        return;
    };

    connect_timer.finish(None);
    // 等待对端回复 TrustedDeviceInfoFrame，确保 destination_alias 已更新为手机期望的目标 ID。
    let metadata_deadline = Instant::now() + METADATA_WAIT_TIMEOUT;
    let mut metadata_ready = false;
    while Instant::now() < metadata_deadline {
        if task.snapshot().state.is_terminal() {
            break;
        }
        if runtime
            .engine
            .snapshot()
            .peer_metadata
            .iter()
            .any(|entry| entry.medium == MediumKind::Ble && entry.peer.short_id == peer.short_id)
        {
            metadata_ready = true;
            break;
        }
        tokio::time::sleep(POLL_STEP).await;
    }

    let mut current_job = Some(initial_job);
    let mut any_submitted = false;
    while let Some(job) = current_job {
        if stop.is_stopped() || task.snapshot().state.is_terminal() || !runtime.ble_clipboard_enabled() {
            break;
        }
        let timer = job.trace.run(|| Timer::start(Stage::Ble));
        let receipt = match job.trace.run(|| runtime.engine.publish_topic_tracked(
            peer.short_id,
            job.topic.key,
            job.topic.base_data,
            job.topic.extend_data,
        )) {
            Ok(receipt) => receipt,
            Err(error) => {
                job.trace.run(|| {
                    timer.finish(Some(Reason::from_code(error.code().as_str()).unwrap_or(Reason::Unavailable)));
                    tracing::info!(
                    code = error.code().as_str(),
                    %error,
                    metadata_ready,
                    "BLE 按需剪贴板推送入队失败"
                    );
                });
                break;
            }
        };

        let submit_deadline = Instant::now() + PUBLISH_SUBMIT_TIMEOUT;
        let final_state = loop {
            let state = receipt.snapshot().state;
            if !matches!(state, DeliveryState::Queued | DeliveryState::Claimed)
                || task.snapshot().state.is_terminal()
                || Instant::now() >= submit_deadline
            {
                break state;
            }
            tokio::time::sleep(POLL_STEP).await;
        };

        job.trace.run(|| {
            timer.finish((final_state != DeliveryState::Submitted).then_some(Reason::Unconfirmed));
            tracing::info!(
                delivery_state = ?final_state,
                metadata_ready,
                text_len = job.text_len,
                "BLE 按需剪贴板文本推送结束"
            );
        });
        if final_state != DeliveryState::Submitted {
            break;
        }
        any_submitted = true;
        current_job = inflight_guard.take_next_or_release();
    }

    if any_submitted && !task.snapshot().state.is_terminal() {
        tokio::time::sleep(POST_SUBMIT_DRAIN).await;
    }
    let _ = task.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::{MessageCenterPeer, PeerIdentity, TopicKey};

    fn fixture_job(text_len: usize) -> PendingBlePush {
        PendingBlePush {
            trace: Trace::background(Operation::Clipboard),
            topic: TopicEnvelope {
                key: TopicKey::Static(2),
                sequence: 1,
                base_data: vec![0x02, 0xEC],
                extend_data: vec![b'x'; text_len],
            },
            text_len,
        }
    }

    #[test]
    fn inflight_coalesces_rapid_copies_to_latest_and_releases_cleanly() {
        let state = BleOutboundClipboardState::default();
        let (mut guard, first) = state
            .enqueue_or_start("AABBCCDD", fixture_job(5))
            .expect("首次推送应获取占槽");
        assert_eq!(first.text_len, 5);

        // 在途期间连续两次复制只保留最新条目，不并发启动新任务。
        assert!(state.enqueue_or_start("AABBCCDD", fixture_job(10)).is_none());
        assert!(state.enqueue_or_start("AABBCCDD", fixture_job(20)).is_none());

        let coalesced = guard
            .take_next_or_release()
            .expect("应取出合并后的最新条目");
        assert_eq!(coalesced.text_len, 20);

        // 无更多待发条目时释放占槽，后续复制可重新启动。
        assert!(guard.take_next_or_release().is_none());
        drop(guard);

        let (aborted_guard, next) = state
            .enqueue_or_start("AABBCCDD", fixture_job(7))
            .expect("释放后应允许新一轮推送");
        assert_eq!(next.text_len, 7);
        assert!(state.enqueue_or_start("AABBCCDD", fixture_job(9)).is_none());
        // 守卫中途 Drop 时应自动清理占槽与残余待发条目，不泄漏。
        drop(aborted_guard);
        assert!(state.enqueue_or_start("AABBCCDD", fixture_job(3)).is_some());
    }

    #[test]
    fn has_active_mc_session_matches_direct_alias_and_expected_ids() {
        let wlan_short = ShortDeviceId::from_hex("11223344").unwrap();
        let peer = PeerIdentity {
            short_id: wlan_short,
            cert_did: "did:fixture:11223344".to_string(),
            endpoint: None,
        };
        let peers = vec![MessageCenterPeer {
            peer,
            medium: MediumKind::Wlan,
        }];

        assert!(has_active_mc_session(&peers, "11223344", None, None));
        assert!(has_active_mc_session(
            &peers,
            "AABBCCDD",
            Some(wlan_short),
            None
        ));
        assert!(has_active_mc_session(
            &peers,
            "AABBCCDD",
            None,
            Some(wlan_short)
        ));
        assert!(!has_active_mc_session(
            &peers,
            "AABBCCDD",
            None,
            Some(ShortDeviceId::from_hex("55667788").unwrap())
        ));
    }
}
