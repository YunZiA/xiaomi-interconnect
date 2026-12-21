//! BLE 广播去重、拉取槽位与状态机跟踪。

use crate::runtime::sync::ble_poll_scheduler::InterruptedLatestPull;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 两种拉取共用设备槽位；任务退出时释放，避免新广播被在途回退遮蔽。
pub(super) struct PullSlot(
    Arc<std::sync::Mutex<HashSet<String>>>,
    String,
);

impl PullSlot {
    pub(super) fn acquire(active: &Arc<std::sync::Mutex<HashSet<String>>>, device_id: &str) -> Option<Self> {
        let mut guard = active.lock().ok()?;
        let key = device_id.to_ascii_uppercase();
        guard.insert(key.clone()).then(|| Self(Arc::clone(active), key))
    }
}

impl Drop for PullSlot {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.lock() {
            active.remove(&self.1);
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum AdvertisementIdentity {
    Inline(u8, String),
    Long(u8, u8, u8),
}

#[derive(Clone)]
pub(super) struct AdvertisedPull {
    pub(super) target_addr: interconnect_core::driver_api::BleAddress,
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

/// 无序号数据无法识别同文再次复制，只能把连续相同结果视作同一观察。
pub(super) fn remember_unsequenced_text(last: &mut HashMap<String, String>, device_id: &str, text: &str) -> bool {
    let key = device_id.to_ascii_uppercase();
    if last.get(&key).is_some_and(|previous| previous == text) {
        return false;
    }
    last.insert(key, text.to_owned());
    true
}
