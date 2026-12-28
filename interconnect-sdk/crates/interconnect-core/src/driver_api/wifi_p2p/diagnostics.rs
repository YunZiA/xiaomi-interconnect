//! 驱动实例的可诊断状态；不包含平台探测、硬件句柄或应用对象。

use super::{P2pAssociation, P2pCapabilities, P2pHostConfig, P2pHostedGroup, P2pJoinConfig};
use crate::driver_api::StopToken;
use crate::util::lock_policy::CacheMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// 本机可用的 P2P 接入后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P2pBackend {
    /// Linux：NetworkManager 的 `nmcli`。
    Nmcli,
    /// Windows：`wlanapi.dll` 的 profile + connect。
    WlanApi,
    /// macOS：基于 `CoreWLAN` 的临时热点关联与原网络恢复。
    CoreWlan,
}

impl P2pBackend {
    /// 返回供日志与诊断快照展示的后端小写标识符。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nmcli => "nmcli",
            Self::WlanApi => "wlanapi",
            Self::CoreWlan => "corewlan",
        }
    }
}

/// Wi-Fi Direct 运行时状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pStatus {
    /// 本平台或本机硬件不具备接入能力（无无线网卡 / 射频关闭 / 无 nmcli）。
    Unsupported { reason: String },
    /// 后端与无线接口可用；不等于已验证能加入某一手机的 GO 组。
    Ready {
        backend: P2pBackend,
        interface: String,
        interface_guid: String,
        capabilities: P2pCapabilities,
    },
    /// 探测过程本身失败（区别于“不支持”）。
    Failed { error: String },
}

impl P2pStatus {
    /// 快照里的 `state` 字段。
    pub fn state_str(&self) -> &'static str {
        match self {
            Self::Unsupported { .. } => "unsupported",
            Self::Ready { .. } => "ready",
            Self::Failed { .. } => "failed",
        }
    }

    /// 返回不可用或失败原因；`Ready` 状态时返回空串。
    pub fn reason(&self) -> &str {
        match self {
            Self::Unsupported { reason } => reason,
            Self::Ready { .. } => "",
            Self::Failed { error } => error,
        }
    }

    /// 当状态为 `Ready` 时返回可用后端类型，否则返回 `None`。
    pub fn backend(&self) -> Option<P2pBackend> {
        match self {
            Self::Ready { backend, .. } => Some(*backend),
            _ => None,
        }
    }

    /// 返回就绪接口的平台名称；非 `Ready` 状态时返回空串。
    pub fn interface(&self) -> &str {
        match self {
            Self::Ready { interface, .. } => interface,
            _ => "",
        }
    }

    /// 返回就绪接口的 GUID（Windows 适用）；Linux 或非 `Ready` 状态时返回空串。
    pub fn interface_guid(&self) -> &str {
        match self {
            Self::Ready { interface_guid, .. } => interface_guid,
            _ => "",
        }
    }
}

/// 一次 P2P 加入尝试的结果分类（日志与诊断页共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P2pJoinResult {
    Ok,
    /// 扫描窗口内没见过目标 SSID，且关联被拒。
    ScanMiss,
    /// 关联失败且 reason 指向口令/加密不匹配。
    AuthFailed,
    /// 关联阶段超时。
    ConnectTimeout,
    /// 关联成功但没等到 IPv4 地址（GO 没跑 DHCP）。
    NoDhcpLease,
    /// 其它失败或未分类。
    Aborted,
}

impl P2pJoinResult {
    /// 返回供日志与诊断输出的小写结果枚举名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::ScanMiss => "scan_miss",
            Self::AuthFailed => "auth_failed",
            Self::ConnectTimeout => "connect_timeout",
            Self::NoDhcpLease => "no_dhcp_lease",
            Self::Aborted => "aborted",
        }
    }
}

/// 带分类的加入失败，`join_group` 用它填诊断记录。
#[derive(Debug)]
pub struct P2pJoinError {
    pub result: P2pJoinResult,
    pub message: String,
}

