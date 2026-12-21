//! 远端剪贴板缩略列表同步调度。
//!
//! 对齐 `com.xiaomi.dist.universalclipboardservice.thumbnail`：
//! * `ThumbnailSyncController` 串行化单设备同步请求，按传输介质选择调度策略：
//!   WLAN/P2P 内联执行，BLE 转后台执行，其余介质拒绝。
//! * `ThumbnailSyncPendingManager` 暂存待同步设备（队列上限 256、过期窗口 10 分钟），
//!   便于链路恢复后补拉。
//! * [`ThumbnailSyncResult`] 承载 RPC 返回状态码与条目数。

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::bluetooth::constants::netbus_medium;

/// 待同步队列容量上限（对应 `RemoteThumbnailListSyncController.QUEUE_CAPACITY`）。
pub const SYNC_QUEUE_CAPACITY: usize = 256;

/// 待同步条目的过期时间（10 分钟 = `600_000` ms，对应 `ThumbnailSyncPendingManager.EXPIRE_TIMEOUT_MS`）。
pub const PENDING_EXPIRE_TIMEOUT: Duration = Duration::from_millis(600_000);
/// 缩略列表同步结果（`code == 0` 表示成功，负值表示失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailSyncResult {
    pub code: i32,
    /// 对端返回的历史剪贴板条目数量。
    pub item_count: usize,
}

impl ThumbnailSyncResult {
    pub fn success(item_count: usize) -> Self {
        Self {
            code: 0,
            item_count,
        }
    }

    /// 构造错误结果（对齐 `ThumbnailSyncResult.error(-1, -1)`）。
    pub fn error(code: i32) -> Self {
        Self {
            code,
            item_count: 0,
        }
    }

    pub fn is_success(&self) -> bool {
        self.code == 0
    }
}

/// 本调度器依赖的 `TrustedDeviceInfo` 传输介质能力掩码封装。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncMedium {
    pub medium_mask: u32,
}

impl SyncMedium {
    pub fn new(medium_mask: u32) -> Self {
        Self { medium_mask }
    }

    pub fn has_wlan(&self) -> bool {
        self.medium_mask & netbus_medium::WIFI_LAN != 0
    }

    pub fn has_p2p(&self) -> bool {
        self.medium_mask & netbus_medium::WIFI_P2P != 0
    }

    pub fn has_ble(&self) -> bool {
        self.medium_mask & netbus_medium::BLE != 0
    }

    /// `syncThumbnailList` 调度策略：WLAN/P2P 内联执行，BLE 走后台执行器，其他情况拒绝。
    pub fn scheduling(&self) -> SyncScheduling {
        if self.has_wlan() || self.has_p2p() {
            SyncScheduling::Inline
        } else if self.has_ble() {
            SyncScheduling::Background
        } else {
            SyncScheduling::Unsupported
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncScheduling {
    Inline,
    Background,
    Unsupported,
}

#[derive(Debug, Clone)]
struct PendingDeviceEntry {
    device_id: String,
    cached_at: Instant,
}

impl PendingDeviceEntry {
    fn is_expired(&self, now: Instant, expire_timeout: Duration) -> bool {
        now.saturating_duration_since(self.cached_at) >= expire_timeout
    }
}

/// 待同步设备管理器，带有 10 分钟过期淘汰（`EXPIRE_TIMEOUT_MS = 600_000`）。
#[derive(Debug)]
pub struct ThumbnailSyncPendingManager {
    pending: Mutex<VecDeque<PendingDeviceEntry>>,
    expire_timeout: Duration,
}

impl Default for ThumbnailSyncPendingManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbnailSyncPendingManager {
    pub fn new() -> Self {
        Self::with_expiration(PENDING_EXPIRE_TIMEOUT)
    }

    pub fn with_expiration(expire_timeout: Duration) -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            expire_timeout,
        }
    }

    fn lock_pending(&self) -> MutexGuard<'_, VecDeque<PendingDeviceEntry>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn clean_expired_locked(&self, pending: &mut VecDeque<PendingDeviceEntry>) {
        let now = Instant::now();
        let timeout = self.expire_timeout;
        pending.retain(|entry| !entry.is_expired(now, timeout));
    }

