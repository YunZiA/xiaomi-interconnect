//! Windows 网络变更通知使所有身份复用的 SSID 快照失效。只有下次读取才重新枚举。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// 通知可能遗漏。订阅失败时缩短复查周期，避免永久沿用旧网络或每轮广播都重试。
const MAX_AGE: Duration = Duration::from_secs(60);
const FALLBACK_AGE: Duration = Duration::from_secs(15);

struct Snapshot {
    revision: u64,
    observed_at: Instant,
    /// 无连接或读取失败的结果也参与缓存。
    ssid: Option<String>,
}

pub(super) struct SsidCache {
    revision: AtomicU64,
    snapshot: Mutex<Option<Snapshot>>,
}

impl SsidCache {
    pub(super) const fn new() -> Self {
        Self {
            revision: AtomicU64::new(0),
            snapshot: Mutex::new(None),
        }
    }

    /// 系统回调只递增代次，不获取查询线程的锁或重入 WinRT。
    pub(super) fn invalidate(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub(super) fn get(
        &self,
        subscribed: bool,
        mut query: impl FnMut() -> Option<String>,
    ) -> Option<String> {
        // 串行合并多个身份的并发查询，防止较早的结果覆盖新快照。
        let mut slot = self.snapshot.lock().ok()?;
        let mut revision = self.revision.load(Ordering::Acquire);
        let max_age = if subscribed { MAX_AGE } else { FALLBACK_AGE };
        if let Some(previous) = slot.as_ref() {
            if previous.revision == revision && previous.observed_at.elapsed() < max_age {
                return previous.ssid.clone();
            }
        }

        // 枚举期间发生切网就丢弃旧结果。最多重试一次，避免网络震荡阻塞广播线程。
        for _ in 0..2 {
            let ssid = query();
            let current = self.revision.load(Ordering::Acquire);
            if current == revision {
                *slot = Some(Snapshot {
                    revision,
                    observed_at: Instant::now(),
                    ssid: ssid.clone(),
                });
                return ssid;
            }
            revision = current;
        }
        *slot = None;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_absence_and_refreshes_on_network_change() {
        let cache = SsidCache::new();
        assert_eq!(cache.get(true, || None), None);
        assert_eq!(cache.get(true, || panic!("不应重枚举")), None);
        cache.invalidate();
        let next = Some("示例网络".to_owned());
        assert_eq!(cache.get(true, || next.clone()), next);
        assert_eq!(cache.get(true, || panic!("不应重枚举")), next);
        cache.invalidate();
        assert_eq!(cache.get(true, || None), None);
    }

    #[test]
    fn expires_with_or_without_a_subscription() {
        for (subscribed, age) in [(true, MAX_AGE), (false, FALLBACK_AGE)] {
            let cache = SsidCache::new();
            cache.get(subscribed, || Some("示例旧网络".to_owned()));
            cache.snapshot.lock().unwrap().as_mut().unwrap().observed_at = Instant::now() - age;
            assert_eq!(cache.get(subscribed, || None), None);
        }
    }

    #[test]
    fn invalidation_during_query_discards_the_old_result_and_bounds_retries() {
        let cache = SsidCache::new();
        let mut calls = 0;
        let result = cache.get(true, || {
            calls += 1;
            if calls == 1 {
                cache.invalidate();
                Some("示例旧网络".to_owned())
            } else {
                Some("示例新网络".to_owned())
            }
        });
        assert_eq!(result.as_deref(), Some("示例新网络"));
        assert_eq!(calls, 2);

        cache.invalidate();
        calls = 0;
        let unstable = cache.get(true, || {
            calls += 1;
            cache.invalidate();
            Some("示例临时网络".to_owned())
        });
        assert_eq!(unstable, None);
        assert_eq!(calls, 2);
        assert_eq!(
            cache.get(true, || Some("稳定".into())).as_deref(),
            Some("稳定")
        );
    }
}
