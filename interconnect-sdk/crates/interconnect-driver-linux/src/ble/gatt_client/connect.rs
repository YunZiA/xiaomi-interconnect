//! BlueZ 的 Connect 独立于调用方的超时和抢占。每个适配器只跟踪一次原生建连，
//! 业务等待者可以离开，剩下的任务只收取结果，不重试、不认证、不操作共享连接。

use super::{Address, LeConnectMode};
use crate::ble::backend::{AddressType, ConnectError, DeviceChange, DiscoveryBackend, RemoteDevice};
use anyhow::{ensure, Result};
use interconnect_core::driver_api::{ConnectionAdmission, GattConnectPending};
use std::{sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout_at, Instant};
use tokio_stream::StreamExt;
use tracing::debug;

type Device = Arc<dyn RemoteDevice>;

/// 由驱动实例的建链锁保护。已连接端点的复用不占用控制器的建连槽。
pub(in crate::ble) struct Connector {
    pub(super) adapter: Arc<dyn DiscoveryBackend>,
    /// 调用方可能在独立的剪贴板线程上，原生请求应随驱动的运行时存活。
    runtime: tokio::runtime::Handle,
    pending: Option<Pending>,
}

struct Pending {
    address: Address,
    mode: LeConnectMode,
    started: Instant,
    seen_connecting: bool,
    deadline: Instant,
    reply: JoinHandle<Result<Device>>,
}

impl Pending {
    /// 仅在业务等待已结束、后续请求到来时核对。单次查不到地址不能证明连接已经结束。
    fn retired(&mut self, adapter: &dyn DiscoveryBackend) -> bool {
        let finished = self.reply.is_finished();
        if Instant::now() >= self.deadline {
            match adapter.le_initiating(self.address) {
                Some(true) => {
                    // 即使 D-Bus 的等待已超时，也不能覆盖内核明确报告的在途状态。
                    self.seen_connecting = true;
                    return false;
                }
                Some(false) if !finished && self.seen_connecting => {
                    debug!(elapsed_ms = self.started.elapsed().as_millis(), code = "timeout",
                        "BlueZ LE 内核建连已结束，释放未收到回包的等待任务");
                    return true;
                }
                _ => {}
            }
        }
        finished
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // 仅释放自己的 D-Bus 等待者。Device1.Disconnect 会拆掉其他使用者的连接。
        self.reply.abort();
    }
}

impl Connector {
    pub(in crate::ble) fn new(adapter: Arc<dyn DiscoveryBackend>) -> Self {
        Self { adapter, runtime: tokio::runtime::Handle::current(), pending: None }
    }

