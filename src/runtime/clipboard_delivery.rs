//! 远端剪贴板事件的有界投递账本。系统剪贴板和历史存储各自领取、结算及重试。

use super::clipboard_store::{ClipboardApplyOutcome, ClipboardSinkState};
use std::{collections::VecDeque, path::{Path, PathBuf}, time::{Duration, Instant}};

pub(super) const DEDUP_WINDOW: Duration = Duration::from_secs(4);
const RECOVERY_WINDOW: Duration = Duration::from_secs(60);
const MAX_RECENT_EVENTS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ApplyPlan {
    id: u64,
    attempt: u64,
    pub(super) system: bool,
    pub(super) history: bool,
}

type HistoryResult = anyhow::Result<(crate::host::storage::ClipboardRecord, bool)>;

impl ApplyPlan {
    pub(super) fn execute(
        self, system: impl FnOnce() -> anyhow::Result<()>, history: impl FnOnce() -> HistoryResult,
    ) -> (Option<anyhow::Result<()>>, Option<HistoryResult>) {
        (self.system.then(system), self.history.then(history))
    }
}

struct Entry {
    id: u64,
    attempt: u64,
    source: String,
    sequence: Option<u8>,
    digest: [u8; 32],
    received_at: Instant,
    // None 专用于文件开始公告；不把其成功通知当作内容投递。
    outcome: Option<ClipboardApplyOutcome>,
    // 仅在两个落点均失败时保留本次私有接收文件，允许同一路径重试。
    unclaimed_file: Option<PathBuf>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(path) = self.unclaimed_file.take() { let _ = std::fs::remove_file(path); }
    }
}

#[derive(Default)]
pub(super) struct ClipboardDeliveryBook {
    entries: VecDeque<Entry>,
    next_id: u64,
}

