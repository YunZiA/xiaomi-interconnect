//! 设备发现和诊断可刷新网卡地址，但只有直连与自检能发起频率查询。

use std::sync::Mutex;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);

struct Sample<T> {
    at: Instant,
    interface_guid: String,
    value: T,
}

/// 只保留最近一次观测。即使缓存未过期，网卡角色互换后也必须按新 GUID 重新读取。
#[derive(Default)]
pub(super) struct InterfaceCache<T>(Mutex<Option<Sample<T>>>);

impl<T: Clone> InterfaceCache<T> {
    pub(super) fn clear(&self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }

    /// 被动读取不延长缓存寿命，也不等待正在进行的主动测量。
    pub(super) fn fresh(&self, guid: &str) -> Option<T> {
        let slot = self.0.try_lock().ok()?;
        Self::matching(slot.as_ref(), guid)
    }

    fn matching(sample: Option<&Sample<T>>, guid: &str) -> Option<T> {
        let sample = sample?;
        (sample.interface_guid == guid && sample.at.elapsed() < TTL).then(|| sample.value.clone())
    }

    /// 同一接口的失败结果（如零频率）也缓存，避免一次协商反复请求系统权限。
    pub(super) fn read_or_refresh(&self, guid: &str, read: impl FnOnce() -> T) -> T {
        let Ok(mut slot) = self.0.lock() else {
            return read();
        };
        if let Some(value) = Self::matching(slot.as_ref(), guid) {
            return value;
        }
        let value = read();
        *slot = Some(Sample {
            at: Instant::now(),
            interface_guid: guid.to_owned(),
            value: value.clone(),
        });
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "示例接口甲";
    const B: &str = "示例接口乙";

    #[test]
    fn swapping_idle_and_connected_interfaces_invalidates_both_readings() {
        let mac = InterfaceCache::default();
        let frequency = InterfaceCache::default();
        assert_eq!(mac.read_or_refresh(B, || "示例地址乙"), "示例地址乙");
        assert_eq!(frequency.read_or_refresh(A, || 5955), 5955);
        assert_eq!(frequency.fresh(B), None);
        assert_eq!(mac.read_or_refresh(A, || "示例地址甲"), "示例地址甲");
        assert_eq!(frequency.read_or_refresh(B, || 2412), 2412);
        assert_eq!(frequency.fresh(A), None);
        assert_eq!(frequency.fresh(B), Some(2412));
    }

    #[test]
    fn passive_refresh_neither_probes_nor_extends_the_frequency_cache() {
        let cache = InterfaceCache::default();
        assert_eq!(cache.fresh(A), None);
        assert_eq!(cache.read_or_refresh(A, || 5955), 5955);
        assert_eq!(cache.fresh(A), Some(5955));
        cache.0.lock().unwrap().as_mut().unwrap().at = Instant::now() - TTL;
        assert_eq!(cache.fresh(A), None);
        assert_eq!(cache.read_or_refresh(A, || 2412), 2412);
    }

    #[test]
    fn passive_read_does_not_wait_for_an_active_measurement() {
        let cache = InterfaceCache::<u32>::default();
        let _measuring = cache.0.lock().unwrap();
        assert_eq!(cache.fresh(A), None);
    }

    #[test]
    fn a_failed_probe_is_cached_until_invalidated() {
        let cache = InterfaceCache::default();
        assert_eq!(cache.read_or_refresh(A, || 0), 0);
        assert_eq!(cache.read_or_refresh(A, || panic!("失败后不应立即重试")), 0);
        assert_eq!(cache.read_or_refresh(B, || 5180), 5180);
        cache.clear();
        assert_eq!(cache.fresh(B), None);
        assert_eq!(cache.read_or_refresh(B, || 2412), 2412);
    }
}
