//! Wi-Fi Direct 会话期 RAII 守卫、后台主网保护看门狗与异常熔断登记。

use crate::domain::peer::ShortDeviceId;
use crate::driver_api::wifi_p2p::{
    NetworkAnomaly, P2pAction, P2pJoinGuard, WifiBand, WifiDirectMode, WifiInterfaceInfo,
    WifiP2pDriver,
};
use crate::driver_api::StopToken;
use crate::transport::p2p::{
    CompatibilityHistoryStore, NetworkProtectionGuard, ProtectionVerdict, TransferRateCoordinator,
};
use crate::util::lock_policy::{CacheMutex, LatchMutex};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::info;

/// 绑定在长生命周期出站 `P2pDataChannel` 上的后台主网保护巡检守卫。
///
/// 在大文件持续发送/接收期间定期比对主网络快照并复核 `LanOnly` 许可；
/// 一旦触发 `AbortAndRecover`，立即登记 `Unstable`（若适用）并通过会话子 `StopToken` 中断数据流。
/// `Drop` 时断开通道立即唤醒巡检线程退出，零阻塞等待。
pub(crate) struct P2pProtectionWatchdog {
    shutdown_tx: Option<std::sync::mpsc::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl P2pProtectionWatchdog {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn(
        driver: Arc<dyn WifiP2pDriver>,
        host: Option<Arc<dyn crate::host_api::HostAdapter>>,
        history: Arc<CacheMutex<CompatibilityHistoryStore>>,
        primary_interruptions: Arc<AtomicU64>,
        rate_coordinator: Arc<TransferRateCoordinator>,
        mut guard: NetworkProtectionGuard,
        action: P2pAction,
        session_stop: StopToken,
        interval: Duration,
    ) -> Self {
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("xiaomi-p2p-watchdog".into())
            .spawn(move || {
                let mut user_switched_logged = false;
                loop {
                    match shutdown_rx.recv_timeout(interval) {
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if session_stop.is_stopped() {
                                break;
                            }
                            if host
                                .as_ref()
                                .is_some_and(|h| h.wifi_direct_mode() == WifiDirectMode::LanOnly)
                            {
                                guard.revoke_permission();
                            }
                            let current = driver.snapshot_primary_network();
                            match guard.evaluate(current.as_ref(), Instant::now()) {
                                ProtectionVerdict::Healthy => {}
                                ProtectionVerdict::ThrottleTransfer { factor_pct } => {
                                    rate_coordinator.notify_primary_quality_degraded(factor_pct);
                                }
                                ProtectionVerdict::RespectUserWifiSwitch { .. } => {
                                    if !user_switched_logged {
                                        user_switched_logged = true;
                                        info!("后台主网巡检观测到用户手动切换 Wi-Fi，尊重用户换网并不抢回旧网");
                                    }
                                }
                                ProtectionVerdict::AbortAndRecover {
                                    anomaly,
                                    mark_unstable,
                                    ..
                                } => {
                                    tracing::warn!(
                                        ?action,
                                        ?anomaly,
                                        mark_unstable,
                                        "后台主网保护巡检触发止损，立即中止活跃 P2P 数据会话"
                                    );
                                    if mark_unstable {
                                        record_unstable_inner(
                                            driver.as_ref(),
                                            host.as_deref(),
                                            &history,
                                            &primary_interruptions,
                                            action,
                                            anomaly,
                                        );
                                    }
                                    session_stop.signal_stop();
                                    break;
                                }
                            }
                        }
                    }
                }
            })
            .ok();
        Self {
            shutdown_tx: Some(shutdown_tx),
            worker,
        }
    }
}

