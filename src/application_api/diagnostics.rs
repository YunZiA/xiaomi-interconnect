//! 日志文件由同数据目录的各进程共享。文件操作只在阻塞池执行，界面不能指定待读取的文件。
use super::{
    client::{ClientBackend, DiagnosticsApi},
    AppError, AppResult, AppSnapshot, BleView, FirewallView, LogReport, LogSettings, P2pView,
};
use crate::host::logging;
use crate::runtime::control_plane::snapshot::ServiceApiSnapshot;
use std::path::{Path, PathBuf};

impl DiagnosticsApi<'_> {
    /// 只格式化调用方持有的同一版状态，复制诊断信息时不发起新的硬件查询。
    pub(crate) fn summary(&self, snapshot: &AppSnapshot) -> String {
        format!(
            "version={} build={} platform={} service_running={}\n{}\n{}\n{}",
            env!("CARGO_PKG_VERSION"),
            env!("CLIPBOARD_SYNC_BUILD_ID"),
            std::env::consts::OS,
            snapshot.service_running,
            self.ble_summary(&snapshot.ble),
            self.p2p_summary(&snapshot.p2p),
            self.firewall_summary(&snapshot.firewall),
        )
    }

    pub(crate) fn firewall_summary(&self, firewall: &FirewallView) -> String {
        firewall.diagnostic_line()
    }

    pub(crate) fn ble_summary(&self, ble: &BleView) -> String {
        let mut safe = ble.clone();
        safe.observed.clear();
        safe.adapter = None;
        safe.adapter_address.clear();
        safe.reason.clear();
        if !matches!(
            safe.state.as_str(),
            "unsupported" | "not_started" | "running" | "failed"
        ) {
            safe.state = "unknown".into();
        }
        safe.diagnostic_line()
    }

    pub(crate) fn p2p_summary(&self, p2p: &P2pView) -> String {
        let mut safe = p2p.clone();
        safe.interface.clear();
        safe.wifi_mac.clear();
        safe.reason.clear();
        if !matches!(safe.state.as_str(), "unsupported" | "ready" | "failed") {
            safe.state = "unknown".into();
        }
        if !matches!(safe.backend.as_str(), "wlanapi" | "nmcli" | "corewlan") {
            safe.backend.clear();
        }
        if !matches!(safe.preference.as_str(), "auto" | "always" | "never") {
            safe.preference.clear();
        }
        if let Some(join) = &mut safe.last_join {
            join.ssid.clear();
            join.error.clear();
            if !matches!(
                join.result.as_str(),
                "ok" | "scan_miss"
                    | "auth_failed"
                    | "connect_timeout"
                    | "no_dhcp_lease"
                    | "aborted"
            ) {
                join.result = "unknown".into();
            }
        }
        safe.diagnostic_line()
    }

    async fn local<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Path) -> std::io::Result<T> + Send + 'static,
    ) -> AppResult<T> {
        let dir = match &self.0.backend {
            ClientBackend::InProcess(rt) => rt.config.data_dir.clone(),
            ClientBackend::Ipc(ipc) => ipc.data_dir().to_owned(),
        };
        crate::host::async_rt::shared_runtime()
            .spawn_blocking(move || work(&dir))
            .await
            .map_err(|_| AppError::Internal("log_worker".into()))?
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::PermissionDenied => AppError::PermissionDenied,
                std::io::ErrorKind::AlreadyExists => AppError::FileAlreadyExists,
                _ => AppError::Internal("log_io".into()),
            })
    }

    /// 仅当日志、轮转文件或配置发生变化时返回新内容。首次进入传入空版本。
    pub(crate) async fn logs(&self, previous: Option<u64>) -> AppResult<Option<LogReport>> {
        self.local(move |dir| logging::recent(dir, previous)).await
    }

    pub(crate) async fn set_logging(&self, settings: LogSettings) -> AppResult<()> {
        self.local(move |dir| settings.save(dir)).await
    }

    pub(crate) async fn clear_logs(&self) -> AppResult<()> {
        self.local(logging::clear).await
    }

    /// 只传递当前快照的安全投影，不把完整业务快照交给打包器。
    pub(crate) async fn export_logs(
        &self,
        snapshot: &AppSnapshot,
        destination: PathBuf,
    ) -> AppResult<PathBuf> {
        let environment = Environment {
            captured_ms: crate::host::clock::unix_ms(),
            platform: std::env::consts::OS,
            architecture: std::env::consts::ARCH,
            debug: cfg!(debug_assertions),
            diagnostic: self.summary(snapshot),
            connected: snapshot.connected_device_count,
            transport_ready: snapshot.transport_ready,
            pending: snapshot.pending_event_count,
            service_starts: snapshot.service_start_count,
        };
        self.local(move |dir| logging::export(dir, &destination, &environment))
            .await
    }

    pub(super) fn sample(&self) -> ServiceApiSnapshot {
        self.0
            .runtime()
            .expect("diagnostics::sample 仅可在进程内模式调用")
            .service_api_snapshot_typed()
    }

    /// 设备列表与无线电诊断来自同一轮采样，避免重复遍历发现和认证缓存。
    pub(super) fn radios(&self, service: &ServiceApiSnapshot) -> (BleView, P2pView) {
        (
            BleView::from_typed_snapshot(service),
            P2pView::from_typed_snapshot(&service.p2p),
        )
    }

    /// 将当前轮采样的防火墙入站状态投影为应用层视图。
    pub(super) fn firewall(&self, service: &ServiceApiSnapshot) -> FirewallView {
        FirewallView::from_profile(service.firewall.clone())
    }
}

#[derive(serde::Serialize)]
struct Environment {
    captured_ms: u64,
    platform: &'static str,
    architecture: &'static str,
    debug: bool,
    diagnostic: String,
    connected: usize,
    transport_ready: bool,
    pending: u64,
    service_starts: u64,
}