impl P2pJoinError {
    /// 构造带失败分类和诊断描述的 P2P 加入错误。
    pub fn new(result: P2pJoinResult, message: impl Into<String>) -> Self {
        Self {
            result,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for P2pJoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for P2pJoinError {}

/// 最近一次加入尝试的记录（进程内，不落盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pJoinRecord {
    pub ssid: String,
    pub result: P2pJoinResult,
    pub elapsed_ms: u64,
    pub error: String,
    pub at_ms: u64,
}

/// 最近一次本地 Autonomous GO 建组尝试的记录（进程内，不落盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pHostRecord {
    pub interface: String,
    pub channel_or_freq: u32,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub error: String,
    pub at_ms: u64,
}

/// 各驱动实例分别持有诊断记录与探测缓存；物理网卡互斥由原生驱动管理。
pub struct P2pDiagnostics {
    status: CacheMutex<Option<(Instant, P2pStatus)>>,
    last_join: CacheMutex<Option<P2pJoinRecord>>,
    last_host: CacheMutex<Option<P2pHostRecord>>,
    join_attempts: AtomicU64,
    join_failures: AtomicU64,
    host_attempts: AtomicU64,
    host_failures: AtomicU64,
    primary_interruptions: AtomicU64,
}

impl Default for P2pDiagnostics {
    fn default() -> Self {
        Self {
            status: CacheMutex::new(None, "Wi-Fi Direct 能力探测缓存"),
            last_join: CacheMutex::new(None, "Wi-Fi Direct 最近加组记录"),
            last_host: CacheMutex::new(None, "Wi-Fi Direct 最近建组记录"),
            join_attempts: AtomicU64::new(0),
            join_failures: AtomicU64::new(0),
            host_attempts: AtomicU64::new(0),
            host_failures: AtomicU64::new(0),
            primary_interruptions: AtomicU64::new(0),
        }
    }
}

impl P2pDiagnostics {
    /// 查询 P2P 驱动状态；探测结果在实例内缓存 60 秒以防高频快照阻塞。
    pub fn status(&self, probe: impl FnOnce() -> P2pStatus) -> P2pStatus {
        let mut cache = self.status.lock();
        if let Some((at, status)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(60) {
                return status.clone();
            }
        }
        let status = probe();
        match &status {
            P2pStatus::Ready {
                backend, interface, ..
            } => debug!(
                backend = backend.as_str(),
                interface, "Wi-Fi Direct capability probe: ready"
            ),
            P2pStatus::Unsupported { reason } => {
                debug!(reason, "Wi-Fi Direct capability probe: unsupported")
            }
            P2pStatus::Failed { error } => warn!(error, "Wi-Fi Direct capability probe: failed"),
        }
        *cache = Some((Instant::now(), status.clone()));
        status
    }

    /// 主动失效能力探测缓存（网络切换、休眠唤醒或手动自检时调用）。
    pub fn invalidate_cache(&self) {
        *self.status.lock() = None;
    }

    /// 记录一次主网络意外中断事件。
    pub fn record_primary_interruption(&self) {
        self.primary_interruptions.fetch_add(1, Ordering::Relaxed);
    }

    /// 返回本驱动实例累计观测到的主网络中断次数。
    pub fn primary_interruptions(&self) -> u64 {
        self.primary_interruptions.load(Ordering::Relaxed)
    }

    /// 返回最近一次 `host_recorded` 记录；尚未尝试时返回 `None`。
    pub fn last_host(&self) -> Option<P2pHostRecord> {
        self.last_host.lock().clone()
    }

    /// 返回 `(累计建组尝试次数, 累计建组失败次数)`。
    pub fn host_stats(&self) -> (u64, u64) {
        (
            self.host_attempts.load(Ordering::Relaxed),
            self.host_failures.load(Ordering::Relaxed),
        )
    }

    /// 将取消判定与本地 Autonomous GO 建组结果一并记录；不保留明文口令。
    pub fn host_recorded(
        &self,
        cfg: &P2pHostConfig,
        stop: StopToken,
        host: impl FnOnce(&P2pHostConfig, &StopToken) -> anyhow::Result<P2pHostedGroup>,
    ) -> anyhow::Result<P2pHostedGroup> {
        let started = Instant::now();
        self.host_attempts.fetch_add(1, Ordering::Relaxed);
        let outcome = stop
            .check()
            .and_then(|_| host(cfg, &stop))
            .and_then(|hosted| {
                stop.check()?;
                Ok(hosted)
            });
        let record = match &outcome {
            Ok(hosted) => {
                info!(
                    local_ip = %hosted.local_addr,
                    channel_or_freq = hosted.channel_or_freq,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "Hosted local Wi-Fi Direct Autonomous GO"
                );
                P2pHostRecord {
                    interface: hosted.interface.0.clone(),
                    channel_or_freq: hosted.channel_or_freq,
                    ok: true,
                    elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    error: String::new(),
                    at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or_default(),
                }
            }
            Err(err) => {
                self.host_failures.fetch_add(1, Ordering::Relaxed);
                let mut message = format!("{err:#}");
                if !cfg.preferred_passphrase.is_empty() {
                    message = message.replace(&cfg.preferred_passphrase, "[redacted]");
                }
                warn!(error = %message, "Failed to host local Wi-Fi Direct Autonomous GO");
                P2pHostRecord {
                    interface: String::new(),
                    channel_or_freq: 0,
                    ok: false,
                    elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    error: message,
                    at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or_default(),
                }
            }
        };
        *self.last_host.lock() = Some(record);
        outcome
    }

