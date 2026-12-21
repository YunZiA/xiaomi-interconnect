//! 工作台与页面只持有共享 Store 的 Entity 句柄，通过明确的读写接口访问模型。

mod cloud_store;
mod feedback;
mod runtime_store;

pub(crate) use cloud_store::CloudStore;
pub(crate) use feedback::{ConfirmGuard, Confirmable, FeedbackBus};
pub(crate) use runtime_store::{RuntimeStore, SnapshotCommand};

use crate::gpui_app::backend::{AppSnapshot, CloudSnapshot, DaemonClient};
use gpui::{App, AppContext, ClipboardItem, Context, Entity};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct ViewServices {
    pub(crate) runtime: Entity<RuntimeStore>,
    pub(crate) cloud: Entity<CloudStore>,
    pub(crate) feedback: Entity<FeedbackBus>,
    pub(crate) client: DaemonClient,
}

impl ViewServices {
    pub(crate) fn new<T: 'static>(client: DaemonClient, cx: &mut Context<T>) -> Self {
        let initial = client.fetch_snapshot();
        let services = Self::with_snapshot(client, initial, cx);
        services
            .runtime
            .update(cx, |store, cx| store.start_observing(cx));
        services
    }

    pub(crate) fn with_snapshot<T: 'static>(
        client: DaemonClient,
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
    pub(crate) fn cloud_error(&self, cx: &App) -> Option<String> {
        self.cloud.read(cx).error()
    }
    pub(crate) fn cloud_session(&self, cx: &App) -> DaemonClient {
        self.cloud.read(cx).session(cx)
    }
    pub(crate) fn begin_snapshot_command<T: 'static>(&self, cx: &mut Context<T>) -> SnapshotCommand {
        self.runtime.update(cx, |store, _| store.begin_command())
    }
    pub(crate) fn replace_snapshot<T: 'static>(&self, command: &SnapshotCommand, snap: AppSnapshot, cx: &mut Context<T>) {
        self.runtime.update(cx, |store, cx| store.finish_command(command, snap, cx));
    }
    pub(crate) fn update_snapshot<T: 'static, R>(
        &self,
        cx: &mut Context<T>,
        update: impl FnOnce(&mut AppSnapshot) -> R,
    ) -> R {
        self.runtime
            .update(cx, |store, cx| store.mutate(update, cx))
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
    pub(crate) fn refresh_now<T: 'static>(&self, cx: &mut Context<T>) {
        self.runtime.update(cx, |store, cx| store.refresh(cx));
    }
    pub(crate) fn show_toast<T: 'static>(&self, msg: impl Into<String>, cx: &mut Context<T>) {
        self.feedback
            .update(cx, |bus, cx| bus.toast(msg.into(), cx));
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

    pub(crate) fn observe_runtime<T: 'static>(&self, cx: &mut Context<T>) {
        cx.observe(&self.runtime, |_, _, cx| cx.notify()).detach();
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// 使用独立临时数据目录，不发布进程 Runtime、不启动服务或访问登录凭据。
    pub(crate) struct TestBackend {
        pub(crate) client: DaemonClient,
        directory: std::path::PathBuf,
    }

    impl TestBackend {
        pub(crate) fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("gpui-store-test-{}", uuid::Uuid::new_v4()));
            let runtime = crate::runtime::Runtime::open(&directory).expect("打开测试 Runtime");
            Self {
                client: DaemonClient::new(runtime),
                directory,
            }
        }
    }

    impl Drop for TestBackend {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
}
