//! BLE 中心角色的设备级串行化、优先级和运行代次所有权。

use super::GattClient;
use crate::driver_api::{BleAddress, BleEndpoint, BlePeripheralId, ConnectionAdmission, GattConnector, GattLink};
use crate::util::lock_policy::{CacheMutex, LatchMutex};
use anyhow::{ensure, Result};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Weak,
};
use std::time::Instant;
use tokio::sync::{watch, Mutex as AsyncMutex, OwnedMutexGuard};

/// 一次 BLE 运行对应一个管理器。停止是不可逆的；新代次必须重新构造。
pub struct BleSessionManager {
    connector: Arc<dyn GattConnector>,
    stopped: watch::Sender<bool>,
    locks: LatchMutex<HashMap<EndpointLockKey, Weak<AsyncMutex<()>>>>,
    observed: CacheMutex<HashMap<BleAddress, (Instant, BleEndpoint)>>,
    links: LatchMutex<Vec<Weak<dyn GattLink>>>,
    interactive: Arc<AtomicUsize>,
    interactive_notify: watch::Sender<u64>,
}

/// 同一地址换了原生标识仍不能并发操作；不暴露地址的平台直接按 opaque id 串行。
#[derive(Clone, PartialEq, Eq, Hash)]
enum EndpointLockKey {
    Address(BleAddress),
    Peripheral(BlePeripheralId),
}

impl BleSessionManager {
    pub fn new(connector: Arc<dyn GattConnector>) -> Self {
        let (stopped, _) = watch::channel(false);
        let (interactive_notify, _) = watch::channel(0);
        Self {
            connector,
            stopped,
            locks: LatchMutex::new(HashMap::new()),
            observed: CacheMutex::new_default("BLE 端点观察缓存"),
            links: LatchMutex::new(Vec::new()),
            interactive: Arc::new(AtomicUsize::new(0)),
            interactive_notify,
        }
    }

    pub fn is_active(&self) -> bool {
        !*self.stopped.borrow()
    }

    /// 请求停止，唤醒锁等待与通知消费者，并使已建立的物理链路失效。
    /// 此入口不等待驱动中的阻塞原生调用退出。
    pub fn request_stop(&self) {
        self.deactivate();
        let links = self.links.with(std::mem::take);
        for link in links.into_iter().filter_map(|link| link.upgrade()) {
            link.invalidate();
        }
        self.locks.with(HashMap::clear);
        self.observed.lock().clear();
    }

    /// 同步撤销新操作的准入，原生资源释放可在所有者锁之外执行。
    pub(super) fn deactivate(&self) {
        self.stopped.send_replace(true);
    }

    pub async fn is_connected(&self, address: BleAddress) -> bool {
        let Some(endpoint) = self.endpoint_for_address(address) else { return false; };
        self.is_endpoint_connected(&endpoint).await
    }

    pub async fn is_endpoint_connected(&self, endpoint: &BleEndpoint) -> bool {
        self.is_active() && self.connector.owns_endpoint(endpoint)
            && self.connector.is_connected(endpoint).await && self.is_active()
    }

    /// 观察事件携带驱动签发域。缓存只用于旧的地址型业务调用，不能代替准入或认证。
    pub fn remember_endpoint(&self, endpoint: BleEndpoint) -> bool {
        if !self.is_active() || !self.connector.owns_endpoint(&endpoint) {
            return false;
        }
        let Some(address) = endpoint.address else { return true; };
        let mut observed = self.observed.lock();
        if !self.is_active() { return false; }
        if observed.len() >= 1024 && !observed.contains_key(&address) {
            if let Some(oldest) = observed.iter().min_by_key(|(_, (at, _))| *at).map(|(addr, _)| *addr) {
                observed.remove(&oldest);
            }
        }
        observed.insert(address, (Instant::now(), endpoint));
        true
    }

