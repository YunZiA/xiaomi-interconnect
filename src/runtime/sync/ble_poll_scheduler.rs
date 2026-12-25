//! 维护 BLE 最新剪贴板回退拉取的待办、节流和中断重排。

use interconnect_core::driver_api::BleEndpoint;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 链路健康（已有 WLAN 会话）时的周期兜底拉取间隔。
pub(super) const PERIODIC_PULL_INTERVAL_HEALTHY: Duration = Duration::from_secs(45);
/// 支持 BLE 5.0 扩展广播但尚无 WLAN 会话（手机刚入网/端点待确认）时的周期兜底拉取间隔。
/// 取 30 s：扩展广播已负责秒级送达，30 s 仅作兜底与入网探测，为射频时分与手机侧功耗留余量。
pub(super) const PERIODIC_PULL_INTERVAL_DEGRADED: Duration = Duration::from_secs(30);
/// 本机不支持 BLE 5.0 扩展广播（如 macOS CoreBluetooth）且目标设备无 WLAN 会话时的纯蓝牙拉取间隔。
/// 此时 GATT `RequestThumbnailInfo` 是唯一的手机→电脑剪贴板通道；单次轻量拉取实测约 1.5 s，
/// 6 s 间隔兼顾约 3–4 s 的同步延迟与约 25% 的连接占空比，并在连续失败时自动退避。
pub(super) const PERIODIC_PULL_INTERVAL_BLE_ONLY: Duration = Duration::from_secs(6);

/// 按链路状态、本机 BLE 扩展广播能力及连续失败次数计算周期拉取间隔。
#[cfg(test)]
pub(super) fn resolve_periodic_pull_interval(
    has_wlan_session: bool,
    extended_advertising: bool,
    consecutive_failures: u8,
) -> Duration {
    resolve_periodic_pull_interval_with_idle(
        has_wlan_session,
        extended_advertising,
        consecutive_failures,
        0,
    )
}

/// 按链路状态、扩展广播能力、连续失败次数与连续空轮询次数计算周期拉取间隔。
///
/// 已有 WLAN 会话或本机支持 BLE 5.0 扩展广播时，剪贴板变更可由 WLAN/广播实时推送，
/// 连续空轮询按阶梯退避以降低射频占用；纯蓝牙且无扩展广播路径保持 6 s 敏捷周期不因空轮询退避。
pub(super) fn resolve_periodic_pull_interval_with_idle(
    has_wlan_session: bool,
    extended_advertising: bool,
    consecutive_failures: u8,
    idle_empty_polls: u8,
) -> Duration {
    if has_wlan_session {
        return match idle_empty_polls {
            0 => PERIODIC_PULL_INTERVAL_HEALTHY,
            1 => Duration::from_secs(90),
            _ => Duration::from_secs(180),
        };
    }
    if extended_advertising {
        return match idle_empty_polls {
            0 => PERIODIC_PULL_INTERVAL_DEGRADED,
            1 => Duration::from_secs(60),
            _ => Duration::from_secs(120),
        };
    }
    match consecutive_failures {
        0 => PERIODIC_PULL_INTERVAL_BLE_ONLY,
        1 => Duration::from_secs(15),
        _ => PERIODIC_PULL_INTERVAL_DEGRADED,
    }
}

/// 按设备跟踪连续空剪贴板轮询次数；收到新广播、拉到正文或手动刷新时立即清零。
#[derive(Default)]
pub(super) struct IdlePollTracker(std::sync::Mutex<HashMap<String, u8>>);

impl IdlePollTracker {
    fn key(device_id: &str) -> String {
        device_id.trim().to_ascii_uppercase()
    }

    pub(super) fn count(&self, device_id: &str) -> u8 {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&Self::key(device_id))
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn record_empty(&self, device_id: &str) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(Self::key(device_id)).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    pub(super) fn reset(&self, device_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&Self::key(device_id));
    }
}

#[derive(Clone)]
pub(super) struct LatestPull {
    pub endpoint: BleEndpoint,
    pub device_name: String,
    pub signature: Vec<u8>,
}

pub(super) struct InterruptedLatestPull {
    pub device_id: String,
    pub pull: LatestPull,
    pub started_at: Instant,
}

#[derive(Default)]
pub(super) struct LatestPullScheduler {
    started: HashMap<String, (Vec<u8>, Instant)>,
    pending: HashMap<String, LatestPull>,
}

