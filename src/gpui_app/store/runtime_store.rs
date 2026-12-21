//! 进程内 Runtime 快照的唯一持有者；变更推送、低频兜底及即时刷新共享同一修订号。

use super::FeedbackBus;
use crate::gpui_app::backend::{AppSnapshot, DaemonClient};
use gpui::{Context, Entity};
use std::{sync::{Arc, Weak}, time::Duration};

/// 操作发起时捕获修订号，任务取消或页面销毁会释放持有的租约。
pub(crate) struct SnapshotCommand {
    revision: u64,
    _lease: Arc<CommandLease>,
}

struct CommandLease {
    released: Arc<tokio::sync::Notify>,
}

impl Drop for CommandLease {
    fn drop(&mut self) {
        // 最后一个强引用释放后唤醒观察器；错误或页面取消同样需要刷新权威状态。
        self.released.notify_one();
    }
}

pub(crate) struct RuntimeStore {
    snapshot: Arc<AppSnapshot>,
    client: DaemonClient,
    feedback: Entity<FeedbackBus>,
    revision: u64,
    pending_commands: Vec<(u64, Weak<CommandLease>)>,
    command_released: Arc<tokio::sync::Notify>,
    account_generation: u64,
    backend_account_generation: u64,
    hotspot_target_device_id: Option<String>,
}

impl RuntimeStore {
    pub(crate) fn new(
        client: DaemonClient,
        initial: AppSnapshot,
        feedback: Entity<FeedbackBus>,
    ) -> Self {
        let backend_account_generation = client.account_session_generation();
        Self {
            snapshot: Arc::new(initial),
            client,
            feedback,
            revision: 0,
            pending_commands: Vec::new(),
            command_released: Arc::new(tokio::sync::Notify::new()),
            account_generation: 0,
            backend_account_generation,
            hotspot_target_device_id: None,
        }
    }

