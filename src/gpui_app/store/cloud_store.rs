//! 小米云快照、账号边界和全量同步；页面不拥有独立的云数据副本。

use super::{FeedbackBus, RuntimeStore};
use crate::gpui_app::backend::{CloudSnapshot, DaemonClient};
use gpui::{App, Context, Entity};
use std::sync::Arc;

pub(crate) struct CloudStore {
    snapshot: Arc<CloudSnapshot>,
    runtime: Entity<RuntimeStore>,
    feedback: Entity<FeedbackBus>,
    account_generation: u64,
    syncing: bool,
    error: Option<String>,
}

impl CloudStore {
    pub(crate) fn new(
        runtime: Entity<RuntimeStore>,
        feedback: Entity<FeedbackBus>,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = runtime.read(cx).snapshot();
        let generation = runtime.read(cx).account_generation();
        let cached = cached_for_account(&runtime.read(cx).client(), &snapshot);
        cx.observe(&runtime, |this, _, cx| {
            this.align_account(cx);
        })
        .detach();
        Self {
            snapshot: Arc::new(cached),
            runtime,
            feedback,
            account_generation: generation,
            syncing: false,
            error: None,
        }
    }

    pub(crate) fn snapshot(&self) -> Arc<CloudSnapshot> {
        self.snapshot.clone()
    }
    pub(crate) fn syncing(&self) -> bool {
        self.syncing
    }
    pub(crate) fn error(&self) -> Option<String> {
        self.error.clone()
    }
    pub(crate) fn account_generation(&self) -> u64 {
        self.account_generation
    }
    pub(crate) fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
    }

    pub(crate) fn session(&self, cx: &App) -> DaemonClient {
        let runtime = self.runtime.read(cx);
        let snapshot = runtime.snapshot();
        let uid = if snapshot.logged_in {
            &snapshot.account_user_id
        } else {
            ""
        };
        runtime.client().cloud_session(uid)
    }

    /// 登录完成与发起首次同步可以发生在同一轮 GPUI 更新中，不能等待观察回调才切换账号。
    fn align_account(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.read(cx);
        let generation = runtime.account_generation();
        if self.account_generation == generation {
            return;
        }
        self.account_generation = generation;
        self.snapshot = Arc::new(cached_for_account(&runtime.client(), &runtime.snapshot()));
        self.syncing = false;
        self.error = None;
        cx.notify();
    }

    /// 只在页面成功收到属于当前账号的业务响应后修改数据；缓存写入统一由 Store 管理。
    pub(crate) fn mutate<R>(
        &mut self,
        update: impl FnOnce(&mut CloudSnapshot) -> R,
        persist: bool,
        cx: &mut Context<Self>,
    ) -> R {
        self.align_account(cx);
        let result = update(Arc::make_mut(&mut self.snapshot));
        if persist {
            self.persist_current(cx);
        }
        cx.notify();
        result
    }

    fn persist_current(&self, cx: &Context<Self>) {
        self.runtime.read(cx).client().save_cloud_snapshot(&self.snapshot);
    }

    /// 仅持久化既有快照，不执行空写操作、克隆整份数据或重复发布更新。
    pub(crate) fn persist(&mut self, cx: &mut Context<Self>) {
        self.align_account(cx);
        self.persist_current(cx);
    }

    pub(crate) fn sync_all(&mut self, cx: &mut Context<Self>) {
        self.align_account(cx);
        if self.syncing {
            return;
        }
        let client = self.session(cx);
        if !client.cloud_session_is_current() {
            self.feedback
                .update(cx, |bus, cx| bus.toast("请先登录小米账号".into(), cx));
            return;
        }
        let session = client.clone();
        let generation = self.account_generation;
        let previous = self.snapshot.as_ref().clone();
        let baseline = self.snapshot.clone();
        self.syncing = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.sync_all_snapshot(16, previous).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.account_generation != generation || !session.cloud_session_is_current() {
                    return;
                }
                this.syncing = false;
                let message = match result {
                    Ok(mut snapshot) => {
                        preserve_local_changes(&baseline, &this.snapshot, &mut snapshot);
                        this.snapshot = Arc::new(snapshot);
                        session.save_cloud_snapshot(&this.snapshot);
                        if this.snapshot.sync_errors.is_empty() {
                            "已同步小米云服务数据".into()
                        } else {
                            let msg = format!(
                                "部分云服务同步失败（已保留旧缓存）：{}",
                                this.snapshot.sync_errors.join("、")
                            );
                            this.error = Some(msg.clone());
                            msg
                        }
                    }
                    Err(err) => {
                        this.error = Some(err.to_string());
                        format!("云服务同步失败：{err}")
                    }
                };
                this.feedback.update(cx, |bus, cx| bus.toast(message, cx));
                cx.notify();
            });
        })
        .detach();
    }
}

fn cached_for_account(
    client: &DaemonClient,
    snapshot: &crate::gpui_app::backend::AppSnapshot,
) -> CloudSnapshot {
    if !snapshot.logged_in {
        return CloudSnapshot::default();
    }
    client
        .load_cloud_snapshot(&snapshot.account_user_id)
        .unwrap_or_else(|| CloudSnapshot {
            user_id: snapshot.account_user_id.clone(),
            ..Default::default()
        })
}

/// 全量拉取开始后的成功写入优先于旧的拉取结果，按业务域合并而不是整份覆盖。
fn preserve_local_changes(
    baseline: &CloudSnapshot,
    current: &CloudSnapshot,
    incoming: &mut CloudSnapshot,
) {
    macro_rules! preserve { ($($field:ident),* $(,)?) => { $(if current.$field != baseline.$field { incoming.$field = current.$field.clone(); })* }; }
    preserve!(
        notes,
        deleted_notes,
        note_folders,
        todos,
        albums,
        medias,
        deleted_medias,
        transfers,
        find_devices
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpui_app::{
        backend::AppSnapshot,
        store::{test_support::TestBackend, ViewServices},
    };
    use gpui::{AppContext, TestAppContext};
    #[test]
    fn completed_mutation_is_not_lost_to_older_full_sync() {
        let baseline = CloudSnapshot::default();
        let mut current = baseline.clone();
        current
            .transfers
            .push(crate::gpui_app::backend::CloudTransferTaskView {
                task_id: "synthetic".into(),
                file_name: "example.txt".into(),
                size: 1,
                is_upload: true,
                status: "completed".into(),
                finished_at: 1,
                local_path: None,
            });
        let mut incoming = baseline.clone();
        incoming.synced_at_ms = 42;
        preserve_local_changes(&baseline, &current, &mut incoming);
        assert_eq!(incoming.transfers, current.transfers);
        assert_eq!(incoming.synced_at_ms, 42);
    }

    #[gpui::test]
    fn account_change_is_aligned_before_the_next_cloud_mutation(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let owner = cx.new(|cx| {
            ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx)
        });
        owner.update(cx, |services, cx| {
            services.update_cloud(cx, false, |snapshot| snapshot.synced_at_ms = 42);
            services.update_snapshot(cx, |snapshot| {
                snapshot.logged_in = true;
                snapshot.account_user_id = "synthetic-account".into();
            });
            // 观察者尚未执行，写入口也必须按最新账号初始化快照。
            services.update_cloud(cx, false, |snapshot| {
                assert_eq!(snapshot.user_id, "synthetic-account");
                assert_eq!(snapshot.synced_at_ms, 0);
                snapshot.synced_at_ms = 84;
            });
        });
        owner.read_with(cx, |services, cx| {
            assert_eq!(services.cloud_snapshot(cx).synced_at_ms, 84)
        });
    }
}