pub(super) fn should_queue_latest(
    previous: Option<&(Vec<u8>, Instant)>,
    signature: &[u8],
    now: Instant,
    periodic: Duration,
) -> bool {
    previous.map_or(true, |(last, started)| {
        (!signature.is_empty() && last.as_slice() != signature)
            || now.saturating_duration_since(*started) >= periodic
    })
}

pub(super) fn latest_pull_due(
    previous: Option<&(Vec<u8>, Instant)>,
    signature: &[u8],
    now: Instant,
    periodic: Duration,
) -> bool {
    previous.map_or(true, |(last, started)| {
        let elapsed = now.saturating_duration_since(*started);
        (last.as_slice() != signature && elapsed >= Duration::from_millis(120))
            || elapsed >= periodic
    })
}

impl LatestPullScheduler {
    pub(super) fn observe(
        &mut self,
        device_id: &str,
        endpoint: BleEndpoint,
        device_name: &str,
        signature: Vec<u8>,
        now: Instant,
        periodic: Duration,
    ) -> bool {
        let previous = self.started.get(device_id);
        let signature_changed =
            !signature.is_empty() && previous.map(|(last, _)| last.as_slice()) != Some(signature.as_slice());
        if !should_queue_latest(previous, &signature, now, periodic) {
            if let Some(pull) = self.pending.get_mut(device_id) {
                pull.endpoint = endpoint;
                pull.device_name = device_name.to_string();
            }
            return false;
        }
        let signature = if signature.is_empty() {
            self.pending
                .get(device_id)
                .map(|pull| pull.signature.clone())
                .or_else(|| previous.map(|(last, _)| last.clone()))
                .unwrap_or_default()
        } else {
            signature
        };
        self.pending.insert(
            device_id.to_owned(),
            LatestPull {
                endpoint,
                device_name: device_name.to_owned(),
                signature,
            },
        );
        signature_changed
    }

    pub(super) fn queue_periodic(
        &mut self,
        device_id: String,
        endpoint: BleEndpoint,
        device_name: String,
        now: Instant,
        periodic: Duration,
    ) {
        let previous = self.started.get(&device_id);
        if previous.is_some_and(|(_, started)| {
            now.saturating_duration_since(*started) < periodic
        }) {
            return;
        }
        self.pending.entry(device_id).or_insert_with(|| LatestPull {
            endpoint,
            device_name,
            signature: previous.map(|(last, _)| last.clone()).unwrap_or_default(),
        });
    }

    pub(super) fn due(&self, now: Instant, periodic_for: impl Fn(&str) -> Duration) -> Vec<String> {
        self.pending
            .iter()
            .filter(|(device_id, pull)| {
                latest_pull_due(
                    self.started.get(*device_id),
                    &pull.signature,
                    now,
                    periodic_for(device_id),
                )
            })
            .map(|(device_id, _)| device_id.clone())
            .collect()
    }

    pub(super) fn pending(&self, device_id: &str) -> Option<&LatestPull> {
        self.pending.get(device_id)
    }

    pub(super) fn started(&mut self, device_id: &str, now: Instant) {
        if let Some(pull) = self.pending.remove(device_id) {
            self.started
                .insert(device_id.to_owned(), (pull.signature, now));
        }
    }

    /// 忘记设备的上次拉取时间，使下一次 `due` 判定立即放行（UI 强制刷新入口）。
    /// 配合 `queue_periodic` 重排待办，强制拉取不再等待周期间隔。
    pub(super) fn forget_started(&mut self, device_id: &str) {
        self.started.remove(device_id);
    }

    /// 端点或账号准入失效时丢弃待办，迟到的中断结果也不能重新入队。
    pub(super) fn forget_device(&mut self, device_id: &str) {
        self.started.remove(device_id);
        self.pending.remove(device_id);
    }