    pub(super) async fn connect(
        &mut self,
        device: &Device,
        mode: LeConnectMode,
        budget: Duration,
        backoffs: &[Duration],
        admitted: ConnectionAdmission<'_>,
    ) -> Result<Device> {
        let mut attempt = 0;
        loop {
            ensure!(admitted(), "BLE 候选端点已失效");
            if mode == LeConnectMode::Random {
                ensure!(device.address_type().await? == AddressType::LeRandom, "BLE 随机地址类型已变化");
                if device.is_connected().await? {
                    ensure!(admitted(), "BLE 连接准入已撤销");
                    return Ok(device.clone());
                }
            }
            ensure!(admitted(), "BLE 连接准入已撤销");
            let result = self.attempt(device, mode, budget, attempt).await;
            ensure!(admitted(), "BLE 连接准入已撤销");
            match result {
                Err(error) if mode == LeConnectMode::Random
                    && attempt < backoffs.len() && !error.is::<GattConnectPending>() => {
                    sleep(backoffs[attempt]).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    async fn attempt(
        &mut self,
        device: &Device,
        mode: LeConnectMode,
        budget: Duration,
        attempt: usize,
    ) -> Result<Device> {
        // 无等待者时结束的旧请求已记录结果。新请求只能按当前设备状态复用，不能交付旧句柄。
        if self.pending.as_mut().is_some_and(|p| p.retired(self.adapter.as_ref())) {
            self.pending = None;
        }
        let now = Instant::now();
        if let Some(pending) = &self.pending {
            if pending.address != device.address() || pending.mode != mode || now >= pending.deadline {
                debug!(code = "backpressure", "BlueZ LE 原生建连尚未结束，跳过重复请求");
                return Err(GattConnectPending.into());
            }
            debug!("BlueZ LE 继续等待同一端点的建连结果");
        } else {
            debug!(attempt, "BlueZ LE 发起建连");
            let deadline = now + budget;
            let mut request = Box::pin(connect_native(self.adapter.clone(), device.clone(), mode, now, deadline));
            // 在当前准入检查所在的轮次提交请求，避免任务被抢占后才首次调用 Connect。
            tokio::select! {
                biased;
                result = &mut request => return result,
                _ = std::future::ready(()) => {}
            }
            self.pending = Some(Pending {
                address: device.address(), mode, started: now, deadline, seen_connecting: false,
                reply: self.runtime.spawn(request),
            });
        }
        let pending = self.pending.as_mut().unwrap();
        // 等待 JoinHandle 的可变借用，业务超时或被抢占均不会遗失原请求。
        match timeout_at(pending.deadline.min(now + budget), &mut pending.reply).await {
            Ok(result) => {
                self.pending = None;
                result?
            }
            Err(_) => {
                pending.seen_connecting |= self.adapter.le_initiating(pending.address) == Some(true);
                debug!(elapsed_ms = now.elapsed().as_millis(), code = "timeout", "BlueZ LE 业务等待超时，保留原生请求");
                Err(GattConnectPending.into())
            }
        }
    }
}

async fn connect_native(
    adapter: Arc<dyn DiscoveryBackend>,
    device: Device,
    mode: LeConnectMode,
    start: Instant,
    deadline: Instant,
) -> Result<Device> {
    // Linux v7.0 的 L2CAP_CONN_TIMEOUT 为 40 秒。给总线回复和属性确认留出余量，
    // 避免无法读取控制器状态时占满绑定的 120 秒等待期限。
    let request = connect_bearer(adapter.as_ref(), device, mode, start, deadline);
    match timeout_at(start + Duration::from_secs(45), request).await {
        Ok(result) => result,
        Err(_) => {
            debug!(elapsed_ms = start.elapsed().as_millis(), code = "timeout", "BlueZ LE 系统调用未返回");
            Err(GattConnectPending.into())
        }
    }
}

async fn connect_bearer(
    adapter: &dyn DiscoveryBackend,
    device: Device,
    mode: LeConnectMode,
    start: Instant,
    deadline: Instant,
) -> Result<Device> {
    let result = match mode {
        LeConnectMode::Random => device.connect().await.map(|()| device.clone()),
        LeConnectMode::Public => adapter.connect_public_le(device.address()).await,
    };
    let link = match result {
        Ok(link) => {
            if mode == LeConnectMode::Random {
                ensure!(link.is_connected().await?, "BlueZ LE 返回后设备仍未连接");
            }
            link
        }
        Err(error) => {
            let reason = ConnectError::classify(&error);
            reason.record(start.elapsed().as_millis());
            if reason == ConnectError::ReplyTimeout {
                return Err(GattConnectPending.into());
            }
            if reason == ConnectError::InProgress {
                // 其他调用者的 Connect 没有可供本驱动接管的回包。双模设备的 Connected 不能证明 LE。
                if mode == LeConnectMode::Public || !matches!(
                    timeout_at(deadline, wait_for_connection(&device)).await, Ok(Ok(true))
                ) {
                    return Err(GattConnectPending.into());
                }
            } else if mode == LeConnectMode::Public || !device.is_connected().await.unwrap_or(false) {
                anyhow::bail!("BlueZ LE 建连失败（{reason:?}）");
            }
            device.clone()
        }
    };
    debug!(elapsed_ms = start.elapsed().as_millis(), "BlueZ LE 物理连接已建立");
    Ok(link)
}

async fn wait_for_connection(device: &Device) -> Result<bool> {
    // 先订阅再取快照，覆盖 InProgress 回包到开始等待之间已经建立连接的情况。
    let mut events = device.events().await?;
    if device.is_connected().await? {
        return Ok(true);
    }
    while let Some(event) = events.next().await {
        if let DeviceChange::Connected(connected) = event {
            return Ok(connected);
        }
    }
    Ok(false)
}
