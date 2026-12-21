//! 守护进程快照的唯一持有者；轮询和即时刷新共享同一代数。

use super::FeedbackBus;
use crate::gpui_app::backend::{AppSnapshot, DaemonClient};
use gpui::{Context, Entity};
use std::{sync::Arc, time::Duration};

pub(crate) struct RuntimeStore {
    snapshot: Arc<AppSnapshot>,
    client: DaemonClient,
    feedback: Entity<FeedbackBus>,
    revision: u64,
    account_generation: u64,
    backend_account_generation: u64,
    ringing_device_id: Option<String>,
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
            account_generation: 0,
            backend_account_generation,
            ringing_device_id: None,
            hotspot_target_device_id: None,
        }
    }

    pub(crate) fn start_polling(&self, cx: &mut Context<Self>) {
        let poll_client = self.client.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(800))
                    .await;
                let Ok(revision) = this.read_with(cx, |this, _| this.revision) else {
                    break;
                };
                let client = poll_client.clone();
                let snap = cx
                    .background_executor()
                    .spawn(async move { client.fetch_snapshot() })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        // 轮询发出后若已有其他操作发布更新，则下一轮重读，不覆盖较新的乐观状态。
                        if this.revision == revision {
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
    pub(crate) fn client(&self) -> DaemonClient {
        self.client.clone()
    }
    pub(crate) fn account_generation(&self) -> u64 {
        self.account_generation
    }
    pub(crate) fn ringing_device_id(&self) -> Option<&str> {
        self.ringing_device_id.as_deref()
    }
    pub(crate) fn hotspot_target_device_id(&self) -> Option<&str> {
        self.hotspot_target_device_id.as_deref()
    }

    pub(crate) fn set_ringing(
        &mut self,
        target: Option<String>,
        active: bool,
        cx: &mut Context<Self>,
    ) {
        self.ringing_device_id = target;
        self.mutate(|snapshot| snapshot.ringfind_active = active, cx);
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
            self.ringing_device_id = None;
            self.hotspot_target_device_id = None;
        }
        if !snapshot.ringfind_active {
            self.ringing_device_id = None;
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
            self.ringing_device_id = None;
            self.hotspot_target_device_id = None;
        }
        cx.notify();
        result
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let revision = self.revision;
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move { client.fetch_snapshot() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.revision == revision {
                    this.replace(snap, cx);
                }
            });
        })
        .detach();
    }
}