impl Drop for P2pProtectionWatchdog {
    fn drop(&mut self) {
        drop(self.shutdown_tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn record_unstable_inner(
    driver: &dyn WifiP2pDriver,
    host: Option<&dyn crate::host_api::HostAdapter>,
    history: &CacheMutex<CompatibilityHistoryStore>,
    primary_interruptions: &AtomicU64,
    action: P2pAction,
    anomaly: NetworkAnomaly,
) {
    let primary_interrupted = matches!(
        anomaly,
        NetworkAnomaly::PrimaryWifiDisconnected
            | NetworkAnomaly::DefaultRouteHijacked
            | NetworkAnomaly::PrimaryIpv4Lost
    );
    if primary_interrupted {
        primary_interruptions.fetch_add(1, Ordering::Relaxed);
    }
    if !anomaly.marks_adapter_unstable() {
        return;
    }
    let caps = driver.concurrency_capabilities();
    if caps.adapter_fingerprint.is_empty() {
        return;
    }
    let band = driver
        .local_wifi_info()
        .and_then(|info| WifiBand::from_frequency_mhz(info.frequency_mhz))
        .or_else(|| {
            driver
                .snapshot_primary_network()
                .and_then(|snap| snap.frequency_mhz)
                .and_then(WifiBand::from_frequency_mhz)
        });
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let records = {
        let mut store = history.lock();
        store.record_unstable(&caps, action, band, primary_interrupted, now_ms);
        store.records()
    };
    if let Some(host) = host {
        host.save_wifi_compatibility_records(&records);
    }
}

/// 同对端互传与投屏共享物理直连的引用计数租约守卫；全部业务释放后自动回收记录。
pub struct SharedPeerLinkGuard {
    peer: ShortDeviceId,
    leases: Arc<LatchMutex<HashMap<ShortDeviceId, (SocketAddr, usize)>>>,
}

impl SharedPeerLinkGuard {
    pub(super) fn new(
        peer: ShortDeviceId,
        leases: Arc<LatchMutex<HashMap<ShortDeviceId, (SocketAddr, usize)>>>,
    ) -> Self {
        Self { peer, leases }
    }
}

impl Drop for SharedPeerLinkGuard {
    fn drop(&mut self) {
        self.leases.with(|map| {
            if let Some((_, count)) = map.get_mut(&self.peer) {
                if *count <= 1 {
                    map.remove(&self.peer);
                } else {
                    *count -= 1;
                }
            }
        });
    }
}

/// 标记当前正在执行 P2P 入组或控制/数据端口握手，用于暂缓后台并发 WLAN 抢连。
pub(crate) struct P2pHandshakeGuard(Arc<AtomicUsize>);

impl P2pHandshakeGuard {
    pub(super) fn new(counter: Arc<AtomicUsize>) -> Self {
        Self(counter)
    }
}

impl Drop for P2pHandshakeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 包装原生入组守卫，准确维护本实例当前活跃的临时 P2P 关联计数、动作状态及 MCC 限速复位。
pub(super) struct TrackedP2pJoinGuard {
    inner: Option<Box<dyn P2pJoinGuard>>,
    active: Arc<AtomicUsize>,
    active_action: Arc<LatchMutex<Option<P2pAction>>>,
    rate_coordinator: Arc<TransferRateCoordinator>,
}

impl TrackedP2pJoinGuard {
    pub(super) fn new(
        guard: Box<dyn P2pJoinGuard>,
        active: Arc<AtomicUsize>,
        active_action: Arc<LatchMutex<Option<P2pAction>>>,
        rate_coordinator: Arc<TransferRateCoordinator>,
    ) -> Self {
        Self {
            inner: Some(guard),
            active,
            active_action,
            rate_coordinator,
        }
    }
}

impl P2pJoinGuard for TrackedP2pJoinGuard {
    fn associated_wifi_info(&self, include_frequency: bool) -> Option<WifiInterfaceInfo> {
        self.inner.as_ref()?.associated_wifi_info(include_frequency)
    }
}

impl Drop for TrackedP2pJoinGuard {
    fn drop(&mut self) {
        drop(self.inner.take());
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.active_action.with(|slot| *slot = None);
            self.rate_coordinator.reset_p2p_session_state();
        }
    }
}