impl ClipboardDeliveryBook {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|entry| {
            let window = if entry.outcome.as_ref().is_some_and(|outcome|
                outcome.system == ClipboardSinkState::Failed || outcome.history == ClipboardSinkState::Failed) {
                RECOVERY_WINDOW
            } else { DEDUP_WINDOW };
            entry.outcome.as_ref().is_some_and(|outcome| outcome.is_pending())
                || now.saturating_duration_since(entry.received_at) <= window
        });
    }

    fn matches(entry: &Entry, source: &str, sequence: Option<u8>, digest: &[u8; 32], content: bool) -> bool {
        entry.outcome.is_some() == content && entry.source == source && &entry.digest == digest
            && (entry.sequence == sequence || entry.sequence.is_none() || sequence.is_none())
    }

    fn reserve_slot(&mut self) -> bool {
        if self.entries.len() < MAX_RECENT_EVENTS { return true; }
        // 不淘汰未结算的领取，否则同一事件可能被同时执行两次。
        let index = self.entries.iter().position(|entry| entry.outcome.as_ref().is_none_or(|outcome|
            !outcome.is_pending() && outcome.system != ClipboardSinkState::Failed && outcome.history != ClipboardSinkState::Failed))
            .or_else(|| self.entries.iter().position(|entry| !entry.outcome.as_ref().is_some_and(ClipboardApplyOutcome::is_pending)));
        let Some(index) = index else { return false; };
        self.entries.remove(index);
        true
    }

    pub(super) fn register_announcement(&mut self, source: &str, sequence: Option<u8>, digest: [u8; 32], now: Instant) -> bool {
        self.prune(now);
        let source = crate::continuity::netbus::peer::canonical_peer_key(source);
        if self.entries.iter().any(|entry| Self::matches(entry, &source, sequence, &digest, false))
            || !self.reserve_slot() { return false; }
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.push_back(Entry { id: self.next_id, attempt: 0, source, sequence, digest, received_at: now, outcome: None, unclaimed_file: None });
        true
    }

    /// 优先使用同一事件的落点结果，而不是用历史栈顶覆盖失败记录。
    /// 无序号且无近期账本时，调用者可保留既有历史查询抑制策略。
    pub(super) fn begin(&mut self, source: &str, sequence: Option<u8>, digest: [u8; 32], historical_duplicate: bool, now: Instant) -> Option<ApplyPlan> {
        self.prune(now);
        let source = crate::continuity::netbus::peer::canonical_peer_key(source);
        let index = self.entries.iter().rposition(|entry| entry.sequence == sequence && Self::matches(entry, &source, sequence, &digest, true))
            .or_else(|| self.entries.iter().rposition(|entry| Self::matches(entry, &source, sequence, &digest, true)));
        if let Some(entry) = index.and_then(|index| self.entries.get_mut(index)) {
            let outcome = entry.outcome.as_mut().unwrap();
            // 无序号副本关联到已知序号后，下一个不同的已知序号不能再误匹配它。
            if entry.sequence.is_none() {
                entry.sequence = sequence;
                outcome.sequence = sequence;
            }
            if outcome.is_pending() { return None; }
            let system = outcome.system == ClipboardSinkState::Failed;
            let history = outcome.history == ClipboardSinkState::Failed;
            if !system && !history { return None; }
            entry.attempt = entry.attempt.wrapping_add(1);
            if system { outcome.system = ClipboardSinkState::Pending; }
            if history { outcome.history = ClipboardSinkState::Pending; }
            return Some(ApplyPlan { id: entry.id, attempt: entry.attempt, system, history });
        }
        if historical_duplicate || !self.reserve_slot() { return None; }
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.entries.push_back(Entry {
            id, attempt: 1, source: source.clone(), sequence, digest, received_at: now, unclaimed_file: None,
            outcome: Some(ClipboardApplyOutcome {
                source_device_id: source, sequence, system: ClipboardSinkState::Pending, history: ClipboardSinkState::Pending,
            }),
        });
        Some(ApplyPlan { id, attempt: 1, system: true, history: true })
    }

    pub(super) fn settle(
        &mut self, plan: ApplyPlan, system: Option<&anyhow::Result<()>>,
        history: Option<&anyhow::Result<(crate::host::storage::ClipboardRecord, bool)>>,
        now: Instant,
    ) -> Option<ClipboardApplyOutcome> {
        self.settle_file(plan, system, history, now, None)
    }

    pub(super) fn settle_file(
        &mut self, plan: ApplyPlan, system: Option<&anyhow::Result<()>>,
        history: Option<&anyhow::Result<(crate::host::storage::ClipboardRecord, bool)>>,
        now: Instant, path: Option<&Path>,
    ) -> Option<ClipboardApplyOutcome> {
        let entry = self.entries.iter_mut().find(|entry| entry.id == plan.id && entry.attempt == plan.attempt)?;
        let outcome = entry.outcome.as_mut()?;
        if plan.system && outcome.system == ClipboardSinkState::Pending {
            outcome.system = if system.is_some_and(Result::is_ok) { ClipboardSinkState::Applied } else { ClipboardSinkState::Failed };
        }
        if plan.history && outcome.history == ClipboardSinkState::Pending {
            outcome.history = match history {
                Some(Ok((_, true))) => ClipboardSinkState::Persisted,
                Some(Ok((_, false))) => ClipboardSinkState::MemoryOnly,
                _ => ClipboardSinkState::Failed,
            };
        }
        entry.received_at = now;
        if let Some(path) = path {
            if let Some(old) = entry.unclaimed_file.take() {
                if old != path { let _ = std::fs::remove_file(old); }
            }
            if outcome.system == ClipboardSinkState::Failed && outcome.history == ClipboardSinkState::Failed {
                entry.unclaimed_file = Some(path.to_path_buf());
            }
        }
        let snapshot = outcome.clone();
        if let Some(path) = path {
            // 同一路径被再次移交时只能有一个清理所有者；任何成功落点都不得被旧失败记录删除。
            for other in self.entries.iter_mut().filter(|other| other.id != plan.id) {
                if other.unclaimed_file.as_deref() == Some(path) { other.unclaimed_file = None; }
            }
        }
        Some(snapshot)
    }

    pub(super) fn outcomes(&self) -> Vec<ClipboardApplyOutcome> {
        self.entries.iter().filter_map(|entry| entry.outcome.clone()).collect()
    }

    pub(super) fn clear(&mut self) { self.entries.clear(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::storage::ClipboardRecord;

    fn record() -> ClipboardRecord {
        ClipboardRecord { id: 0, content: "示例".into(), mime_type: "text/plain".into(),
            is_across_devices: true, source_device_id: Some("ABCDEF01".into()), source_device_name: None,
            source_device_type: None, created_at_ms: 0, is_favorite: false }
    }

    #[test]
    fn retry_only_failed_history_and_keep_successful_system_write() {
        let mut book = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let first = book.begin("ABCDEF01", Some(0), [1; 32], false, now).unwrap();
        assert!(book.begin("ABCDEF01", Some(0), [1; 32], false, now).is_none());
        book.settle(first, Some(&Ok(())), Some(&Err(anyhow::anyhow!("模拟磁盘失败"))), now).unwrap();
        let retry = book.begin("ABCDEF01", Some(0), [1; 32], false, now).unwrap();
        assert!(!retry.system && retry.history);
        assert!(book.settle(first, Some(&Err(anyhow::anyhow!("迟到结果"))), None, now).is_none());
        let (system, history) = retry.execute(|| panic!("成功的系统写入不得再次执行"), || Ok((record(), true)));
        let final_state = book.settle(retry, system.as_ref(), history.as_ref(), now).unwrap();
        assert_eq!(final_state.system, ClipboardSinkState::Applied);
        assert_eq!(final_state.history, ClipboardSinkState::Persisted);
        assert!(book.begin("ABCDEF01", Some(0), [1; 32], false, now).is_none());
    }

    #[test]
    fn historical_duplicate_does_not_hide_failed_system_sink_and_memory_history_is_success() {
        let mut book = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let first = book.begin("ABCDEF01", None, [1; 32], false, now).unwrap();
        book.settle(first, Some(&Err(anyhow::anyhow!("模拟剪贴板占用"))), Some(&Ok((record(), false))), now).unwrap();
        let later = now + DEDUP_WINDOW + Duration::from_secs(1);
        let retry = book.begin("abcdef01", None, [1; 32], true, later).unwrap();
        assert!(retry.system && !retry.history);
        let (system, history) = retry.execute(|| Ok(()), || panic!("已保存的内存历史不得再入库"));
        let done = book.settle(retry, system.as_ref(), history.as_ref(), later).unwrap();
        assert_eq!(done.history, ClipboardSinkState::MemoryOnly);
        assert!(book.begin("ABCDEF01", None, [1; 32], true, now).is_none());
    }

    #[test]
    fn failed_both_sinks_retry_independently_and_reset_rejects_old_attempt() {
        let mut book = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let first = book.begin("ABCDEF01", Some(1), [1; 32], false, now).unwrap();
        book.settle(first, None, None, now);
        let retry = book.begin("ABCDEF01", Some(1), [1; 32], false, now).unwrap();
        assert!(retry.system && retry.history);
        book.clear();
        let next = book.begin("ABCDEF01", Some(1), [1; 32], false, now).unwrap();
        assert!(book.settle(retry, Some(&Ok(())), Some(&Ok((record(), true))), now).is_none());
        assert!(book.settle(next, Some(&Ok(())), Some(&Ok((record(), true))), now).is_some());
    }

    #[test]
    fn failed_file_remains_available_for_same_path_retry_and_success_releases_cleanup_ownership() {
        let root = std::env::temp_dir().join(format!("clipboard-delivery-fixture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("sample.bin");
        std::fs::write(&path, b"fixture").unwrap();
        let now = Instant::now();
        let mut book = ClipboardDeliveryBook::default();
        let first = book.begin("ABCDEF01", Some(1), [1; 32], false, now).unwrap();
        book.settle_file(first, None, None, now, Some(&path)).unwrap();
        assert!(path.is_file());
        let retry = book.begin("ABCDEF01", Some(1), [1; 32], false, now).unwrap();
        book.settle_file(retry, Some(&Ok(())), Some(&Ok((record(), true))), now, Some(&path)).unwrap();
        book.clear();
        assert!(path.is_file(), "已经移交给系统或历史的文件不可被账本清理");
        let failed = root.join("unclaimed.bin");
        std::fs::write(&failed, b"fixture").unwrap();
        let pending = book.begin("ABCDEF01", Some(2), [2; 32], false, now).unwrap();
        book.settle_file(pending, None, None, now, Some(&failed)).unwrap();
        book.clear();
        assert!(!failed.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unsequenced_duplicate_becomes_known_without_suppressing_next_known_sequence() {
        let mut book = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let first = book.begin("ABCDEF01", None, [1; 32], false, now).unwrap();
        book.settle(first, Some(&Ok(())), Some(&Ok((record(), true))), now);
        assert!(book.begin("ABCDEF01", Some(0), [1; 32], false, now).is_none());
        assert!(book.begin("ABCDEF01", Some(1), [1; 32], false, now).is_some());
    }
}