    pub(crate) fn start_observing(&self, cx: &mut Context<Self>) {
        let poll_client = self.client.clone();
        let mut changes = poll_client.subscribe_runtime_changes();
        let command_released = self.command_released.clone();
        cx.spawn(async move |this, cx| {
            loop {
                // 尚未接入事件的外部媒体统计和系统设置保留低频兜底；常规状态由 Runtime 唤醒。
                tokio::select! {
                    changed = changes.changed() => { if changed.is_err() { break; } },
                    _ = command_released.notified() => {},
                    _ = cx.background_executor().timer(Duration::from_secs(2)) => {},
                }
                let Ok(revision) = this.read_with(cx, |this, _| (!this.has_pending_commands()).then_some(this.revision)) else {
                    break;
                };
                let Some(revision) = revision else { continue; };
                let client = poll_client.clone();
                let snap = cx
                    .background_executor()
                    .spawn(async move {
                        client.refresh_account_profile();
                        client.fetch_snapshot()
                    })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        // 读取发出后若已有其他操作发布更新，则下一轮重读，不覆盖较新的乐观状态。
                        if this.revision == revision && !this.has_pending_commands() {
                            this.replace(snap, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn snapshot(&self) -> Arc<AppSnapshot> {
        self.snapshot.clone()
    }

    fn has_pending_commands(&self) -> bool {
        self.pending_commands.iter().any(|(_, lease)| lease.strong_count() != 0)
    }

    pub(crate) fn begin_command(&mut self) -> SnapshotCommand {
        self.revision = self.revision.wrapping_add(1);
        self.pending_commands.retain(|(_, lease)| lease.strong_count() != 0);
        let lease = Arc::new(CommandLease { released: self.command_released.clone() });
        self.pending_commands.push((self.revision, Arc::downgrade(&lease)));
        SnapshotCommand { revision: self.revision, _lease: lease }
    }

    pub(crate) fn finish_command(&mut self, command: &SnapshotCommand, snapshot: AppSnapshot, cx: &mut Context<Self>) {
        self.pending_commands.retain(|(revision, lease)| *revision != command.revision && lease.strong_count() != 0);
        if self.has_pending_commands() { return; }
        if self.revision == command.revision {
            self.replace(snapshot, cx);
        } else {
            // 旧操作即使最后完成，也只能触发一次重新读取，不得覆盖更新的乐观状态。
            self.refresh(cx);
        }
    }
    pub(crate) fn client(&self) -> DaemonClient {
        self.client.clone()
    }
    pub(crate) fn account_generation(&self) -> u64 {
        self.account_generation
    }
    pub(crate) fn hotspot_target_device_id(&self) -> Option<&str> {
        self.hotspot_target_device_id.as_deref()
    }

    pub(crate) fn set_hotspot_target(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        self.hotspot_target_device_id = target;
        cx.notify();
    }

    pub(crate) fn replace(&mut self, snapshot: AppSnapshot, cx: &mut Context<Self>) {
        let backend_generation = self.client.account_session_generation();
        let account_changed = self.snapshot.logged_in != snapshot.logged_in
            || self.snapshot.account_user_id != snapshot.account_user_id
            || (snapshot.logged_in && self.backend_account_generation != backend_generation);
        self.backend_account_generation = backend_generation;
        if *self.snapshot == snapshot && !account_changed {
            return;
        }
        if account_changed {
            self.account_generation = self.account_generation.wrapping_add(1);
            self.hotspot_target_device_id = None;
        }
        if self.snapshot.ringfind_status_event_id != snapshot.ringfind_status_event_id {
            if let Some(message) = snapshot.ringfind_status_message.clone() {
                self.feedback.update(cx, |bus, cx| bus.toast(message, cx));
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.snapshot = Arc::new(snapshot);
        cx.notify();
    }

    pub(crate) fn mutate<R>(
        &mut self,
        update: impl FnOnce(&mut AppSnapshot) -> R,
        cx: &mut Context<Self>,
    ) -> R {
        self.revision = self.revision.wrapping_add(1);
        let account = (
            self.snapshot.logged_in,
            self.snapshot.account_user_id.clone(),
        );
        let result = update(Arc::make_mut(&mut self.snapshot));
        let backend_generation = self.client.account_session_generation();
        let backend_changed =
            self.snapshot.logged_in && self.backend_account_generation != backend_generation;
        self.backend_account_generation = backend_generation;
        if account
            != (
                self.snapshot.logged_in,
                self.snapshot.account_user_id.clone(),
            )
            || backend_changed
        {
            self.account_generation = self.account_generation.wrapping_add(1);
            self.hotspot_target_device_id = None;
        }
        cx.notify();
        result
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.has_pending_commands() { return; }
        let client = self.client.clone();
        let revision = self.revision;
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    client.refresh_account_profile();
                    client.fetch_snapshot()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.revision == revision && !this.has_pending_commands() {
                    this.replace(snap, cx);
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext;

    #[gpui::test]
    fn released_command_reconciles_watch_edge_consumed_during_pending_lease(cx: &mut gpui::TestAppContext) {
        let backend = crate::gpui_app::store::test_support::TestBackend::new();
        let initial = backend.client.fetch_snapshot();
        let previous = initial.notifications_enabled;
        let feedback = cx.new(|_| FeedbackBus::default());
        let store = cx.new(|cx| {
            let store = RuntimeStore::new(backend.client.clone(), initial, feedback);
            store.start_observing(cx);
            store
        });
        let command = store.update(cx, |store, _| store.begin_command());
        backend.client.set_notifications(!previous).unwrap();
        cx.run_until_parked();
        assert_eq!(store.read_with(cx, |store, _| store.snapshot().notifications_enabled), previous);

        // 模拟错误或取消：没有 finish_command，租约释放后仍必须立即补读。
        drop(command);
        cx.run_until_parked();
        assert_eq!(store.read_with(cx, |store, _| store.snapshot().notifications_enabled), !previous);
    }

    #[gpui::test]
    fn out_of_order_command_cannot_overwrite_newer_optimistic_snapshot(cx: &mut gpui::TestAppContext) {
        let backend = crate::gpui_app::store::test_support::TestBackend::new();
        let feedback = cx.new(|_| FeedbackBus::default());
        let store = cx.new(|_| RuntimeStore::new(backend.client.clone(), AppSnapshot::default(), feedback));
        store.update(cx, |store, cx| {
            let first = store.begin_command();
            store.mutate(|snapshot| snapshot.device_name = "新值".into(), cx);
            let second = store.begin_command();
            let stale = AppSnapshot { device_name: "旧值".into(), ..Default::default() };
            store.finish_command(&first, stale, cx);
            assert_eq!(store.snapshot().device_name, "新值");
            let confirmed = AppSnapshot { device_name: "已保存新值".into(), ..Default::default() };
            store.finish_command(&second, confirmed, cx);
            assert_eq!(store.snapshot().device_name, "已保存新值");
        });
    }
}
