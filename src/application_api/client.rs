//! 启动入口注入共享的运行时。业务句柄只借用客户端，后台任务按需延长运行时的生命周期。

use super::{profile_cache::ProfileCache, AppError, AppResult};
use crate::runtime::Runtime;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct AppClient {
    pub(super) runtime: Arc<Runtime>,
    pub(super) profile: Arc<ProfileCache>,
    pub(super) cloud_write: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    pub(super) reads: Arc<[std::sync::atomic::AtomicUsize; super::events::Domain::ALL.len()]>,
    #[cfg(test)]
    pub(super) search_bodies: Arc<std::sync::atomic::AtomicUsize>,
}

macro_rules! domains {
    ($($domain:ident => $api:ident),+ $(,)?) => {
        $(
            pub(crate) struct $api<'a>(pub(super) &'a AppClient);
            impl AppClient {
                pub(crate) fn $domain(&self) -> $api<'_> { $api(self) }
            }
        )+
    };
}

domains! {
    account => AccountApi, device => DeviceApi, clipboard => ClipboardApi,
    transfer => TransferApi, mirror => MirrorApi, remote_file => RemoteFileApi,
    notification => NotificationApi, ring => RingApi, hotspot => HotspotApi,
    cloud => CloudApi, settings => SettingsApi,
    diagnostics => DiagnosticsApi, system => SystemApi,
}

impl AppClient {
    pub(crate) fn new(runtime: Arc<Runtime>) -> Self {
        Self {
            runtime,
            profile: Default::default(),
            cloud_write: Default::default(),
            #[cfg(test)]
            reads: Default::default(),
            #[cfg(test)]
            search_bodies: Default::default(),
        }
    }

    pub(super) fn active_runtime(&self) -> AppResult<&Arc<Runtime>> {
        if self.runtime.is_closed() {
            return Err(AppError::Cancelled);
        }
        Ok(&self.runtime)
    }

    /// GPUI 的执行器不保证进入 Tokio 上下文。文件、凭据库及同步协议命令在共享阻塞池中执行。
    pub(super) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Arc<Runtime>) -> AppResult<T> + Send + 'static,
    ) -> AppResult<T> {
        let client = self.clone();
        crate::host::async_rt::shared_runtime()
            .spawn_blocking(move || work(client.active_runtime()?))
            .await
            .map_err(|error| {
                tracing::error!(cancelled = error.is_cancelled(), "应用任务未正常返回");
                if error.is_cancelled() {
                    AppError::Cancelled
                } else {
                    AppError::Internal("worker_failed".into())
                }
            })?
    }
}
