use super::{client::DiagnosticsApi, AppSnapshot, BleView, P2pView};
use crate::runtime::control_plane::snapshot::ServiceApiSnapshot;

impl DiagnosticsApi<'_> {
    /// 只格式化调用方持有的同一版状态，复制诊断信息时不发起新的硬件查询。
    pub(crate) fn summary(&self, snapshot: &AppSnapshot) -> String {
        format!(
            "version={} build={} platform={} service_running={}\n{}\n{}",
            snapshot.app_version,
            snapshot.build_id,
            std::env::consts::OS,
            snapshot.service_running,
            snapshot.ble.diagnostic_line(),
            snapshot.p2p.diagnostic_line(),
        )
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
}
