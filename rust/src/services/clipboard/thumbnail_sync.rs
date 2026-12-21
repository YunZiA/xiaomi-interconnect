//! Remote clipboard thumbnail-list synchronisation.
//!
//! Mirrors `com.xiaomi.dist.universalclipboardservice.thumbnail`:
//! * `RemoteThumbnailListSyncController` serialises syncs through a
//!   single-thread executor (max 1 running, queue capacity 256) and prefers
//!   WLAN/P2P mediums, falling back to the async executor on BLE.
//! * `ThumbnailSyncPendingManager` records devices whose sync is still
//!   pending so a later radio-state change can drain them.
//! * `ThumbnailSyncResult` carries the RPC result code.
//!
//! The `RequestThumbnailInfo` wire message already exists in this module
//! (`encode_request_thumbnail_info`); this file adds the scheduling, medium
//! policy and pending queue that HyperOS applies around it.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::bluetooth::constants::netbus_medium;

/// `RemoteThumbnailListSyncController.QUEUE_CAPACITY`.
pub const SYNC_QUEUE_CAPACITY: usize = 256;

/// `ThumbnailSyncPendingManager.EXPIRE_TIMEOUT_MS` (10 minutes = `600_000` ms).
pub const PENDING_EXPIRE_TIMEOUT: Duration = Duration::from_millis(600_000);
/// `ThumbnailSyncResult` — `code` is `0` on success, negative on error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailSyncResult {
    pub code: i32,
    /// Number of history items the peer reported.
    pub item_count: usize,
}

impl ThumbnailSyncResult {
    pub fn success(item_count: usize) -> Self {
        Self {
            code: 0,
            item_count,
        }
    }

    /// `ThumbnailSyncResult.error(-1, -1)` from the controller's null-device
    /// path.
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

/// `TrustedDeviceInfo` medium capabilities this scheduler needs.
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

    /// `syncThumbnailList` policy: WLAN/P2P run inline, BLE goes to the
    /// background executor, everything else is rejected.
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

/// `ThumbnailSyncPendingManager` — devices awaiting a sync, with 10-minute
/// expiration (`EXPIRE_TIMEOUT_MS = 600_000`).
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

    /// Mark `device_id` as needing a sync; duplicates are ignored after purging expired entries.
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

    /// Pop the next non-expired pending device (`None` when the queue drained).
    pub fn next_pending(&self) -> Option<String> {
        let mut pending = self.lock_pending();
        self.clean_expired_locked(&mut pending);
        pending.pop_front().map(|entry| entry.device_id)
    }

    pub fn clear(&self) {
        self.lock_pending().clear();
    }
}

/// Serialises remote thumbnail syncs the way the Android executor does.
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

    /// Run one sync for `device_id`.
    ///
    /// Concurrent syncs for the same device are rejected (the Android side
    /// uses a single-thread executor, so overlapping requests queue instead);
    /// the caller can retry after the pending manager reports completion.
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

    /// `syncThumbnailListSilent` with the controller's own timeout.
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

    /// Drain pending devices whose medium is usable again.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn medium_policy_prefers_wlan_and_rejects_empty() {
        assert_eq!(
            SyncMedium::new(netbus_medium::WIFI_LAN).scheduling(),
            SyncScheduling::Inline
        );
        assert_eq!(
            SyncMedium::new(netbus_medium::WIFI_P2P | netbus_medium::BLE).scheduling(),
            SyncScheduling::Inline
        );
        assert_eq!(
            SyncMedium::new(netbus_medium::BLE).scheduling(),
            SyncScheduling::Background
        );
        assert_eq!(
            SyncMedium::new(netbus_medium::NFC).scheduling(),
            SyncScheduling::Unsupported
        );

        let controller = ThumbnailSyncController::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let result = controller
            .sync("phone", SyncMedium::new(netbus_medium::NFC), || async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(ThumbnailSyncResult::success(0))
            })
            .await;
        assert!(!result.is_success());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_sync_for_same_device_is_pending() {
        let controller = Arc::new(ThumbnailSyncController::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let first = {
            let controller = controller.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                controller
                    .sync("phone", SyncMedium::new(netbus_medium::WIFI_LAN), || async move {
                        started.notify_one();
                        release.notified().await;
                        Ok(ThumbnailSyncResult::success(4))
                    })
                    .await
            })
        };
        started.notified().await;
        assert!(controller.is_in_flight("phone"));

        let second = controller
            .sync("phone", SyncMedium::new(netbus_medium::WIFI_LAN), || async {
                Ok(ThumbnailSyncResult::success(9))
            })
            .await;
        assert!(!second.is_success());
        assert!(controller.pending().is_pending("phone"));

        release.notify_one();
        let first = first.await.unwrap();
        assert!(first.is_success());
        assert_eq!(first.item_count, 4);
        assert!(!controller.is_in_flight("phone"));
    }

    #[tokio::test]
    async fn pending_queue_drains_only_ready_devices() {
        let manager = ThumbnailSyncPendingManager::new();
        assert!(manager.mark_pending("a"));
        assert!(!manager.mark_pending("a"));
        assert!(manager.mark_pending("b"));
        assert_eq!(manager.len(), 2);

        let ready = {
            let controller = ThumbnailSyncController::new();
            controller.pending().mark_pending("a");
            controller.pending().mark_pending("b");
            controller.drain_pending(|id| id == "a")
        };
        assert_eq!(ready, ["a"]);
        assert!(manager.next_pending().is_some());
    }

    #[tokio::test]
    async fn sync_timeout_reports_error_and_clears_in_flight() {
        let controller = ThumbnailSyncController::new();
        let result = controller
            .sync_with_timeout(
                "phone",
                SyncMedium::new(netbus_medium::BLE),
                Duration::from_millis(10),
                || async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(ThumbnailSyncResult::success(1))
                },
            )
            .await;
        assert!(!result.is_success());
        assert!(!controller.is_in_flight("phone"));
    }

    #[tokio::test]
    async fn pending_entries_expire_after_timeout() {
        assert_eq!(PENDING_EXPIRE_TIMEOUT, Duration::from_millis(600_000));
        let manager = ThumbnailSyncPendingManager::with_expiration(Duration::from_millis(20));
        assert!(manager.mark_pending("phone"));
        assert!(manager.is_pending("phone"));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!manager.is_pending("phone"));
        assert_eq!(manager.len(), 0);
        assert!(manager.next_pending().is_none());
    }
}
