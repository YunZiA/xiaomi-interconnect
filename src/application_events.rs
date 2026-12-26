//! Runtime 与应用接口共享的变更契约。每个业务有独立的版本和订阅游标。
//! 通知仅表示缓存失效，订阅者可合并中间更新后再读取权威值。

pub(crate) mod commands;
use std::collections::HashMap;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Domain {
    Account,
    Device,
    Clipboard,
    Transfer,
    Mirror,
    Notification,
    Relay,
    Ring,
    Hotspot,
    Settings,
    Updater,
}

impl Domain {
    pub(crate) const ALL: [Self; 11] = [
        Self::Account,
        Self::Device,
        Self::Clipboard,
        Self::Transfer,
        Self::Mirror,
        Self::Notification,
        Self::Relay,
        Self::Ring,
        Self::Hotspot,
        Self::Settings,
        Self::Updater,
    ];
}

/// 每个任务只保留最后一次变更的版本。整表清空或不同任务超过上限时，落后的订阅者只重读互传。
#[derive(Default)]
pub(crate) struct Version {
    revision: u64,
    reset_at: u64,
    tasks: HashMap<String, u64>,
}

#[derive(Default)]
pub(crate) struct Changes {
    channels: [Channel; Domain::ALL.len()],
}

struct Channel(watch::Sender<Version>);

impl Default for Channel {
    fn default() -> Self {
        Self(watch::channel(Version::default()).0)
    }
}

impl Changes {
    pub(crate) fn notify(&self, domain: Domain) {
        self.channels[domain as usize].0.send_modify(|version| {
            version.revision = version.revision.wrapping_add(1);
            version.reset_at = version.revision;
            version.tasks.clear();
        });
    }

    pub(crate) fn transfer(&self, id: &str) {
        self.channels[Domain::Transfer as usize]
            .0
            .send_modify(|version| {
                version.revision = version.revision.wrapping_add(1);
                if let Some(last) = version.tasks.get_mut(id) {
                    *last = version.revision;
                    return;
                }
                if version.tasks.len() == 256 {
                    version.tasks.clear();
                    version.reset_at = version.revision;
                }
                version.tasks.insert(id.into(), version.revision);
            });
    }

    pub(crate) fn subscribe(&self, domain: Domain) -> Subscription {
        let receiver = self.channels[domain as usize].0.subscribe();
        let revision = receiver.borrow().revision;
        Subscription { receiver, revision }
    }
}

pub(crate) struct Subscription {
    receiver: watch::Receiver<Version>,
    revision: u64,
}

impl Subscription {
    /// 最近一次取走的版本。只有游标未推进时才能向旧页追加数据。
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.receiver.changed().await
    }

    pub(crate) fn is_stale(&self) -> bool {
        self.receiver.has_changed().unwrap_or(true)
    }

    /// 在开始读取前确认版本。返回 None 表示需重读本业务，包括首次加载、整表清理和日志溢出。
    pub(crate) fn take_tasks(&mut self) -> Option<Vec<String>> {
        let version = self.receiver.borrow_and_update();
        let last = std::mem::replace(&mut self.revision, version.revision);
        if last >= version.revision || last < version.reset_at {
            return None;
        }
        let mut ids: Vec<_> = version
            .tasks
            .iter()
            .filter(|(_, revision)| **revision > last)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_unstable();
        Some(ids)
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> bool {
        self.receiver.has_changed().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_coalesced_per_subscriber_and_gaps_only_reset_transfers() {
        let changes = Changes::default();
        let mut fast = changes.subscribe(Domain::Transfer);
        let mut slow = changes.subscribe(Domain::Transfer);
        let history = changes.subscribe(Domain::Clipboard);
        for _ in 0..100 {
            for id in ["task-a", "task-b"].iter().cycle().take(100) {
                changes.transfer(id);
            }
            assert_eq!(fast.take_tasks().unwrap(), ["task-a", "task-b"]);
        }
        assert_eq!(slow.take_tasks().unwrap(), ["task-a", "task-b"]);
        for i in 0..257 {
            changes.transfer(&format!("fixture-{i}"));
        }
        assert_eq!(slow.take_tasks(), None);
        fast.take_tasks();
        assert!(!history.pending());
        changes.notify(Domain::Transfer);
        changes.transfer("task-c");
        assert_eq!(fast.take_tasks(), None);
    }
}
