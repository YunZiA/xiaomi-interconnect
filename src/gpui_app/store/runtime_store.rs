//! 工作台组合各业务的只读状态。每个订阅独立执行，页面只接收自己声明的业务事件。

use super::{
    domain_store::{correction_interval, DomainStore},
    FeedbackBus, SnapshotCommand,
};
use crate::application_api::{
    events::{Domain, Subscription},
    AppClient, AppSnapshot, Update,
};
use gpui::{Context, EventEmitter, Task};
use std::{sync::Arc, time::Duration};

pub(crate) struct RuntimeStore {
    pub(super) snapshot: Arc<AppSnapshot>,
    client: AppClient,
    feedback: gpui::Entity<FeedbackBus>,
    pub(super) domains: [DomainStore; Domain::ALL.len()],
    observers: Vec<Task<()>>,
    account_generation: u64,
    backend_account_generation: u64,
}

impl EventEmitter<Domain> for RuntimeStore {}

impl RuntimeStore {
    pub(crate) fn new(
        client: AppClient,
        initial: AppSnapshot,
        feedback: gpui::Entity<FeedbackBus>,
    ) -> Self {
        let backend_account_generation = client.account().generation();
        Self {
            snapshot: Arc::new(initial),
            client,
            feedback,
            domains: Default::default(),
            observers: Vec::new(),
            account_generation: 0,
            backend_account_generation,
        }
    }

