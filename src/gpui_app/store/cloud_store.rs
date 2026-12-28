//! 小米云快照、账号边界和全量同步；页面不拥有独立的云数据副本。

use super::{FeedbackBus, RuntimeStore};
use crate::application_api::{
    events::Domain, AppError, CloudContentScope, CloudSession, CloudSnapshot,
};
use crate::i18n::{current_locale, tr, Locale};
use gpui::{App, Context, Entity};
use std::sync::Arc;

mod authorization;

pub(crate) struct CloudStore {
    snapshot: Arc<CloudSnapshot>,
    runtime: Entity<RuntimeStore>,
    feedback: Entity<FeedbackBus>,
    account_generation: u64,
    /// 首次读盘结束前保留起始快照的弱引用。期间的同步请求合并为一次，等本地传输记录就绪再发起。
    cache_baseline: Option<std::sync::Weak<CloudSnapshot>>,
    syncing: bool,
    auth: authorization::Verification,
    error: Option<CloudSyncNotice>,
}

/// 底部提示只显示摘要，云服务页保留可换行的完整说明。
#[derive(Clone)]
pub(crate) struct CloudSyncNotice {
    pub(crate) message: String,
    pub(crate) can_retry: bool,
    pub(crate) needs_authorization: bool,
    toast: String,
}

impl CloudSyncNotice {
    fn from_snapshot(snapshot: &CloudSnapshot) -> Option<Self> {
        let errors = &snapshot.sync_errors;
        if errors.modules.is_empty() {
            return None;
        }
        // 快照中的模块名沿用原有缓存值，展示时再本地化。
        fn module_name(module: &str) -> &str {
            match module {
                "云空间配额" => tr("云空间配额", "Storage"),
                "查找设备" => tr("查找设备", "Find device"),
                "待办" => tr("待办", "Tasks"),
                "笔记" => tr("笔记", "Notes"),
                "已删除笔记" => tr("已删除笔记", "Deleted notes"),
                "相册" => tr("相册", "Gallery"),
                "已删除相册" => tr("已删除相册", "Deleted photos"),
                other => other,
            }
        }
        let separator = tr("、", ", ");
        let other = errors
            .modules
            .iter()
            .filter(|module| !errors.e2ee_modules.contains(module))
            .map(|module| module_name(module))
            .collect::<Vec<_>>()
            .join(separator);
        let blocked = errors
            .e2ee_modules
            .iter()
            .map(|module| module_name(module))
            .collect::<Vec<_>>()
            .join(separator);
        let mut parts = Vec::new();
        if !blocked.is_empty() {
            parts.push(match current_locale() {
                Locale::ZhCn => format!("云服务已开启端到端加密。请使用可信手机收到的验证码授权本次登录，继续同步{blocked}。"),
                Locale::EnUs => format!("End-to-end encryption is on. Enter the code sent to your trusted phone to sync {blocked}."),
            });
        }
        if !other.is_empty() {
            parts.push(match current_locale() {
                Locale::ZhCn => format!("{other}同步失败，可重试。"),
                Locale::EnUs => format!("Could not sync {other}. Try again."),
            });
        }
        if errors.retained_cache {
            parts.push(tr("已保留旧缓存。", "Cached data was kept.").to_owned());
        }
        let message = match current_locale() {
            Locale::ZhCn => parts.concat(),
            Locale::EnUs => parts.join(" "),
        };
        let toast = if blocked.is_empty() {
            message.clone()
        } else if other.is_empty() {
            tr("请验证可信设备以同步端到端加密内容", "Verify your trusted device to sync encrypted content.").into()
        } else {
            match current_locale() {
                Locale::ZhCn => format!("部分内容需要可信设备验证，另有{other}同步失败"),
                Locale::EnUs => format!("Some items need verification. Could not sync {other}."),
            }
        };
        Some(Self {
            message,
            can_retry: !other.is_empty(),
            needs_authorization: !blocked.is_empty(),
            toast,
        })
    }
}