    /// 仅撤销被中断的那次启动；期间出现的新广播和更新的地址不得被旧任务覆盖。
    pub(super) fn interrupted(&mut self, interrupted: InterruptedLatestPull) -> bool {
        if !self
            .started
            .get(&interrupted.device_id)
            .is_some_and(|(_, started)| *started == interrupted.started_at)
        {
            return false;
        }
        self.started.remove(&interrupted.device_id);
        self.pending
            .entry(interrupted.device_id)
            .or_insert(interrupted.pull);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::{BleAddressKind, BleEndpointScope};

    /// 测试统一使用固定周期；调用方按链路状态选择健康/降级常量。
    const TEST_PERIODIC: Duration = Duration::from_secs(45);

    fn test_opaque_endpoint() -> BleEndpoint {
        BleEndpointScope::default().issue(b"fixture-ble-endpoint".to_vec(), None, BleAddressKind::Unknown)
    }

    #[test]
    fn revoked_peer_drops_pending_and_rejects_late_interruption() {
        let now = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        scheduler.observe(
            "phone",
            test_opaque_endpoint(),
            "示例设备",
            vec![1],
            now,
            TEST_PERIODIC,
        );
        let pull = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        scheduler.forget_device("phone");
        assert!(!scheduler.interrupted(InterruptedLatestPull {
            device_id: "phone".into(),
            pull,
            started_at: now
        }));
        assert!(scheduler.pending("phone").is_none());
    }

    #[test]
    fn interruption_preserves_newer_advertisement_and_retries_without_poll_delay() {
        let now = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        let endpoint = test_opaque_endpoint();
        scheduler.observe(
            "phone",
            endpoint.clone(),
            "手机",
            vec![1],
            now,
            TEST_PERIODIC,
        );
        let pull = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        scheduler.observe(
            "phone",
            endpoint,
            "更新名称",
            vec![2],
            now + Duration::from_millis(1),
            TEST_PERIODIC,
        );
        assert!(scheduler.interrupted(InterruptedLatestPull {
            device_id: "phone".to_owned(),
            pull,
            started_at: now,
        }));
        assert_eq!(
            scheduler.due(now + Duration::from_millis(1), |_| TEST_PERIODIC),
            ["phone"]
        );
        let next = scheduler.pending("phone").unwrap();
        assert_eq!(next.signature, [2]);
        assert_eq!(next.device_name, "更新名称");
    }

    #[test]
    fn stale_interruption_cannot_requeue_over_a_newer_pull() {
        let now = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        let endpoint = test_opaque_endpoint();
        scheduler.queue_periodic(
            "phone".to_owned(),
            endpoint.clone(),
            "手机".to_owned(),
            now,
            TEST_PERIODIC,
        );
        let old = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        scheduler.observe(
            "phone",
            endpoint,
            "手机",
            vec![3],
            now + Duration::from_millis(120),
            TEST_PERIODIC,
        );
        scheduler.started("phone", now + Duration::from_millis(120));
        assert!(!scheduler.interrupted(InterruptedLatestPull {
            device_id: "phone".to_owned(),
            pull: old,
            started_at: now,
        }));
        assert!(scheduler
            .due(now + Duration::from_millis(120), |_| TEST_PERIODIC)
            .is_empty());
    }

    #[test]
    fn interruption_requeues_periodic_pull_without_consuming_newer_work() {
        let now = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        scheduler.queue_periodic(
            "phone".to_owned(),
            test_opaque_endpoint(),
            "手机".to_owned(),
            now,
            TEST_PERIODIC,
        );
        let pull = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        assert!(scheduler.interrupted(InterruptedLatestPull {
            device_id: "phone".to_owned(),
            pull,
            started_at: now,
        }));
        let due = scheduler.due(now, |_| TEST_PERIODIC);
        assert_eq!(due, ["phone"]);
        let pull = scheduler.pending("phone").unwrap();
        assert!(pull.signature.is_empty());
    }

    #[test]
    fn periodic_pull_interval_adapts_to_extended_advertising_and_failure_backoff() {
        assert_eq!(
            resolve_periodic_pull_interval(true, false, 0),
            PERIODIC_PULL_INTERVAL_HEALTHY
        );
        assert_eq!(
            resolve_periodic_pull_interval(false, true, 0),
            PERIODIC_PULL_INTERVAL_DEGRADED
        );
        assert_eq!(
            resolve_periodic_pull_interval(false, false, 0),
            PERIODIC_PULL_INTERVAL_BLE_ONLY
        );
        assert_eq!(
            resolve_periodic_pull_interval(false, false, 1),
            Duration::from_secs(15)
        );
        assert_eq!(
            resolve_periodic_pull_interval(false, false, 2),
            PERIODIC_PULL_INTERVAL_DEGRADED
        );
    }

    #[test]
    fn forget_started_makes_forced_pull_immediately_due() {
        let start = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        let endpoint = test_opaque_endpoint();
        scheduler.queue_periodic(
            "phone".to_owned(),
            endpoint.clone(),
            "手机".to_owned(),
            start,
            PERIODIC_PULL_INTERVAL_DEGRADED,
        );
        scheduler.started("phone", start);
        // 刚启动过一次：10 秒内周期兜底不放行（模拟强制刷新被节流挡住的旧行为）。
        let tick = |scheduler: &mut LatestPullScheduler, now: Instant| {
            scheduler.queue_periodic(
                "phone".to_owned(),
                endpoint.clone(),
                "手机".to_owned(),
                now,
                PERIODIC_PULL_INTERVAL_DEGRADED,
            );
            scheduler.due(now, |_| PERIODIC_PULL_INTERVAL_DEGRADED)
        };
        assert!(tick(&mut scheduler, start + Duration::from_secs(10)).is_empty());
        // 强制刷新：忘记上次拉取时间后立即到期。
        scheduler.forget_started("phone");
        assert!(tick(&mut scheduler, start + Duration::from_secs(10)).contains(&"phone".to_string()));
    }

    #[test]
    fn degraded_interval_fires_periodic_pull_earlier_than_healthy() {
        let start = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        let endpoint = test_opaque_endpoint();
        scheduler.queue_periodic(
            "phone".to_owned(),
            endpoint.clone(),
            "手机".to_owned(),
            start,
            PERIODIC_PULL_INTERVAL_DEGRADED,
        );
        scheduler.started("phone", start);
        // 模拟 pull_tick 每 2 s 的循环：先 queue_periodic 再查 due。
        let tick = |scheduler: &mut LatestPullScheduler, now: Instant, periodic: Duration| {
            scheduler.queue_periodic(
                "phone".to_owned(),
                endpoint.clone(),
                "手机".to_owned(),
                now,
                periodic,
            );
            scheduler.due(now, |_| periodic)
        };
        // 降级周期（30 s）内尚未到期，健康周期（45 s）更不会到期。
        assert!(tick(
            &mut scheduler,
            start + Duration::from_secs(20),
            PERIODIC_PULL_INTERVAL_DEGRADED
        )
        .is_empty());
        assert!(tick(
            &mut scheduler,
            start + Duration::from_secs(30),
            PERIODIC_PULL_INTERVAL_DEGRADED
        )
        .contains(&"phone".to_string()));
        assert!(tick(
            &mut scheduler,
            start + Duration::from_secs(30),
            PERIODIC_PULL_INTERVAL_HEALTHY
        )
        .is_empty());
    }

    #[test]
    fn idle_empty_polls_progressively_back_off_only_when_wlan_or_extended_adv_is_present() {
        // 已有 WLAN 会话：45s -> 90s -> 180s。
        assert_eq!(
            resolve_periodic_pull_interval_with_idle(true, true, 0, 0),
            Duration::from_secs(45)
        );
        assert_eq!(
            resolve_periodic_pull_interval_with_idle(true, true, 0, 1),
            Duration::from_secs(90)
        );
        assert_eq!(
            resolve_periodic_pull_interval_with_idle(true, true, 0, 2),
            Duration::from_secs(180)
        );

        // 无 WLAN 但支持扩展广播：30s -> 60s -> 120s。
        assert_eq!(
            resolve_periodic_pull_interval_with_idle(false, true, 0, 0),
            Duration::from_secs(30)
        );
        assert_eq!(
            resolve_periodic_pull_interval_with_idle(false, true, 0, 1),
            Duration::from_secs(60)
        );
        assert_eq!(
            resolve_periodic_pull_interval_with_idle(false, true, 0, 3),
            Duration::from_secs(120)
        );

        // 纯蓝牙且不支持扩展广播：空轮询不退避，始终保持 6s。
        for empty in [0, 1, 2, 10] {
            assert_eq!(
                resolve_periodic_pull_interval_with_idle(false, false, 0, empty),
                PERIODIC_PULL_INTERVAL_BLE_ONLY
            );
        }

        // IdlePollTracker 大小写不敏感且支持复位。
        let tracker = IdlePollTracker::default();
        assert_eq!(tracker.count("aabbccdd"), 0);
        tracker.record_empty("aabbccdd");
        tracker.record_empty("AABBCCDD");
        assert_eq!(tracker.count("AABBCCDD"), 2);
        tracker.reset("aabbccdd");
        assert_eq!(tracker.count("AABBCCDD"), 0);
    }
}
