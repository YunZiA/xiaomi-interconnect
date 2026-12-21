//! 维护 BLE 最新剪贴板回退拉取的待办、节流和中断重排。

use interconnect_core::driver_api::BleAddress as Address;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 链路健康（已有 WLAN 会话）时的周期兜底拉取间隔。
pub(super) const PERIODIC_PULL_INTERVAL_HEALTHY: Duration = Duration::from_secs(45);
/// 尚无 WLAN 会话（手机刚入网/端点待确认）时的周期兜底拉取间隔。
/// 取 30 s：单次 GATT 会话实测中位约 13 s、p90 约 22 s。会话按设备粒度并发
/// （`BleSessionManager::acquire`），30 s 使单设备占空比约 40–70%，
/// 为射频时分与手机侧功耗留余量。
pub(super) const PERIODIC_PULL_INTERVAL_DEGRADED: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct LatestPull {
    pub address: Address,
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
        address: Address,
        device_name: &str,
        signature: Vec<u8>,
        now: Instant,
        periodic: Duration,
    ) {
        let previous = self.started.get(device_id);
        if !should_queue_latest(previous, &signature, now, periodic) {
            if let Some(pull) = self.pending.get_mut(device_id) {
                pull.address = address;
                pull.device_name = device_name.to_string();
            }
            return;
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
                address,
                device_name: device_name.to_owned(),
                signature,
            },
        );
    }

    pub(super) fn queue_periodic(
        &mut self,
        device_id: String,
        address: Address,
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
            address,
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

    /// 测试统一使用固定周期；调用方按链路状态选择健康/降级常量。
    const TEST_PERIODIC: Duration = Duration::from_secs(45);

    #[test]
    fn revoked_peer_drops_pending_and_rejects_late_interruption() {
        let now = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        scheduler.observe("phone", Address::default(), "示例设备", vec![1], now, TEST_PERIODIC);
        let pull = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        scheduler.forget_device("phone");
        assert!(!scheduler.interrupted(InterruptedLatestPull { device_id: "phone".into(), pull, started_at: now }));
        assert!(scheduler.pending("phone").is_none());
    }

    #[test]
    fn interruption_preserves_newer_advertisement_and_retries_without_poll_delay() {
        let now = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        let address = Address::default();
        scheduler.observe("phone", address, "手机", vec![1], now, TEST_PERIODIC);
        let pull = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        scheduler.observe(
            "phone",
            address,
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
        let address = Address::default();
        scheduler.queue_periodic(
            "phone".to_owned(),
            address,
            "手机".to_owned(),
            now,
            TEST_PERIODIC,
        );
        let old = scheduler.pending("phone").unwrap().clone();
        scheduler.started("phone", now);
        scheduler.observe(
            "phone",
            address,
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
            Address::default(),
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
    fn forget_started_makes_forced_pull_immediately_due() {
        let start = Instant::now();
        let mut scheduler = LatestPullScheduler::default();
        scheduler.queue_periodic(
            "phone".to_owned(),
            Address::default(),
            "手机".to_owned(),
            start,
            PERIODIC_PULL_INTERVAL_DEGRADED,
        );
        scheduler.started("phone", start);
        // 刚启动过一次：10 秒内周期兜底不放行（模拟强制刷新被节流挡住的旧行为）。
        let tick = |scheduler: &mut LatestPullScheduler, now: Instant| {
            scheduler.queue_periodic(
                "phone".to_owned(),
                Address::default(),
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
        scheduler.queue_periodic(
            "phone".to_owned(),
            Address::default(),
            "手机".to_owned(),
            start,
            PERIODIC_PULL_INTERVAL_DEGRADED,
        );
        scheduler.started("phone", start);
        // 模拟 pull_tick 每 2 s 的循环：先 queue_periodic 再查 due。
        let tick = |scheduler: &mut LatestPullScheduler, now: Instant, periodic: Duration| {
            scheduler.queue_periodic(
                "phone".to_owned(),
                Address::default(),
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
}
