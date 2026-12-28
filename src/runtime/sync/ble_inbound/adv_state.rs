//! BLE 广播去重、拉取槽位与状态机跟踪。

use crate::host::lock_policy::LatchMutex;
use crate::runtime::sync::ble_poll_scheduler::InterruptedLatestPull;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 两种拉取共用设备槽位；任务退出时释放，避免新广播被在途回退遮蔽。
pub(super) struct PullSlot(Arc<LatchMutex<HashSet<String>>>, String);

impl PullSlot {
    pub(super) fn acquire(active: &Arc<LatchMutex<HashSet<String>>>, device_id: &str) -> Option<Self> {
        let key = device_id.to_ascii_uppercase();
        active
            .with(|guard| guard.insert(key.clone()))
            .then(|| Self(Arc::clone(active), key))
    }
}

impl Drop for PullSlot {
    fn drop(&mut self) {
        self.0.with(|active| {
            active.remove(&self.1);
        });
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum AdvertisementIdentity {
    Inline(u8, String),
    Long(u8, u8, u8),
}

#[derive(Clone)]
pub(super) struct AdvertisedPull {
    pub(super) target_endpoint: interconnect_core::driver_api::BleEndpoint,
    pub(super) device_id: String,
    pub(super) device_name: String,
    pub(super) source_name: String,
    pub(super) sequence_id: u8,
    pub(super) item_id: u8,
    pub(super) mime_code: u8,
}

pub(super) struct AdvertisementState {
    pub(super) identity: AdvertisementIdentity,
    pub(super) generation: u64,
    pub(super) pull: Option<AdvertisedPull>,
    pub(super) last_seen: std::time::Instant,
    pub(super) last_attempt: Option<std::time::Instant>,
    pub(super) empty_attempts: u8,
    pub(super) error_attempts: u8,
    pub(super) last_text: Option<String>,
    pub(super) retry_after: std::time::Duration,
}

#[derive(Default)]
pub(super) struct AdvertisementStates {
    pub(super) entries: HashMap<String, AdvertisementState>,
    opaque_signatures: HashMap<String, Vec<u8>>,
    next_generation: u64,
}

impl AdvertisementStates {
    /// 序号会循环；只沿用当前事件的计数，在途旧任务不得修改新事件。
    pub(super) fn observe(
        &mut self,
        device_id: &str,
        identity: AdvertisementIdentity,
        pull: Option<AdvertisedPull>,
        now: std::time::Instant,
    ) -> bool {
        let key = device_id.to_ascii_uppercase();
        if let Some(state) = self.entries.get_mut(&key) {
            if state.identity == identity {
                if state.pull.is_some()
                    && now.saturating_duration_since(state.last_seen) >= std::time::Duration::from_secs(600)
                {
                    // 停播后重现时使旧任务失效，但保留已投递文本以免重放。
                    self.next_generation = self.next_generation.wrapping_add(1);
                    state.generation = self.next_generation;
                    state.last_attempt = None;
                    state.empty_attempts = 0;
                    state.error_attempts = 0;
                    state.retry_after = std::time::Duration::ZERO;
                }
                state.last_seen = now;
                if pull.is_some() {
                    state.pull = pull;
                }
                return false;
            }
        }
        self.next_generation = self.next_generation.wrapping_add(1);
        self.entries.insert(
            key,
            AdvertisementState {
                identity,
                generation: self.next_generation,
                pull,
                last_seen: now,
                last_attempt: None,
                empty_attempts: 0,
                error_attempts: 0,
                last_text: None,
                retry_after: std::time::Duration::ZERO,
            },
        );
        true
    }

    pub(super) fn generation(&self, device_id: &str) -> Option<u64> {
        self.entries.get(&device_id.to_ascii_uppercase()).map(|state| state.generation)
    }

    pub(super) fn observe_opaque(&mut self, device_id: &str, signature: &[u8]) {
        if !signature.is_empty() {
            let key = device_id.to_ascii_uppercase();
            if self.opaque_signatures.get(&key).map(Vec::as_slice) != Some(signature) {
                self.opaque_signatures.insert(key, signature.to_vec());
            }
        }
    }

    pub(super) fn opaque_signature(&self, device_id: &str) -> Option<&[u8]> {
        self.opaque_signatures.get(&device_id.to_ascii_uppercase()).map(Vec::as_slice)
    }

    pub(super) fn is_current(&self, device_id: &str, generation: Option<u64>, signature: Option<&[u8]>) -> bool {
        self.generation(device_id) == generation && self.opaque_signature(device_id) == signature
    }

    pub(super) fn begin_pull(&mut self, device_id: &str, now: std::time::Instant) -> Option<(AdvertisedPull, u64)> {
        let state = self.entries.get_mut(&device_id.to_ascii_uppercase())?;
        if now.saturating_duration_since(state.last_seen) >= std::time::Duration::from_secs(600)
            || state.last_attempt.is_some_and(|at| now.saturating_duration_since(at) < state.retry_after)
        {
            return None;
        }
        let pull = state.pull.clone()?;
        state.last_attempt = Some(now);
        Some((pull, state.generation))
    }

    /// 仅返回当前事件的结果；同序号的不同长文本仍须投递，同文不重放。
    pub(super) fn finish_pull(
        &mut self,
        device_id: &str,
        generation: u64,
        now: std::time::Instant,
        outcome: PullOutcome<'_>,
    ) -> Option<bool> {
        let state = self.entries.get_mut(&device_id.to_ascii_uppercase())?;
        if state.generation != generation {
            return None;
        }
        let mut changed = false;
        state.last_attempt = Some(now);
        state.retry_after = match outcome {
            PullOutcome::Text(text) => {
                state.empty_attempts = 0;
                state.error_attempts = 0;
                changed = state.last_text.as_deref() != Some(text);
                if changed {
                    state.last_text = Some(text.to_owned());
                }
                std::time::Duration::from_secs(120)
            }
            PullOutcome::Empty => {
                state.empty_attempts = state.empty_attempts.saturating_add(1);
                state.error_attempts = 0;
                std::time::Duration::from_secs(if state.empty_attempts >= 2 { 120 } else { 30 })
            }
            PullOutcome::Error => {
                state.empty_attempts = 0;
                state.error_attempts = state.error_attempts.saturating_add(1);
                std::time::Duration::from_secs(match state.error_attempts {
                    1 => 15,
                    2 => 30,
                    3 => 60,
                    _ => 120,
                })
            }
        };
        Some(changed)
    }

    pub(super) fn interrupt_pull(&mut self, device_id: &str, generation: u64) {
        if let Some(state) = self.entries.get_mut(&device_id.to_ascii_uppercase()) {
            if state.generation == generation {
                state.last_attempt = None;
            }
        }
    }
}

pub(super) enum PullOutcome<'a> {
    Text(&'a str),
    Empty,
    Error,
}

pub(super) enum PollWake {
    Latest(InterruptedLatestPull),
    Advertisement,
}

/// 记录设备最近一次轮询或投递的剪贴板内容及可选序列号。
/// 同一 `(sequence_id, text)` 不重复投递；当用户再次复制相同文本并产生新 `sequence_id` 时允许投递。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PolledClipboardRecord {
    pub(super) sequence_id: Option<i32>,
    pub(super) text: String,
}

/// 登记设备最新拉取到的剪贴板文本及可选序列号，返回本次是否应向业务层投递。
pub(super) fn remember_polled_clipboard(
    last: &mut HashMap<String, PolledClipboardRecord>,
    device_id: &str,
    sequence_id: Option<i32>,
    text: &str,
) -> bool {
    let key = device_id.to_ascii_uppercase();
    if let Some(prev) = last.get_mut(&key) {
        if prev.text == text {
            // 进程启动时从历史加载的记录无序列号；首次轮询命中同文时原地绑定其序列号，不重放旧记录。
            if prev.sequence_id.is_none() && sequence_id.is_some() {
                prev.sequence_id = sequence_id;
                return false;
            }
            if sequence_id.is_none() || prev.sequence_id == sequence_id {
                return false;
            }
            prev.sequence_id = sequence_id;
            return true;
        }
        prev.sequence_id = sequence_id;
        prev.text = text.to_owned();
        return true;
    }
    last.insert(
        key,
        PolledClipboardRecord {
            sequence_id,
            text: text.to_owned(),
        },
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_polled_clipboard_dedups_same_seq_binds_startup_and_delivers_recopy() {
        let mut last = HashMap::new();
        // 1. 首次拉取应投递；同序列号同文再次轮询应去重。
        assert!(remember_polled_clipboard(&mut last, "aabbccdd", Some(86), "hello"));
        assert!(!remember_polled_clipboard(&mut last, "AABBCCDD", Some(86), "hello"));
        // 2. 用户再次复制相同文本产生新序列号：应正常投递。
        assert!(remember_polled_clipboard(&mut last, "aabbccdd", Some(87), "hello"));
        assert!(!remember_polled_clipboard(&mut last, "aabbccdd", Some(87), "hello"));
        // 3. 新文本应正常投递。
        assert!(remember_polled_clipboard(&mut last, "aabbccdd", Some(88), "world"));

        // 4. 启动历史（无序列号）在首次轮询命中同文时仅绑定序列号，不重放；后续新序列号同文则投递。
        let mut startup = HashMap::new();
        startup.insert(
            "11223344".to_string(),
            PolledClipboardRecord {
                sequence_id: None,
                text: "cached".to_string(),
            },
        );
        assert!(!remember_polled_clipboard(&mut startup, "11223344", Some(40), "cached"));
        assert_eq!(startup.get("11223344").unwrap().sequence_id, Some(40));
        assert!(remember_polled_clipboard(&mut startup, "11223344", Some(41), "cached"));

        // 5. 均无序列号时退化为内容去重。
        let mut unsequenced = HashMap::new();
        assert!(remember_polled_clipboard(&mut unsequenced, "55667788", None, "alpha"));
        assert!(!remember_polled_clipboard(&mut unsequenced, "55667788", None, "alpha"));
        assert!(remember_polled_clipboard(&mut unsequenced, "55667788", None, "beta"));
    }
}
