//! 工作台与页面只持有共享 Store 的 Entity 句柄，通过明确的读写接口访问模型。

mod cloud_store;
mod domain_store;
mod feedback;
mod history;
mod runtime_store;

pub(crate) use cloud_store::CloudStore;
pub(crate) use domain_store::SnapshotCommand;
pub(crate) use feedback::{ConfirmGuard, Confirmable, FeedbackBus, Recovery};
pub(crate) use runtime_store::RuntimeStore;

use crate::application_api::{events::Domain, AppClient, AppSnapshot, CloudSession, CloudSnapshot};
use gpui::{App, AppContext, ClipboardItem, Context, Entity};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct ViewServices {
    pub(crate) runtime: Entity<RuntimeStore>,
    pub(crate) cloud: Entity<CloudStore>,
    pub(crate) feedback: Entity<FeedbackBus>,
    pub(crate) client: AppClient,
}

impl ViewServices {
    pub(crate) fn new<T: 'static>(client: AppClient, cx: &mut Context<T>) -> Self {
        // 登录状态决定首窗尺寸和是否访问密钥环。首帧只取内存中的身份，其余业务由订阅者首读。
        let subscriptions = Domain::ALL.map(|domain| (domain, client.subscribe(domain)));
        let mut initial = AppSnapshot::default();
        crate::application_api::Update::from(client.account().snapshot()).apply(&mut initial);
        let services = Self::with_snapshot(client, initial, cx);
        services.runtime.update(cx, |store, cx| {
            for (domain, subscription) in subscriptions {
                store.observe(domain, subscription, cx);
            }
            // 首帧已有 Account 快照，优先刷新 Device 以加快主屏可用，再依次安排其余域刷新。
            store.refresh(Domain::Device);
            for domain in Domain::ALL {
                if domain != Domain::Device {
                    store.refresh(domain);
                }
            }
        });
        services
    }

    pub(crate) fn with_snapshot<T: 'static>(
        client: AppClient,
        initial: AppSnapshot,
        cx: &mut Context<T>,
    ) -> Self {
        let feedback = cx.new(|_| FeedbackBus::default());
        let runtime = cx.new(|_| RuntimeStore::new(client.clone(), initial, feedback.clone()));
        let cloud = cx.new(|cx| CloudStore::new(runtime.clone(), feedback.clone(), cx));
        Self {
            runtime,
            cloud,
            feedback,
            client,
        }
    }

    /// 读取不可变快照的共享引用，不复制整份列表，也不会在绘制过程中持有 App 的借用。
    pub(crate) fn snapshot(&self, cx: &App) -> Arc<AppSnapshot> {
        self.runtime.read(cx).snapshot()
    }
    pub(crate) fn cloud_snapshot(&self, cx: &App) -> Arc<CloudSnapshot> {
        self.cloud.read(cx).snapshot()
    }
    pub(crate) fn cloud_syncing(&self, cx: &App) -> bool {
        self.cloud.read(cx).syncing()
    }
    pub(crate) fn cloud_error(&self, cx: &App) -> Option<cloud_store::CloudSyncNotice> {
        self.cloud.read(cx).error()
    }
    pub(crate) fn cloud_session(&self, cx: &App) -> CloudSession {
        self.cloud.read(cx).session(cx)
    }

    /// 迟到结果不能覆盖新授权。只有明确的授权错误才撤下内容，编辑限制由原操作展示。
    pub(crate) fn accept_cloud_result<T: 'static, R>(
        &self,
        session: &CloudSession,
        result: &crate::application_api::AppResult<R>,
        cx: &mut Context<T>,
    ) -> bool {
        use crate::application_api::{AppError, CloudContentScope};
        if !session.is_current()
            || session.content_scope == CloudContentScope::Locked
            || session.content_scope != self.cloud_snapshot(cx).content_scope()
        {
            return false;
        }
        if matches!(result, Err(AppError::CloudAuthorizationRequired(_))) {
            self.cloud.update(cx, |store, cx| store.lock_content(cx));
            return false;
        }
        true
    }
    pub(crate) fn begin_snapshot_command<T: 'static>(
        &self,
        domain: Domain,
        cx: &mut Context<T>,
    ) -> SnapshotCommand {
        self.runtime
            .update(cx, |store, _| store.begin_command(domain))
    }
    pub(crate) fn align_account<T: 'static>(&self, cx: &mut Context<T>) {
        self.runtime.update(cx, |store, cx| store.align_account(cx));
    }
    pub(crate) fn update_snapshot<T: 'static, R>(
        &self,
        domain: Domain,
        cx: &mut Context<T>,
        update: impl FnOnce(&mut AppSnapshot) -> R,
    ) -> R {
        self.runtime
            .update(cx, |store, cx| store.mutate(domain, update, cx))
    }
    pub(crate) fn update_cloud<T: 'static, R>(
        &self,
        cx: &mut Context<T>,
        persist: bool,
        update: impl FnOnce(&mut CloudSnapshot) -> R,
    ) -> R {
        self.cloud
            .update(cx, |store, cx| store.mutate(update, persist, cx))
    }
    pub(crate) fn persist_cloud<T: 'static>(&self, cx: &mut Context<T>) {
        self.cloud.update(cx, |store, cx| store.persist(cx));
    }
    pub(crate) fn sync_cloud_all<T: 'static>(&self, cx: &mut Context<T>) {
        self.cloud.update(cx, |store, cx| store.sync_all(cx));
    }
    pub(crate) fn refresh_now<T: 'static>(&self, domain: Domain, cx: &mut Context<T>) {
        self.runtime.read(cx).refresh(domain);
    }
    pub(crate) fn show_toast<T: 'static>(&self, msg: impl Into<String>, cx: &mut Context<T>) {
        self.feedback
            .update(cx, |bus, cx| bus.toast(msg.into(), cx));
    }
    pub(crate) fn report_error<T: 'static>(
        &self,
        action: &str,
        error: crate::application_api::AppError,
        cx: &mut Context<T>,
    ) {
        use crate::application_api::AppError;
        match error {
            AppError::Cancelled => {}
            AppError::NotLoggedIn => {
                self.align_account(cx);
                self.feedback.update(cx, |_, cx| cx.emit(Recovery::Login));
                self.show_toast(error.to_string(), cx);
            }
            AppError::ServiceDisabled => {
                self.refresh_now(Domain::Settings, cx);
                self.feedback
                    .update(cx, |_, cx| cx.emit(Recovery::InterconnectSettings));
                self.show_toast(error.to_string(), cx);
            }
            AppError::DeviceOffline => {
                self.refresh_now(Domain::Device, cx);
                self.show_toast(error.to_string(), cx);
            }
            _ => self.show_toast(
                match crate::i18n::current_locale() {
                    crate::i18n::Locale::ZhCn => format!("{action}失败：{error}"),
                    crate::i18n::Locale::EnUs => format!("{action} failed: {error}"),
                },
                cx,
            ),
        }
    }
    pub(crate) fn set_busy_message<T: 'static>(
        &self,
        message: Option<String>,
        cx: &mut Context<T>,
    ) {
        let owner = cx.entity_id();
        self.feedback
            .update(cx, |bus, cx| bus.set_busy(owner, message, cx));
    }
    pub(crate) fn busy_message<T: 'static>(&self, cx: &Context<T>) -> Option<String> {
        self.feedback.read(cx).busy_for(cx.entity_id())
    }
    pub(crate) fn copy_text_with_toast<T: 'static>(
        &self,
        text: impl Into<String>,
        message: impl Into<String>,
        cx: &mut Context<T>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
        self.show_toast(message, cx);
    }

    pub(crate) fn observe_domains<T: 'static>(
        &self,
        domains: &'static [Domain],
        cx: &mut Context<T>,
    ) {
        cx.subscribe(&self.runtime, move |_, _, domain, cx| {
            if domains.contains(domain) {
                cx.notify();
            }
        })
        .detach();
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) use crate::application_api::test_support::TestBackend;
}