    pub fn clean_expired(&self) {
        let mut pending = self.lock_pending();
        self.clean_expired_locked(&mut pending);
    }

    /// 清理过期条目后将 `device_id` 标为待同步；重复项或队列已满时返回 `false`。
    pub fn mark_pending(&self, device_id: &str) -> bool {
        let mut pending = self.lock_pending();
        self.clean_expired_locked(&mut pending);
        if pending.iter().any(|entry| entry.device_id == device_id) {
            return false;
        }
        if pending.len() >= SYNC_QUEUE_CAPACITY {
            tracing::warn!("thumbnail sync pending queue is full");
            return false;
        }
        pending.push_back(PendingDeviceEntry {
            device_id: device_id.to_owned(),
            cached_at: Instant::now(),
        });
        true
    }

    pub fn is_pending(&self, device_id: &str) -> bool {
        let mut pending = self.lock_pending();
        self.clean_expired_locked(&mut pending);
        pending.iter().any(|entry| entry.device_id == device_id)
    }

    pub fn len(&self) -> usize {
        let mut pending = self.lock_pending();
        self.clean_expired_locked(&mut pending);
        pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 弹出下一个未过期的待同步设备 ID；队列为空时返回 `None`。
    pub fn next_pending(&self) -> Option<String> {
        let mut pending = self.lock_pending();
        self.clean_expired_locked(&mut pending);
        pending.pop_front().map(|entry| entry.device_id)
    }

    pub fn clear(&self) {
        self.lock_pending().clear();
    }
}

/// 串行化远端缩略列表同步请求（对应 Android 侧单线程调度器）。
#[derive(Debug, Default)]
pub struct ThumbnailSyncController {
    pending: ThumbnailSyncPendingManager,
    in_flight: Mutex<HashSet<String>>,
}

impl ThumbnailSyncController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> &ThumbnailSyncPendingManager {
        &self.pending
    }

    pub fn is_in_flight(&self, device_id: &str) -> bool {
        self.in_flight.lock().unwrap().contains(device_id)
    }

    /// 对 `device_id` 执行一次缩略列表同步。
    ///
    /// 同一设备存在并发同步时直接拒绝（并返回错误码 `-1`）同时记入待同步队列，
    /// 供调用方在可用后重试。
    pub async fn sync<F, Fut>(
        &self,
        device_id: &str,
        medium: SyncMedium,
        operation: F,
    ) -> ThumbnailSyncResult
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<ThumbnailSyncResult>>,
    {
        match medium.scheduling() {
            SyncScheduling::Unsupported => {
                tracing::debug!(%device_id, "no valid medium for thumbnail sync");
                return ThumbnailSyncResult::error(-1);
            }
            SyncScheduling::Inline | SyncScheduling::Background => {}
        }
        {
            let mut in_flight = self.in_flight.lock().unwrap();
            if !in_flight.insert(device_id.to_owned()) {
                self.pending.mark_pending(device_id);
                return ThumbnailSyncResult::error(-1);
            }
        }
        let result = operation().await.unwrap_or_else(|error| {
            tracing::debug!(%device_id, %error, "thumbnail sync failed");
            ThumbnailSyncResult::error(-1)
        });
        self.in_flight.lock().unwrap().remove(device_id);
        result
    }

    /// 带超时上限的静默同步（对应 `syncThumbnailListSilent`）。
    pub async fn sync_with_timeout<F, Fut>(
        &self,
        device_id: &str,
        medium: SyncMedium,
        timeout: Duration,
        operation: F,
    ) -> ThumbnailSyncResult
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<ThumbnailSyncResult>>,
    {
        match tokio::time::timeout(timeout, self.sync(device_id, medium, operation)).await {
            Ok(result) => result,
            Err(_) => {
                self.in_flight.lock().unwrap().remove(device_id);
                ThumbnailSyncResult::error(-1)
            }
        }
    }

    /// 取出传输介质已恢复就绪的待同步设备列表。
    pub fn drain_pending(&self, is_ready: impl Fn(&str) -> bool) -> Vec<String> {
        let mut ready = Vec::new();
        while let Some(device_id) = self.pending.next_pending() {
            if is_ready(&device_id) {
                ready.push(device_id);
            } else {
                self.pending.mark_pending(&device_id);
                break;
            }
        }
        ready
    }
}