    pub(super) fn observe(
        &mut self,
        domain: Domain,
        mut changes: Subscription,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let refresh = self.domains[domain as usize].refresh.clone();
        self.observers.push(cx.spawn(async move |this, cx| {
            let mut committed = None;
            loop {
                let interval = if domain == Domain::Clipboard {
                    let Ok(delay) = this.read_with(cx, |store, _| {
                        store.revision(domain)?;
                        client.clipboard().next_expiry(&store.snapshot.history)
                    }) else {
                        break;
                    };
                    delay
                } else {
                    correction_interval(domain)
                };
                let forced = tokio::select! {
                    // 首读和命令补读优先于增量事件，避免互传只读到启动期间刚变化的任务。
                    biased;
                    _ = refresh.notified() => true,
                    changed = changes.changed() => {
                        if changed.is_err() { break; }
                        false
                    },
                    _ = async {
                        if let Some(delay) = interval {
                            cx.background_executor().timer(delay).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => true,
                };
                if domain == Domain::Transfer && !forced {
                    // 一次突发只读一次有变化的任务，避免每个分片都触发一次绘制。
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                }
                let Ok(revision) = this.read_with(cx, |store, _| store.revision(domain)) else {
                    break;
                };
                let Some(revision) = revision else {
                    continue;
                };
                let tasks = changes.take_tasks().filter(|_| !forced);
                let generation = client.account().generation();
                let version = (changes.revision(), generation);
                let unchanged = committed == Some(version);
                let Ok(history) = this.read_with(cx, |store, _| store.history_read(domain, unchanged)) else {
                    break;
                };
                let append = history.after.is_some();
                let reader = client.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        if domain == Domain::Account {
                            reader.account().refresh_profile();
                        }
                        reader.read_domain(domain, tasks, history)
                    })
                    .await;
                // 插入、删除或图标变化使本轮游标失效。立即处理等待中的变更，无需等待失败重试。
                if matches!(domain, Domain::Clipboard | Domain::Notification) && changes.is_stale() {
                    continue;
                }
                let update = match result {
                    Ok(update) => update,
                    Err(crate::application_api::AppError::Cancelled) if append => {
                        // 过期清理可能只改变可见范围，不一定发布插入或删除事件。
                        committed = None;
                        refresh.notify_one();
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(?domain, %error, "读取业务状态失败，保留上次结果");
                        cx.background_executor().timer(Duration::from_secs(5)).await;
                        refresh.notify_one();
                        continue;
                    }
                };
                if this
                    .update(cx, |store, cx| {
                        if store.revision(domain) == Some(revision)
                            && generation == client.account().generation()
                        {
                            committed = Some(version);
                            store.domains[domain as usize].append_after = None;
                            if append {
                                store.append_history(update, cx);
                            } else {
                                store.apply(update, generation, cx);
                            }
                        } else {
                            refresh.notify_one();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub(crate) fn snapshot(&self) -> Arc<AppSnapshot> {
        self.snapshot.clone()
    }
    pub(crate) fn client(&self) -> AppClient {
        self.client.clone()
    }
    pub(crate) fn account_generation(&self) -> u64 {
        self.account_generation
    }

    fn revision(&self, domain: Domain) -> Option<u64> {
        self.domains[domain as usize].readable_revision()
    }

    pub(super) fn begin_command(&mut self, domain: Domain) -> SnapshotCommand {
        self.domains[domain as usize].begin()
    }

    pub(crate) fn refresh(&self, domain: Domain) {
        self.domains[domain as usize].refresh.notify_one();
    }

    fn account_changed(&mut self, generation: u64) {
        self.backend_account_generation = generation;
        self.account_generation = self.account_generation.wrapping_add(1);
    }

    /// 登录操作完成后立即对齐用户，保证本轮界面事件中启动的云同步拿到新凭据。
    pub(super) fn align_account(&mut self, cx: &mut Context<Self>) {
        let generation = self.client.account().generation();
        let update = self.client.account().snapshot();
        self.domains[Domain::Account as usize].invalidate();
        self.apply(update.into(), generation, cx);
    }

    fn apply(&mut self, update: Update, generation: u64, cx: &mut Context<Self>) {
        let domain = update.domain();
        let identity_changed = matches!(&update, Update::Account(next) if
            self.snapshot.logged_in != next.logged_in ||
            self.snapshot.account_user_id != next.account_user_id ||
            (next.logged_in && self.backend_account_generation != generation));
        let last = self.snapshot.ringfind_status_event_id;
        let prev_hotspot_events: std::collections::HashMap<String, u64> = self
            .snapshot
            .hotspot_devices
            .iter()
            .map(|h| (h.device_id.to_ascii_uppercase(), h.status_event_id))
            .collect();
        let changed = update.apply(Arc::make_mut(&mut self.snapshot));
        if identity_changed {
            self.account_changed(generation);
        }
        if !changed && !identity_changed {
            return;
        }
        if last != self.snapshot.ringfind_status_event_id {
            if let Some(message) = self.snapshot.ringfind_status_message.clone() {
                self.feedback.update(cx, |bus, cx| bus.toast(message, cx));
            }
        }
        if domain == Domain::Hotspot {
            for hs in &self.snapshot.hotspot_devices {
                let prev = prev_hotspot_events
                    .get(&hs.device_id.to_ascii_uppercase())
                    .copied()
                    .unwrap_or(0);
                if hs.status_event_id > prev {
                    if let Some(message) = hs.status_message.clone() {
                        self.feedback.update(cx, |bus, cx| bus.toast(message, cx));
                    }
                }
            }
        }
        cx.emit(domain);
    }

    pub(crate) fn mutate<R>(
        &mut self,
        domain: Domain,
        update: impl FnOnce(&mut AppSnapshot) -> R,
        cx: &mut Context<Self>,
    ) -> R {
        self.domains[domain as usize].invalidate();
        let account = (domain == Domain::Account).then(|| {
            (
                self.snapshot.logged_in,
                self.snapshot.account_user_id.clone(),
            )
        });
        let result = update(Arc::make_mut(&mut self.snapshot));
        if account.is_some_and(|(logged_in, uid)| {
            logged_in != self.snapshot.logged_in || uid != self.snapshot.account_user_id
        }) {
            self.account_changed(self.client.account().generation());
        }
        cx.emit(domain);
        result
    }

    #[cfg(test)]
    pub(crate) fn replace(&mut self, snapshot: AppSnapshot, cx: &mut Context<Self>) {
        if self.snapshot.logged_in != snapshot.logged_in
            || self.snapshot.account_user_id != snapshot.account_user_id
        {
            self.account_changed(self.client.account().generation());
        }
        self.snapshot = Arc::new(snapshot);
        for domain in Domain::ALL {
            cx.emit(domain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext;

    #[gpui::test]
    fn ten_thousand_progress_events_read_only_one_transfer_batch(cx: &mut gpui::TestAppContext) {
        let backend = crate::gpui_app::store::test_support::TestBackend::new();
        let feedback = cx.new(|_| FeedbackBus::default());
        let store = cx.new(|cx| {
            let mut store = RuntimeStore::new(backend.client.clone(), backend.initial(), feedback);
            for domain in Domain::ALL {
                store.observe(domain, backend.client.subscribe(domain), cx);
            }
            store
        });
        let previous = store.read_with(cx, |store, _| store.snapshot());
        for bytes in 1..=10000 {
            backend.progress("fixture-burst", bytes);
        }
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(Duration::from_millis(60));
        cx.run_until_parked();
        let updated = store.read_with(cx, |store, _| store.snapshot());
        assert!(previous.transfers.is_empty());
        assert_eq!(updated.transfers[0].transferred_bytes, 10000);
        for domain in Domain::ALL {
            let expected = if domain == Domain::Transfer { 2 } else { 1 };
            assert_eq!(backend.read_count(domain), expected, "{domain:?}");
        }
    }

    #[gpui::test]
    fn released_command_reconciles_only_its_domain_and_does_not_block_transfers(
        cx: &mut gpui::TestAppContext,
    ) {
        let backend = crate::gpui_app::store::test_support::TestBackend::new();
        let mut initial = backend.initial();
        let previous = initial.notification_preferences.enabled;
        initial.device_id = "fixture-no-device-read".into();
        let feedback = cx.new(|_| FeedbackBus::default());
        let store = cx.new(|cx| {
            let mut store = RuntimeStore::new(backend.client.clone(), initial, feedback);
            for domain in Domain::ALL {
                store.observe(domain, backend.client.subscribe(domain), cx);
            }
            store
        });
        let command = store.update(cx, |store, _| store.begin_command(Domain::Settings));
        backend.set_notifications(!previous);
        backend.progress("task-a", 42);
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(Duration::from_millis(60));
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert_eq!(store.snapshot().notification_preferences.enabled, previous);
            assert_eq!(store.snapshot().transfers[0].transferred_bytes, 42);
        });
        drop(command);
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert_eq!(store.snapshot().notification_preferences.enabled, !previous);
            assert_eq!(store.snapshot().device_id, "fixture-no-device-read");
        });
    }
}