    /// 返回最近一次 `join_recorded` 记录；尚未尝试时返回 `None`。
    pub fn last_join(&self) -> Option<P2pJoinRecord> {
        self.last_join.lock().clone()
    }

    /// 返回 `(累计尝试次数, 累计失败次数)`。
    pub fn join_stats(&self) -> (u64, u64) {
        (
            self.join_attempts.load(Ordering::Relaxed),
            self.join_failures.load(Ordering::Relaxed),
        )
    }

    /// 将取消判定与驱动结果一并记录；成功但代次已停止的关联须先释放守卫再返回。
    pub fn join_recorded(
        &self,
        cfg: &P2pJoinConfig,
        stop: StopToken,
        join: impl FnOnce(&P2pJoinConfig, &StopToken) -> anyhow::Result<P2pAssociation>,
    ) -> anyhow::Result<P2pAssociation> {
        let started = Instant::now();
        self.join_attempts.fetch_add(1, Ordering::Relaxed);
        let outcome = stop
            .check()
            .and_then(|_| join(cfg, &stop))
            .and_then(|association| {
                stop.check()?;
                Ok(association)
            });
        let (result, error) = match &outcome {
            Ok(_) => {
                info!(elapsed_ms = started.elapsed().as_millis() as u64, "已加入手机 Wi-Fi Direct 组");
                (P2pJoinResult::Ok, String::new())
            }
            Err(err) => {
                self.join_failures.fetch_add(1, Ordering::Relaxed);
                let result = err
                    .downcast_ref::<P2pJoinError>()
                    .map(|typed| typed.result)
                    .unwrap_or(P2pJoinResult::Aborted);
                let mut message = format!("{err:#}");
                // 最近一次诊断仅供进程内查询，日志不得包含网络参数和系统错误原文。
                if !cfg.pwd.is_empty() {
                    message = message.replace(&cfg.pwd, "[redacted]");
                }
                warn!(result = result.as_str(), "加入手机 Wi-Fi Direct 组失败");
                (result, message)
            }
        };
        let record = P2pJoinRecord {
            ssid: cfg.ssid.trim().to_string(),
            result,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            error,
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
        };
        *self.last_join.lock() = Some(record);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_associations_update_only_the_owning_drivers_diagnostics() {
        let first = P2pDiagnostics::default();
        let second = P2pDiagnostics::default();
        let stop = StopToken::default();
        stop.request_stop();
        let cfg = P2pJoinConfig {
            ssid: "DIRECT-fixture".into(),
            ..Default::default()
        };
        let outcome = first.join_recorded(&cfg, stop, |_, _| {
            panic!("stopped generation must not enter driver")
        });
        assert!(outcome.is_err());
        assert_eq!(first.join_stats(), (1, 1));
        assert_eq!(first.last_join().unwrap().result, P2pJoinResult::Aborted);
        assert_eq!(second.join_stats(), (0, 0));
        assert!(second.last_join().is_none());
    }

    #[test]
    fn diagnostics_tracks_cache_invalidation_host_stats_and_primary_interruptions() {
        let diag = P2pDiagnostics::default();
        let probes = AtomicU64::new(0);
        let probe = || {
            probes.fetch_add(1, Ordering::Relaxed);
            P2pStatus::Unsupported {
                reason: "fixture".into(),
            }
        };
        let _ = diag.status(probe);
        let _ = diag.status(probe);
        assert_eq!(probes.load(Ordering::Relaxed), 1);

        diag.invalidate_cache();
        let _ = diag.status(probe);
        assert_eq!(probes.load(Ordering::Relaxed), 2);

        assert_eq!(diag.primary_interruptions(), 0);
        diag.record_primary_interruption();
        diag.record_primary_interruption();
        assert_eq!(diag.primary_interruptions(), 2);

        let cfg = P2pHostConfig {
            preferred_passphrase: "fixture-secret-pass".into(),
            ..Default::default()
        };
        let err = diag.host_recorded(&cfg, StopToken::default(), |_, _| {
            anyhow::bail!("host failed with fixture-secret-pass")
        });
        assert!(err.is_err());
        assert_eq!(diag.host_stats(), (1, 1));
        let last = diag.last_host().unwrap();
        assert!(!last.ok);
        assert!(!last.error.contains("fixture-secret-pass"));
        assert!(last.error.contains("[redacted]"));
    }
}