    pub fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
        if !self.is_active() { return None; }
        self.observed.lock().get(&address).map(|(_, endpoint)| endpoint.clone())
            .or_else(|| self.connector.endpoint_for_address(address))
            .filter(|endpoint| self.connector.owns_endpoint(endpoint))
    }

    /// 同一观察地址的物理到逻辑会话在整个运行代次内串行。
    /// 停止时尚未取得锁的任务失败退出；不同地址无需等待。
    pub async fn acquire(&self, address: BleAddress) -> Result<OwnedMutexGuard<()>> {
        let endpoint = self.endpoint_for_address(address)
            .ok_or_else(|| anyhow::anyhow!("本代次无可用 BLE 端点"))?;
        self.acquire_endpoint(&endpoint).await
    }

    pub async fn acquire_endpoint(&self, endpoint: &BleEndpoint) -> Result<OwnedMutexGuard<()>> {
        ensure!(self.connector.owns_endpoint(endpoint), "BLE 外设端点不属于当前驱动");
        ensure!(self.is_active(), "BLE 运行代次已结束");
        let key = endpoint.address.map(EndpointLockKey::Address)
            .unwrap_or_else(|| EndpointLockKey::Peripheral(endpoint.peripheral_id.clone()));
        let lock = self.locks.with(|locks| {
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(&key).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(AsyncMutex::new(()));
                    locks.insert(key, Arc::downgrade(&lock));
                    lock
                }
            }
        });
        let mut stopped = self.stopped.subscribe();
        let guard = tokio::select! {
            biased;
            _ = stopped.wait_for(|value| *value) => anyhow::bail!("BLE 运行代次已结束"),
            guard = lock.lock_owned() => guard,
        };
        ensure!(self.is_active(), "BLE 运行代次已结束");
        Ok(guard)
    }

    /// 连接前后均复核准入；返回的客户端只能在本代次内使用。
    /// 调用者在完整会话期间须持有 acquire 返回的锁守卫。
    pub async fn connect(
        &self,
        address: BleAddress,
        admission: ConnectionAdmission<'_>,
    ) -> Result<GattClient> {
        let endpoint = self.endpoint_for_address(address)
            .ok_or_else(|| anyhow::anyhow!("本代次无可用 BLE 端点"))?;
        self.connect_endpoint(endpoint, admission).await
    }

    /// 无地址的后端直接使用驱动签发的 opaque endpoint，并由 acquire_endpoint 串行。
    pub async fn connect_endpoint(
        &self,
        endpoint: BleEndpoint,
        admission: ConnectionAdmission<'_>,
    ) -> Result<GattClient> {
        let admitted = || self.is_active() && admission();
        let mut client = GattClient::connect_checked(self.connector.as_ref(), endpoint, &admitted).await?;
        if !self.remember_endpoint(client.endpoint.clone()) {
            client.invalidate_link();
            anyhow::bail!("BLE 实际端点不属于当前运行代次");
        }
        let accepted = self.links.with(|links| {
            if !self.is_active() {
                return false;
            }
            links.retain(|link| link.strong_count() > 0);
            links.push(client.bind_generation(self.stopped.subscribe()));
            true
        });
        if !accepted {
            client.invalidate_link();
            anyhow::bail!("BLE 运行代次已结束");
        }
        Ok(client)
    }

    /// 交互操作等待设备锁之前就登记，使后台调度能够让路。
    pub fn enter_interactive(&self) -> Result<InteractiveGattGuard> {
        ensure!(self.is_active(), "BLE 运行代次已结束");
        self.interactive.fetch_add(1, Ordering::AcqRel);
        self.interactive_notify.send_modify(|v| *v = v.wrapping_add(1));
        Ok(InteractiveGattGuard(self.interactive.clone()))
    }

    pub fn subscribe_interactive(&self) -> watch::Receiver<u64> {
        self.interactive_notify.subscribe()
    }

    /// 若当前已有交互任务等待或执行则立即返回，否则挂起直到下一次交互抢占进入。
    pub async fn wait_interactive(&self) {
        let mut rx = self.interactive_notify.subscribe();
        if self.is_interactive_pending() {
            return;
        }
        while rx.changed().await.is_ok() {
            if self.is_interactive_pending() {
                return;
            }
        }
        std::future::pending::<()>().await
    }

    pub fn is_interactive_pending(&self) -> bool {
        self.is_active() && self.interactive.load(Ordering::Acquire) > 0
    }

    /// 供后台 BLE 中心会话无锁感知交互式抢占的轻量探测句柄。
    pub(crate) fn interactive_probe(&self) -> InteractiveProbe {
        InteractiveProbe {
            interactive: Arc::clone(&self.interactive),
            stopped: self.stopped.subscribe(),
            notify: self.interactive_notify.subscribe(),
        }
    }
}

/// 后台 BLE 中心会话用于协作让路的交互抢占探针；无需持有管理器引用即可唤醒退出。
pub(crate) struct InteractiveProbe {
    interactive: Arc<AtomicUsize>,
    stopped: watch::Receiver<bool>,
    notify: watch::Receiver<u64>,
}

impl InteractiveProbe {
    pub(crate) fn is_pending(&self) -> bool {
        !*self.stopped.borrow() && self.interactive.load(Ordering::Acquire) > 0
    }

    /// 若当前已有交互任务等待或执行则立即返回，否则挂起直到下一次交互抢占进入。
    pub(crate) async fn wait(&mut self) {
        if self.is_pending() {
            return;
        }
        while self.notify.changed().await.is_ok() {
            if self.is_pending() {
                return;
            }
        }
        std::future::pending::<()>().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::BoxFuture;

    struct DummyConnector;
    impl GattConnector for DummyConnector {
        fn endpoint_for_address(&self, _: BleAddress) -> Option<BleEndpoint> { None }
        fn owns_endpoint(&self, _: &BleEndpoint) -> bool { false }
        fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn open<'a>(
            &'a self,
            _: BleEndpoint,
            _: ConnectionAdmission<'a>,
            _: &'a dyn crate::driver_api::BlePeerPolicy,
        ) -> BoxFuture<'a, Result<crate::driver_api::GattConnection>> {
            Box::pin(async { anyhow::bail!("fixture") })
        }
    }

    #[tokio::test]
    async fn enter_interactive_wakes_background_waiter_immediately() {
        let manager = Arc::new(BleSessionManager::new(Arc::new(DummyConnector)));
        let waiter_mgr = Arc::clone(&manager);
        let wait_task = tokio::spawn(async move {
            waiter_mgr.wait_interactive().await;
        });
        tokio::task::yield_now().await;
        assert!(!wait_task.is_finished());
        let guard = manager.enter_interactive().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), wait_task)
            .await
            .expect("wait_interactive 应在 enter_interactive 后立即返回")
            .unwrap();
        drop(guard);
        assert!(!manager.is_interactive_pending());
        manager.request_stop();
        assert!(manager.enter_interactive().is_err());
    }
}

impl Drop for BleSessionManager {
    fn drop(&mut self) {
        self.request_stop();
    }
}

/// 交互优先级计数只属于创建守卫的运行代次。
pub struct InteractiveGattGuard(Arc<AtomicUsize>);

impl Drop for InteractiveGattGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
