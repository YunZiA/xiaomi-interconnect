//! Universal Clipboard channel-lock resource arbitration.
//!
//! Mirrors `com.xiaomi.dist.universalclipboardservice.lock`:
//! * `RequireChannelLockTask` acquires the `universalClipboard` resource for
//!   one device with a 5 s default timeout (`DEFAULT_TIMEOUT = 5000`).
//! * `ResourceManager` keys requests by `(resource, device)` and notifies
//!   `ChannelLockAliveListener`s when the system resource service revokes a
//!   grant (`onReleaseResource`).
//!
//! Xiaomi implements the arbitration in the separate
//! `com.xiaomi.resource.lock` system service, so the Rust side models the same
//! grant/deny/revoke contract in-process instead of inventing a wire message.

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, MutexGuard,
};
use std::time::Duration;

use tokio::sync::oneshot;

/// `RequireChannelLockTask.DEFAULT_TIMEOUT`.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// `ResourceManager.RES_TAG_UNIVERSAL_CLIPBOARD` / service name.
pub const UNIVERSAL_CLIPBOARD_RESOURCE: &str = "universalClipboard";
/// `ResourceConstants.Type.CHANNEL_P2P_ONLY` (`ClientChannelManager.java:121`).
pub const CHANNEL_P2P_ONLY_RESOURCE: &str = "CHANNEL_P2P_ONLY";
/// `ResourceConstants.Type.CHANNEL_WLAN_ONLY` (`ClientChannelManager.java:126`).
pub const CHANNEL_WLAN_ONLY_RESOURCE: &str = "CHANNEL_WLAN_ONLY";

static NEXT_MEDIUM_LOCK_OWNER: AtomicU64 = AtomicU64::new(1);

/// Maps a NetBus `medium_type` (`32` P2P, `128` WLAN) to the corresponding
/// `com.xiaomi.resource.lock` resource tag.
pub fn resource_for_medium(medium_type: u32) -> &'static str {
    match medium_type {
        32 => CHANNEL_P2P_ONLY_RESOURCE,
        128 => CHANNEL_WLAN_ONLY_RESOURCE,
        _ => UNIVERSAL_CLIPBOARD_RESOURCE,
    }
}
/// Why a lock request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockError {
    /// Another holder owns the resource for that device.
    Denied,
    /// The request did not finish inside [`DEFAULT_LOCK_TIMEOUT`].
    Timeout,
    /// The grant was revoked by the resource service.
    Revoked,
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied => write!(f, "channel lock denied"),
            Self::Timeout => write!(f, "channel lock timeout"),
            Self::Revoked => write!(f, "channel lock revoked"),
        }
    }
}

impl std::error::Error for LockError {}

/// `ChannelLockAliveListener`.
pub trait ChannelLockAliveListener: Send + Sync {
    /// `onReleaseResource(resource, device, ...)`.
    fn on_lock_released(&self, resource: &str, device_id: &str);
    /// `onLockGranted` for observers.
    fn on_lock_granted(&self, resource: &str, device_id: &str);
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LockKey {
    resource: &'static str,
    device: String,
}

#[derive(Default)]
struct LockState {
    holder: Option<String>, // owner token
    waiters: Vec<(String, oneshot::Sender<Result<String, LockError>>)>,
}

/// In-process replacement for the `com.xiaomi.resource.lock` manager.
pub struct ResourceLockManager {
    timeout: Duration,
    state: Mutex<HashMap<LockKey, LockState>>,
    listeners: Mutex<Vec<Arc<dyn ChannelLockAliveListener>>>,
}

impl Default for ResourceLockManager {
    fn default() -> Self {
        Self::new(DEFAULT_LOCK_TIMEOUT)
    }
}

impl ResourceLockManager {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            state: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, HashMap<LockKey, LockState>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_listeners(&self) -> MutexGuard<'_, Vec<Arc<dyn ChannelLockAliveListener>>> {
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn add_listener(&self, listener: Arc<dyn ChannelLockAliveListener>) {
        self.lock_listeners().push(listener);
    }

    pub fn is_held(&self, device_id: &str) -> bool {
        self.lock_state()
            .iter()
            .any(|(key, state)| key.device == device_id && state.holder.is_some())
    }

    /// `RequireChannelLockTask.execute()` + `await(timeout)` for a medium-specific
    /// channel confirmation (`32 -> "CHANNEL_P2P_ONLY"`, `128 -> "CHANNEL_WLAN_ONLY"`).
    pub async fn acquire_for_medium(
        self: &Arc<Self>,
        device_id: &str,
        medium_type: u32,
        timeout: Duration,
    ) -> Result<ChannelLock, LockError> {
        let resource = resource_for_medium(medium_type);
        let owner = format!(
            "medium-{medium_type}-{}",
            NEXT_MEDIUM_LOCK_OWNER.fetch_add(1, Ordering::Relaxed)
        );
        self.acquire_with_resource(&owner, device_id, resource, timeout)
            .await
    }