impl CloudStore {
    pub(crate) fn new(
        runtime: Entity<RuntimeStore>,
        feedback: Entity<FeedbackBus>,
        cx: &mut Context<Self>,
    ) -> Self {
        let generation = runtime.read(cx).account_generation();
        cx.subscribe(&runtime, |this, _, domain, cx| {
            if *domain == Domain::Account { this.align_account(cx); }
        })
        .detach();
        let mut store = Self {
            snapshot: Default::default(),
            runtime,
            feedback,
            account_generation: generation,
            cache_baseline: None,
            syncing: false,
            auth: Default::default(),
            error: None,
        };
        store.load_cache(cx);
        store
    }

    /// 读盘期间若发生换号或本地写入，迟到的旧缓存不能覆盖新状态。
    fn load_cache(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.read(cx);
        let account = runtime.snapshot();
        let uid = account.account_user_id.clone();
        self.snapshot = Arc::new(CloudSnapshot {
            user_id: uid.clone(),
            ..Default::default()
        });
        self.cache_baseline = None;
        if !account.logged_in || uid.is_empty() {
            return;
        }
        let client = runtime.client();
        let session = client.cloud().session(&uid);
        let generation = self.account_generation;
        self.cache_baseline = Some(Arc::downgrade(&self.snapshot));
        cx.spawn(async move |this, cx| {
            let cached = cx
                .background_executor()
                .spawn(async move { client.cloud().load_snapshot(&uid) })
                .await;
            let _ = this.update(cx, |store, cx| {
                if store.account_generation != generation {
                    return;
                }
                let current = session.is_current();
                let pending = store.finish_cache_load(cached.filter(|_| current));
                if pending && current {
                    store.sync_all(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 仅在读盘期间尚未修改过快照时接纳缓存。即使没有缓存，也要唤起等待的首次同步。
    fn finish_cache_load(&mut self, cached: Option<CloudSnapshot>) -> bool {
        let Some(baseline) = self.cache_baseline.take() else {
            return false;
        };
        if let Some(cached) = cached.filter(|_| baseline.ptr_eq(&Arc::downgrade(&self.snapshot))) {
            self.snapshot = Arc::new(cached);
        }
        std::mem::take(&mut self.syncing)
    }

    pub(crate) fn snapshot(&self) -> Arc<CloudSnapshot> {
        self.snapshot.clone()
    }
    pub(crate) fn syncing(&self) -> bool {
        self.syncing
    }
    pub(crate) fn error(&self) -> Option<CloudSyncNotice> {
        self.error.clone()
    }
    pub(crate) fn account_generation(&self) -> u64 {
        self.account_generation
    }
    pub(crate) fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.auth = Default::default();
        self.error = None;
        cx.notify();
    }

    pub(crate) fn session(&self, cx: &App) -> CloudSession {
        let runtime = self.runtime.read(cx);
        let snapshot = runtime.snapshot();
        let uid = if snapshot.logged_in {
            &snapshot.account_user_id
        } else {
            ""
        };
        runtime
            .client()
            .cloud()
            .session(uid)
            .with_content_scope(self.snapshot.content_scope())
    }

    /// 详情、预览和写入也可能首先发现授权失效，不能等待下一次全量同步才撤去内容。
    pub(super) fn lock_content(&mut self, cx: &mut Context<Self>) {
        Arc::make_mut(&mut self.snapshot).lock_content();
        self.error = CloudSyncNotice::from_snapshot(&self.snapshot);
        self.persist_current(cx);
        cx.notify();
    }

    /// 登录完成与发起首次同步可以发生在同一轮 GPUI 更新中，不能等待观察回调才切换账号。
    fn align_account(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.read(cx);
        let generation = runtime.account_generation();
        if self.account_generation == generation {
            return;
        }
        self.account_generation = generation;
        self.auth = Default::default();
        self.load_cache(cx);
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
        // 未确认状态只保护失败的同步结果。任何后续本地变更都拥有新的落盘语义。
        Arc::make_mut(&mut self.snapshot)
            .sync_errors
            .content_unconfirmed = false;
        if persist {
            self.persist_current(cx);
        }
        cx.notify();
        result
    }

    fn persist_current(&self, cx: &Context<Self>) {
        self.session(cx).save_snapshot(self.snapshot.clone());
    }

    /// 仅持久化既有快照，不执行空写操作、克隆整份数据或重复发布更新。
    pub(crate) fn persist(&mut self, cx: &mut Context<Self>) {
        self.align_account(cx);
        self.persist_current(cx);
    }

    pub(crate) fn sync_all(&mut self, cx: &mut Context<Self>) {
        self.align_account(cx);
        if self.syncing || self.auth.busy {
            return;
        }
        if self.cache_baseline.is_some() {
            self.syncing = true;
            cx.notify();
            return;
        }
        self.auth = Default::default();
        let client = self.session(cx);
        if !client.is_current() {
            self.feedback.update(cx, |bus, cx| {
                bus.toast(tr("请先登录小米账号", "Please sign in to your Xiaomi Account").into(), cx)
            });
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
            let result = client.sync(previous).await;
            let _ = this.update(cx, |this, cx| {
                if this.account_generation != generation || !session.is_current() {
                    return;
                }
                this.syncing = false;
                if this.snapshot.content_scope() != baseline.content_scope() {
                    cx.notify();
                    return;
                }
                this.error = match result {
                    Ok(mut snapshot) => {
                        let scope = snapshot.content_scope();
                        if scope != CloudContentScope::Locked && scope == baseline.content_scope() {
                            preserve_local_changes(&baseline, &this.snapshot, &mut snapshot);
                        }
                        this.snapshot = Arc::new(snapshot);
                        session.save_snapshot_after_sync(this.snapshot.clone());
                        CloudSyncNotice::from_snapshot(&this.snapshot)
                    }
                    Err(err) => {
                        let message = match err {
                            AppError::PreconditionFailed(_) => err.to_string(),
                            _ => match current_locale() {
                                Locale::ZhCn => format!("云服务同步失败：{err}"),
                                Locale::EnUs => format!("Cloud sync failed: {err}"),
                            },
                        };
                        Some(CloudSyncNotice {
                            needs_authorization: false,
                            toast: message.clone(),
                            message,
                            can_retry: true,
                        })
                    }
                };
                let message = this.error.as_ref().map_or_else(
                    || tr("已同步小米云服务数据", "Xiaomi Cloud synced").into(),
                    |notice| notice.toast.clone(),
                );
                this.feedback.update(cx, |bus, cx| bus.toast(message, cx));
                cx.notify();
            });
        })
        .detach();
    }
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
    use crate::application_api::AppSnapshot;
    use crate::gpui_app::store::{test_support::TestBackend, ViewServices};
    use gpui::{AppContext, TestAppContext};

    fn encrypted_snapshot() -> CloudSnapshot {
        let mut snapshot = CloudSnapshot::default();
        snapshot.sync_errors.modules = ["待办", "笔记", "已删除笔记", "相册", "已删除相册"]
            .map(String::from)
            .to_vec();
        snapshot.sync_errors.e2ee_modules = snapshot.sync_errors.modules.clone();
        snapshot
    }

    #[gpui::test]
    fn first_sync_waits_for_local_transfer_history(cx: &mut TestAppContext) {
        let uid = "example-startup-user";
        let backend = TestBackend::with_cloud_account(uid);
        let owner = cx.new(|cx| {
            let initial = AppSnapshot {
                logged_in: true,
                account_user_id: uid.into(),
                ..Default::default()
            };
            ViewServices::with_snapshot(backend.client.clone(), initial, cx)
        });
        owner.update(cx, |services, cx| {
            services.sync_cloud_all(cx);
            services.sync_cloud_all(cx);
            services.cloud.update(cx, |store, _| {
                assert!(store.syncing());
                let mut cached = CloudSnapshot {
                    user_id: uid.into(),
                    ..Default::default()
                };
                cached.transfers.push(Default::default());
                assert!(store.finish_cache_load(Some(cached)));
                assert_eq!(store.snapshot.transfers.len(), 1);
                assert!(!store.syncing());
                assert!(!store.finish_cache_load(None));
            });
        });
    }

    #[gpui::test]
    fn local_cloud_mutation_releases_unconfirmed_cache_guard(cx: &mut TestAppContext) {
        let uid = "example-followup-cache-user";
        let backend = TestBackend::with_cloud_account(uid);
        let owner = cx.new(|cx| {
            let initial = AppSnapshot {
                logged_in: true,
                account_user_id: uid.into(),
                ..Default::default()
            };
            ViewServices::with_snapshot(backend.client.clone(), initial, cx)
        });
        owner.update(cx, |services, cx| {
            let mut stale = CloudSnapshot {
                user_id: uid.into(),
                ..Default::default()
            };
            stale.sync_errors.content_unconfirmed = true;
            stale.transfers.push(Default::default());
            services
                .cloud
                .update(cx, |store, _| store.snapshot = Arc::new(stale));

            services.update_cloud(cx, false, |snapshot| {
                snapshot.transfers.clear();
            });
            assert!(!services.cloud_snapshot(cx).sync_errors.content_unconfirmed);

            let session = services.cloud_session(cx);
            session.save_snapshot_with_order(services.cloud_snapshot(cx), 1, 1);
            let disk = backend.client.cloud().load_snapshot(uid).unwrap();
            assert!(disk.transfers.is_empty());
            assert!(!disk.sync_errors.content_unconfirmed);
        });
    }

    #[gpui::test]
    fn only_authorization_errors_clear_the_current_grant(cx: &mut TestAppContext) {
        let uid = "example-cloud-user";
        let backend = TestBackend::with_cloud_account(uid);
        let owner = cx.new(|cx| {
            let initial = AppSnapshot {
                logged_in: true,
                account_user_id: uid.into(),
                ..Default::default()
            };
            ViewServices::with_snapshot(backend.client.clone(), initial, cx)
        });
        owner.update(cx, |services, cx| {
            services.update_cloud(cx, false, |snapshot| {
                snapshot.e2ee_enabled = true;
                snapshot.authorization_id = Some(7);
                snapshot.medias.push(Default::default());
            });
            let session = services.cloud_session(cx);
            let edit = Err::<(), _>(AppError::PreconditionFailed("不支持编辑子笔记".into()));
            assert!(services.accept_cloud_result(&session, &edit, cx));
            let snapshot = services.cloud_snapshot(cx);
            assert_eq!(snapshot.content_scope(), CloudContentScope::Authorized(7));
            assert_eq!(snapshot.medias.len(), 1);
            let revoked = Err::<(), _>(AppError::CloudAuthorizationRequired("授权失效".into()));
            assert!(!services.accept_cloud_result(&session, &revoked, cx));
            let snapshot = services.cloud_snapshot(cx);
            assert_eq!(snapshot.content_scope(), CloudContentScope::Locked);
            assert!(snapshot.medias.is_empty());
        });
    }

    #[test]
    fn encrypted_modules_get_one_explanation_without_retry_or_empty_cache_claim() {
        let notice = CloudSyncNotice::from_snapshot(&encrypted_snapshot()).unwrap();
        assert!(!notice.can_retry);
        assert!(notice.toast.contains("端到端加密"));
        assert!(notice.needs_authorization);
        assert!(notice
            .message
            .contains("待办、笔记、已删除笔记、相册、已删除相册"));
        assert!(notice.message.contains("手机"));
        assert!(!notice.message.contains("缓存"));
        assert!(!notice.toast.contains("缓存"));
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn encryption_notice_wraps_and_can_be_dismissed_in_the_narrow_notes_list(
        cx: &mut TestAppContext,
    ) {
        check_encryption_notice_layout(cx);
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn english_verification_fits_the_narrow_notes_list(cx: &mut TestAppContext) {
        crate::i18n::with_test_locale(Locale::EnUs, || {
            let notice = CloudSyncNotice::from_snapshot(&encrypted_snapshot()).unwrap();
            assert!(notice.message.contains("trusted phone"));
            assert!(notice.message.contains("Tasks, Notes, Deleted notes, Gallery"));
            assert!(!notice.can_retry && notice.needs_authorization);
            check_encryption_notice_layout(cx);
        });
    }

    #[cfg(debug_assertions)]
    fn check_encryption_notice_layout(cx: &mut TestAppContext) {
        use crate::gpui_app::views::micloud::CloudNotesView;
        let backend = TestBackend::new();
        let (_page, cx) = cx.add_window_view(|_, cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            services.cloud.update(cx, |store, cx| {
                store.error = CloudSyncNotice::from_snapshot(&encrypted_snapshot());
                store.show_code_input(cx);
            });
            CloudNotesView::new(services, cx)
        });
        cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
        cx.run_until_parked();
        let list = cx.debug_bounds("editor-list").unwrap();
        let text = cx.debug_bounds("cloud-sync-message").unwrap();
        let close = cx.debug_bounds("cloud-sync-dismiss").unwrap();
        assert!(text.size.height > close.size.height);
        assert!(text.left() >= list.left() && text.right() <= list.right());
        assert!(text.bottom() <= close.top() && close.bottom() <= list.bottom());
        assert!(cx.debug_bounds("cloud-sync-retry").is_none());
        let send = cx.debug_bounds("cloud-auth-send").unwrap();
        let verify = cx.debug_bounds("cloud-auth-verify").unwrap();
        for button in [send, verify] {
            assert!(button.left() >= list.left() && button.right() <= list.right());
            assert!(button.top() >= text.bottom() && button.bottom() <= close.top());
        }
        cx.simulate_click(close.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("cloud-sync-message").is_none());
        assert!(cx.debug_bounds("cloud-auth-verify").is_none());
    }

    #[test]
    fn retry_and_cache_notice_follow_actual_failures_not_the_header_state() {
        let mut snapshot = CloudSnapshot::default();
        snapshot.e2ee_enabled = true;
        assert!(CloudSyncNotice::from_snapshot(&snapshot).is_none());
        snapshot.sync_errors.modules.push("笔记".into());
        let ordinary = CloudSyncNotice::from_snapshot(&snapshot).unwrap();
        assert!(ordinary.can_retry);
        assert!(!ordinary.message.contains("端到端加密"));
        assert!(!ordinary.message.contains("缓存"));

        snapshot.sync_errors.modules.push("相册".into());
        snapshot.sync_errors.e2ee_modules.push("相册".into());
        snapshot.sync_errors.retained_cache = true;
        let mixed = CloudSyncNotice::from_snapshot(&snapshot).unwrap();
        assert!(mixed.can_retry);
        assert!(mixed.needs_authorization);
        assert!(mixed.message.contains("继续同步相册"));
        assert!(mixed.message.contains("笔记同步失败"));
        assert!(mixed.toast.contains("笔记同步失败"));
        assert!(mixed.message.contains("已保留旧缓存"));
    }

    #[test]
    fn completed_mutation_is_not_lost_to_older_full_sync() {
        let baseline = CloudSnapshot::default();
        let mut current = baseline.clone();
        current
            .transfers
            .push(crate::application_api::CloudTransferTaskView {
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
            services.update_snapshot(Domain::Account, cx, |snapshot| {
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
