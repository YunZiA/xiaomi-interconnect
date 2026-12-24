//! 正文和来源索引共用一把历史锁，顺序及截断边界一致。读者只需持有轻量索引的快照。

use super::NotificationHistoryItem;
use std::{collections::HashSet, sync::Arc};

const HISTORY_LIMIT: usize = 100;

/// 无 peer_id 的旧记录仍可按设备名归组。不包含标题、正文或验证码。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotificationSource {
    pub id: i64,
    pub device_name: String,
    pub peer_id: String,
}

impl From<&NotificationHistoryItem> for NotificationSource {
    fn from(item: &NotificationHistoryItem) -> Self {
        Self {
            id: item.id,
            device_name: item.device_name.trim().into(),
            peer_id: item.peer_id.trim().into(),
        }
    }
}

#[derive(Default)]
pub(super) struct History {
    items: Vec<NotificationHistoryItem>,
    sources: Arc<Vec<NotificationSource>>,
}

impl History {
    pub(super) fn load(mut items: Vec<NotificationHistoryItem>) -> Self {
        items.truncate(HISTORY_LIMIT);
        let sources = Arc::new(items.iter().map(NotificationSource::from).collect());
        Self { items, sources }
    }

    pub(super) fn items(&self) -> &[NotificationHistoryItem] {
        &self.items
    }

    pub(super) fn sources(&self) -> Arc<Vec<NotificationSource>> {
        self.sources.clone()
    }

    pub(super) fn push(&mut self, item: NotificationHistoryItem) {
        let sources = Arc::make_mut(&mut self.sources);
        sources.insert(0, NotificationSource::from(&item));
        sources.truncate(HISTORY_LIMIT);
        self.items.insert(0, item);
        self.items.truncate(HISTORY_LIMIT);
    }

    pub(super) fn delete(&mut self, ids: &HashSet<i64>) -> usize {
        let before = self.items.len();
        self.items.retain(|item| !ids.contains(&item.id));
        let deleted = before - self.items.len();
        if deleted > 0 {
            Arc::make_mut(&mut self.sources).retain(|item| !ids.contains(&item.id));
        }
        deleted
    }
}

#[cfg(test)]
mod tests {
    use super::super::{NotificationMessage, NotifyTransService};
    use super::*;

    #[test]
    fn sources_follow_insert_eviction_delete_and_clear_without_changing_old_snapshots() {
        let service = NotifyTransService::new();
        let read = || service.read_history(|items, sources| {
            assert!(items.iter().map(|i| i.id).eq(sources.iter().map(|s| s.id)));
            sources
        });
        for _ in 0..HISTORY_LIMIT {
            service.record_notification("fixture-peer", &NotificationMessage::default());
        }
        let old = read();
        let new = service.record_notification("fixture-second", &NotificationMessage::default());
        let current = read();
        assert_eq!(current.len(), HISTORY_LIMIT);
        assert_eq!(current[0].id, new.id);
        assert_eq!(&old[..HISTORY_LIMIT - 1], &current[1..]);
        assert_eq!(service.delete_history_items(&HashSet::from([new.id])), 1);
        assert_eq!(read().len(), HISTORY_LIMIT - 1);
        service.clear_history();
        assert!(read().is_empty());
        assert_eq!(old.len(), HISTORY_LIMIT);
    }
}