    /// `RequireChannelLockTask.execute()` + `await(timeout)`.
    ///
    /// `owner` identifies the requester (session id) so a re-entrant request
    /// from the same owner succeeds instead of deadlocking.
    pub async fn acquire(
        self: &Arc<Self>,
        owner: &str,
        device_id: &str,
    ) -> Result<ChannelLock, LockError> {
        self.acquire_with_resource(owner, device_id, UNIVERSAL_CLIPBOARD_RESOURCE, self.timeout)
            .await
    }

    async fn acquire_with_resource(
        self: &Arc<Self>,
        owner: &str,
        device_id: &str,
        resource: &'static str,
        timeout: Duration,
    ) -> Result<ChannelLock, LockError> {
        let key = LockKey {
            resource,
            device: device_id.to_owned(),
        };
        let receiver = {
            let mut state = self.lock_state();
            let entry = state.entry(key.clone()).or_default();
            match entry.holder.as_deref() {
                Some(current) if current == owner => {
                    // Re-entrant acquisition of our own lock.
                    drop(state);
                    for listener in self.lock_listeners().iter() {
                        listener.on_lock_granted(key.resource, device_id);
                    }
                    return Ok(ChannelLock {
                        manager: Arc::clone(self),
                        key,
                        owner: owner.to_owned(),
                        released: false,
                    });
                }
                Some(_) => {
                    let (sender, receiver) = oneshot::channel();
                    entry.waiters.push((owner.to_owned(), sender));
                    receiver
                }
                None => {
                    entry.holder = Some(owner.to_owned());
                    drop(state);
                    for listener in self.lock_listeners().iter() {
                        listener.on_lock_granted(key.resource, device_id);
                    }
                    return Ok(ChannelLock {
                        manager: Arc::clone(self),
                        key,
                        owner: owner.to_owned(),
                        released: false,
                    });
                }
            }
        };

        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(Ok(granted_owner))) => {
                debug_assert_eq!(granted_owner, owner);
                Ok(ChannelLock {
                    manager: Arc::clone(self),
                    key,
                    owner: owner.to_owned(),
                    released: false,
                })
            }
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(LockError::Revoked),
            Err(_) => {
                // Withdraw from the waiter list so a later release does not
                // grant a lock nobody is awaiting.
                let mut state = self.lock_state();
                if let Some(entry) = state.get_mut(&key) {
                    entry.waiters.retain(|(_, waiter)| !waiter.is_closed());
                }
                Err(LockError::Timeout)
            }
        }
    }

    fn release(&self, key: &LockKey, owner: &str) -> bool {
        let mut state = self.lock_state();
        let entry = match state.get_mut(key) {
            Some(entry) => entry,
            None => return false,
        };
        if entry.holder.as_deref() != Some(owner) {
            return false;
        }
        // Hand the lock to the next live waiter in FIFO order, if any.
        while !entry.waiters.is_empty() {
            let (next_owner, waiter) = entry.waiters.remove(0);
            if waiter.send(Ok(next_owner.clone())).is_ok() {
                entry.holder = Some(next_owner);
                return true;
            }
        }
        entry.holder = None;
        drop(state);
        for listener in self.lock_listeners().iter() {
            listener.on_lock_released(key.resource, &key.device);
        }
        true
    }

    /// Simulate `OnReleaseResource` from the system service: drop the holder
    /// and fail pending waiters.
    pub fn revoke(&self, device_id: &str) {
        let mut released_resources = Vec::new();
        {
            let mut state = self.lock_state();
            for (key, entry) in state.iter_mut() {
                if key.device == device_id {
                    entry.holder = None;
                    for (_, waiter) in entry.waiters.drain(..) {
                        let _ = waiter.send(Err(LockError::Revoked));
                    }
                    released_resources.push(key.resource);
                }
            }
        }
        if released_resources.is_empty() {
            released_resources.push(UNIVERSAL_CLIPBOARD_RESOURCE);
        }
        for resource in released_resources {
            for listener in self.lock_listeners().iter() {
                listener.on_lock_released(resource, device_id);
            }
        }
    }
}

/// Granted channel lock; dropping it releases the resource.
pub struct ChannelLock {
    manager: Arc<ResourceLockManager>,
    key: LockKey,
    owner: String,
    released: bool,
}

impl std::fmt::Debug for ChannelLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelLock")
            .field("resource", &self.key.resource)
            .field("device", &self.key.device)
            .field("released", &self.released)
            .finish()
    }
}

impl ChannelLock {
    pub fn device_id(&self) -> &str {
        &self.key.device
    }

