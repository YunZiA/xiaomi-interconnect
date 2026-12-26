//! 每个业务单独持有命令租约、修订号和唤醒器。界面取消任务与正常返回走同一条补读路径。

use crate::application_api::{events::Domain, HistoryQuery};
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct DomainStore {
    revision: u64,
    pending: Vec<Weak<()>>,
    pub(super) refresh: Arc<Notify>,
    pub(super) query: HistoryQuery,
    /// 续页请求保留到提交，合并滚动条连续触发的加载。
    pub(super) append_after: Option<i64>,
}

pub(crate) struct SnapshotCommand {
    lease: Option<Arc<()>>,
    refresh: Arc<Notify>,
}

impl Drop for SnapshotCommand {
    fn drop(&mut self) {
        self.lease.take();
        self.refresh.notify_one();
    }
}

impl DomainStore {
    pub(super) fn begin(&mut self) -> SnapshotCommand {
        self.invalidate();
        self.pending.retain(|lease| lease.strong_count() > 0);
        let lease = Arc::new(());
        self.pending.push(Arc::downgrade(&lease));
        SnapshotCommand {
            lease: Some(lease),
            refresh: self.refresh.clone(),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.append_after = None;
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn readable_revision(&self) -> Option<u64> {
        self.pending
            .iter()
            .all(|lease| lease.strong_count() == 0)
            .then_some(self.revision)
    }
}

/// 外部媒体、无线电、系统自启和会话握手尚有不经过命令入口的变化。历史和互传无需周期扫描。
pub(super) fn correction_interval(domain: Domain) -> Option<Duration> {
    match domain {
        Domain::Device | Domain::Mirror | Domain::Relay => Some(Duration::from_secs(2)),
        Domain::Account | Domain::Settings => Some(Duration::from_secs(60)),
        Domain::Clipboard
        | Domain::Transfer
        | Domain::Notification
        | Domain::Ring
        | Domain::Hotspot
        | Domain::Updater => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_order_command_cannot_overwrite_newer_optimistic_snapshot() {
        let mut settings = DomainStore::default();
        let transfer = DomainStore::default();
        let stale = settings.readable_revision();
        let first = settings.begin();
        let second = settings.begin();
        drop(second);
        assert_eq!(settings.readable_revision(), None);
        assert_eq!(transfer.readable_revision(), Some(0));
        drop(first);
        assert_ne!(settings.readable_revision(), stale);
        assert!(settings.readable_revision().is_some());
    }
}
