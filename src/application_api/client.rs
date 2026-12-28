//! 启动入口注入共享的运行时或本地 IPC 客户端。业务句柄只借用客户端，后台任务按需延长后端生命周期。

use super::{profile_cache::ProfileCache, AppError, AppResult};
use crate::runtime::Runtime;
use std::sync::Arc;

/// 应用客户端的底层传输后端。
#[derive(Clone)]
pub(super) enum ClientBackend {
    /// 单测或进程内模式：直接持有 Runtime（所有现有 GPUI 视图测试零改动）。
    InProcess(Arc<Runtime>),
    /// `--ui` / `--mishare-confirm` 子进程模式：经本地 IPC 连接常驻后台。
    Ipc(Arc<crate::ipc::IpcClient>),
}

#[derive(Clone)]
pub(crate) struct AppClient {
    pub(super) backend: ClientBackend,
    pub(super) profile: Arc<ProfileCache>,
    pub(super) cloud_write: Arc<std::sync::atomic::AtomicU64>,
    /// 进程内客户端持有的单调云快照写入会话代次；IPC 客户端固定为 `0`（由服务端按连接分配）。
    pub(super) cloud_writer_epoch: u64,
    #[cfg(test)]
    pub(super) reads: Arc<[std::sync::atomic::AtomicUsize; super::events::Domain::ALL.len()]>,
    #[cfg(test)]
    pub(super) search_bodies: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pub(super) qr_test_driver:
        Arc<crate::host::lock_policy::LatchMutex<Option<Arc<dyn super::account::QrLoginTestDriver>>>>,
    #[cfg(test)]
    pub(super) saved_credentials_loads: Arc<std::sync::atomic::AtomicUsize>,
    /// 界面测试用它记录查询目标，避免真实阻塞线程唤醒 GPUI 的确定性调度器。
    #[cfg(test)]
    pub(super) recent_app_queries: Option<Arc<std::sync::Mutex<Vec<String>>>>,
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
    diagnostics => DiagnosticsApi, system => SystemApi, updater => UpdaterApi,
}

impl AppClient {
    pub(crate) fn new(runtime: Arc<Runtime>) -> Self {
        let cloud_writer_epoch = runtime.allocate_cloud_writer_epoch();
        Self {
            backend: ClientBackend::InProcess(runtime),
            profile: Default::default(),
            cloud_write: Default::default(),
            cloud_writer_epoch,
            #[cfg(test)]
            reads: Default::default(),
            #[cfg(test)]
            search_bodies: Default::default(),
            #[cfg(test)]
            qr_test_driver: Default::default(),
            #[cfg(test)]
            saved_credentials_loads: Default::default(),
            #[cfg(test)]
            recent_app_queries: None,
        }
    }

    /// 以本地 IPC 守护进程连接作为后端构造客户端。
    pub(crate) fn from_ipc(ipc: Arc<crate::ipc::IpcClient>) -> Self {
        Self {
            backend: ClientBackend::Ipc(ipc),
            profile: Default::default(),
            cloud_write: Default::default(),
            cloud_writer_epoch: 0,
            #[cfg(test)]
            reads: Default::default(),
            #[cfg(test)]
            search_bodies: Default::default(),
            #[cfg(test)]
            qr_test_driver: Default::default(),
            #[cfg(test)]
            saved_credentials_loads: Default::default(),
            #[cfg(test)]
            recent_app_queries: None,
        }
    }

    /// 供守护进程 IPC 服务端为每个新连接分配独立的云快照写入会话代次。
    pub(crate) fn allocate_cloud_writer_epoch(&self) -> u64 {
        self.runtime()
            .map(|rt| rt.allocate_cloud_writer_epoch())
            .unwrap_or(0)
    }

    /// 返回 IPC 后端客户端句柄；进程内模式返回 `None`。
    pub(crate) fn ipc_client(&self) -> Option<&Arc<crate::ipc::IpcClient>> {
        match &self.backend {
            ClientBackend::Ipc(ipc) => Some(ipc),
            ClientBackend::InProcess(_) => None,
        }
    }

    /// 返回进程内运行时句柄；IPC 模式返回 `None`。
    pub(super) fn runtime(&self) -> Option<&Arc<Runtime>> {
        match &self.backend {
            ClientBackend::InProcess(runtime) => Some(runtime),
            ClientBackend::Ipc(_) => None,
        }
    }

    #[cfg(test)]
    pub(super) fn test_runtime(&self) -> &Arc<Runtime> {
        self.runtime()
            .expect("test_runtime 仅可在进程内测试客户端上调用")
    }

    pub(super) fn unexpected_ipc_response() -> AppError {
        AppError::Internal("ipc_protocol_mismatch".into())
    }

    pub(super) fn active_runtime(&self) -> AppResult<&Arc<Runtime>> {
        let Some(runtime) = self.runtime() else {
            return Err(AppError::Cancelled);
        };
        if runtime.is_closed() {
            return Err(AppError::Cancelled);
        }
        Ok(runtime)
    }

    /// GPUI 的执行器不保证进入 Tokio 上下文。文件、凭据库及同步协议命令在共享阻塞池中执行。
    pub(super) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Arc<Runtime>) -> AppResult<T> + Send + 'static,
    ) -> AppResult<T> {
        // 已关闭的后端直接返回取消，避免唤醒阻塞池。任务出队时仍需复查排队期间的关闭。
        self.active_runtime()?;
        let client = self.clone();
        crate::host::async_rt::shared_runtime()
            .spawn_blocking(crate::host::logging::Trace::inherit(move || work(client.active_runtime()?)))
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

    /// 外部慢交互（系统密钥链、无线自检、SMB/远程文件、云端认证）经由子系统有界信号量隔离执行，
    /// 避免阻塞突发池饥饿本地状态读写。
    pub(super) async fn run_slow<T: Send + 'static>(
        &self,
        subsystem: crate::host::slow_io::SlowSubsystem,
        work: impl FnOnce(&Arc<Runtime>) -> AppResult<T> + Send + 'static,
    ) -> AppResult<T> {
        self.active_runtime()?;
        let client = self.clone();
        crate::host::slow_io::run_slow_external(subsystem, move || work(client.active_runtime()?))
            .await
            .map_err(|error| {
                tracing::error!(
                    ?subsystem,
                    cancelled = error.is_cancelled(),
                    "外部慢交互应用任务未正常返回"
                );
                if error.is_cancelled() {
                    AppError::Cancelled
                } else {
                    AppError::Internal("worker_failed".into())
                }
            })?
    }
}