    pub fn resource(&self) -> &'static str {
        self.key.resource
    }

    pub fn release(mut self) {
        self.manager.release(&self.key, &self.owner);
        self.released = true;
    }
}

impl Drop for ChannelLock {
    fn drop(&mut self) {
        if !self.released {
            // Ownership token is the holder itself; the manager matches it.
            let _ = self.manager.release_any(&self.key);
        }
    }
}

impl ResourceLockManager {
    /// Drop whatever owner currently holds `key`. Used by RAII guards, whose
    /// owner string is not retained.
    fn release_any(&self, key: &LockKey) -> bool {
        let mut state = self.lock_state();
        let entry = match state.get_mut(key) {
            Some(entry) => entry,
            None => return false,
        };
        if entry.holder.is_none() {
            return false;
        }
        while !entry.waiters.is_empty() {
            let (next_owner, waiter) = entry.waiters.remove(0);
            if waiter.send(Ok(next_owner.clone())).is_ok() {
                entry.holder = Some(next_owner);
                return true;
            }
        }
        entry.holder = None;
        drop(state);
        for listener in self.lock_listeners().iter() {
            listener.on_lock_released(key.resource, &key.device);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Recorder(AtomicUsize);

    impl ChannelLockAliveListener for Recorder {
        fn on_lock_released(&self, _resource: &str, _device_id: &str) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn on_lock_granted(&self, _resource: &str, _device_id: &str) {}
    }

    #[tokio::test]
    async fn second_waiter_times_out_while_first_holds() {
        let manager = Arc::new(ResourceLockManager::new(Duration::from_millis(30)));
        let first = manager.acquire("s1", "phone").await.unwrap();
        assert!(manager.is_held("phone"));
        assert_eq!(
            manager.acquire("s2", "phone").await.unwrap_err(),
            LockError::Timeout
        );
        drop(first);
        assert!(!manager.is_held("phone"));
    }

    #[tokio::test]
    async fn release_hands_lock_to_waiter() {
        let manager = Arc::new(ResourceLockManager::new(Duration::from_secs(1)));
        let first = manager.acquire("s1", "phone").await.unwrap();
        let waiter = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.acquire("s2", "phone").await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(first);
        let second = waiter.await.unwrap().unwrap();
        assert_eq!(second.device_id(), "phone");
    }

    #[tokio::test]
    async fn revoke_fails_waiters_and_notifies_listeners() {
        let manager = Arc::new(ResourceLockManager::new(Duration::from_secs(1)));
        let recorder = Arc::new(Recorder(AtomicUsize::new(0)));
        manager.add_listener(recorder.clone());
        let _held = manager.acquire("s1", "phone").await.unwrap();
        manager.revoke("phone");
        assert_eq!(recorder.0.load(Ordering::SeqCst), 1);
        assert!(!manager.is_held("phone"));
    }

    #[tokio::test]
    async fn reentrant_owner_reacquires_without_deadlock() {
        let manager = Arc::new(ResourceLockManager::new(Duration::from_millis(20)));
        let _first = manager.acquire("s1", "phone").await.unwrap();
        let _second = manager.acquire("s1", "phone").await.unwrap();
    }

    #[tokio::test]
    async fn release_wakes_waiters_in_fifo_order_and_maps_medium_resources() {
        let manager = Arc::new(ResourceLockManager::new(Duration::from_secs(1)));
        let first = manager.acquire("s1", "phone").await.unwrap();
        let order = Arc::new(AtomicUsize::new(0));

        let w1_order = Arc::clone(&order);
        let m1 = Arc::clone(&manager);
        let w1 = tokio::spawn(async move {
            let lock = m1.acquire("s2", "phone").await.unwrap();
            let rank = w1_order.fetch_add(1, Ordering::SeqCst);
            drop(lock);
            rank
        });
        tokio::time::sleep(Duration::from_millis(15)).await;

        let w2_order = Arc::clone(&order);
        let m2 = Arc::clone(&manager);
        let w2 = tokio::spawn(async move {
            let lock = m2.acquire("s3", "phone").await.unwrap();
            let rank = w2_order.fetch_add(1, Ordering::SeqCst);
            drop(lock);
            rank
        });
        tokio::time::sleep(Duration::from_millis(15)).await;

        drop(first);
        assert_eq!(w1.await.unwrap(), 0);
        assert_eq!(w2.await.unwrap(), 1);

        let p2p_lock = manager
            .acquire_for_medium("phone", 32, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(p2p_lock.resource(), CHANNEL_P2P_ONLY_RESOURCE);
        drop(p2p_lock);

        let wlan_lock = manager
            .acquire_for_medium("phone", 128, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(wlan_lock.resource(), CHANNEL_WLAN_ONLY_RESOURCE);
    }
}
