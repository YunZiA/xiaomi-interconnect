//! GATT 服务端中央设备注册表：订阅追踪、单连接有界 FIFO 写队列与空闲/LRU 淘汰。

use super::notify_queue::ResolvedNotifyTarget;
use crate::ble::objc_util::{
    CB_ATT_ERROR_SUCCESS, SendObj, cb_peer_identifier_bytes, gatt_error_to_cb_att_status,
};
use interconnect_core::driver_api::{
    BleAddressKind, BleEndpoint, BleEndpointScope, GattConnectionContext, GattConnectionId,
    GattNotificationTarget, GattPeripheralHandler, GattPeripheralLifetime, GattResult, GattUuid,
    GattWriteContext,
};
use objc2::runtime::AnyObject;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

/// 单连接 ATT 写请求有界 FIFO 队列容量。
pub(super) const WRITE_QUEUE_CAPACITY: usize = 64;
/// 未订阅任何特征的中央设备空闲淘汰 TTL。
pub(super) const CENTRAL_IDLE_TTL: Duration = Duration::from_secs(60);
/// 服务端同时追踪的中央设备数量上限。
pub(super) const MAX_TRACKED_CENTRALS: usize = 128;

pub(super) type CharKey = (GattUuid, GattUuid);

pub(super) struct ParsedWrite {
    pub(super) handler: Arc<dyn GattPeripheralHandler>,
    pub(super) ctx: GattWriteContext,
    pub(super) data: Vec<u8>,
}

/// 单次 ATT 写批次任务：由单连接串行消费者顺序执行并在完成后回复状态码。
pub(super) struct WriteBatchTask {
    pub(super) items: Vec<ParsedWrite>,
    pub(super) respond: Box<dyn FnOnce(isize) + Send>,
}

pub(super) struct RegisteredCharacteristic {
    pub(super) obj: SendObj,
    pub(super) handler: Arc<dyn GattPeripheralHandler>,
    pub(super) write_only_without_response: bool,
    pub(super) notification_capacity_hint: usize,
}

/// 单个已观察中央设备的活跃记录（含串行写队列发送端与最近活跃时间）。
pub(super) struct CentralEntry<O = SendObj> {
    pub(super) conn_id: GattConnectionId,
    pub(super) central_obj: O,
    pub(super) last_activity: Instant,
    pub(super) write_tx: mpsc::Sender<WriteBatchTask>,
}

/// 等待在释放注册锁之后执行断开通知与写队列关闭的已淘汰中央设备。
pub(super) struct RetiredCentral {
    pub(super) conn_id: GattConnectionId,
    /// 持有被淘汰连接的写队列发送端，在释放注册锁后再 drop 以干净终止消费任务。
    pub(super) _write_tx: mpsc::Sender<WriteBatchTask>,
}

pub(super) struct ServerRegistration<O = SendObj> {
    pub(super) lifetime: GattPeripheralLifetime,
    pub(super) endpoints: BleEndpointScope,
    pub(super) runtime: Handle,
    pub(super) characteristics: HashMap<CharKey, RegisteredCharacteristic>,
    /// 订阅追踪：`(service_uuid, char_uuid)` -> 已订阅的 `central_uuid` 集合。
    pub(super) subscriptions: HashMap<CharKey, HashSet<[u8; 16]>>,
    /// 活跃 `CBCentral` 缓存：`central_uuid` -> [`CentralEntry`]。
    pub(super) centrals: HashMap<[u8; 16], CentralEntry<O>>,
    /// 反向索引：`GattConnectionId` -> `central_uuid`。
    pub(super) conn_to_central: HashMap<GattConnectionId, [u8; 16]>,
}

impl<O> ServerRegistration<O> {
    /// 判断指定中央设备当前是否至少订阅了一个特征。
    pub(super) fn is_subscribed(&self, central_uuid: &[u8; 16]) -> bool {
        self.subscriptions
            .values()
            .any(|set| set.contains(central_uuid))
    }

    /// 判断指定中央设备当前是否订阅了目标特征。
    pub(super) fn is_subscribed_to(&self, key: CharKey, central_uuid: &[u8; 16]) -> bool {
        self.subscriptions
            .get(&key)
            .is_some_and(|set| set.contains(central_uuid))
    }

    /// 校验通知目标是否仍处于活跃连接且已订阅目标特征，并返回锁外使用的对象快照。
    pub(super) fn resolve_notification_target(
        &self,
        key: CharKey,
        target: &GattNotificationTarget,
    ) -> Option<ResolvedNotifyTarget<O>>
    where
        O: Clone,
    {
        match target {
            GattNotificationTarget::Connection(conn_id) => {
                let central_uuid = self.conn_to_central.get(conn_id)?;
                if !self.is_subscribed_to(key, central_uuid) {
                    return None;
                }
                let entry = self.centrals.get(central_uuid)?;
                if entry.conn_id != *conn_id {
                    return None;
                }
                Some(ResolvedNotifyTarget::Connection(entry.central_obj.clone()))
            }
            GattNotificationTarget::AllSubscribers => {
                let subscribed: Vec<O> = self
                    .subscriptions
                    .get(&key)
                    .map(|set| {
                        set.iter()
                            .filter_map(|u| self.centrals.get(u).map(|e| e.central_obj.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                if subscribed.is_empty() {
                    return None;
                }
                Some(ResolvedNotifyTarget::AllSubscribers(subscribed))
            }
        }
    }

    /// 轻量校验通知目标在当前注册状态下是否仍有效。
    pub(super) fn is_notification_target_valid(
        &self,
        key: CharKey,
        target: &GattNotificationTarget,
    ) -> bool {
        match target {
            GattNotificationTarget::Connection(conn_id) => self
                .conn_to_central
                .get(conn_id)
                .is_some_and(|central_uuid| {
                    self.is_subscribed_to(key, central_uuid)
                        && self
                            .centrals
                            .get(central_uuid)
                            .is_some_and(|entry| entry.conn_id == *conn_id)
                }),
            GattNotificationTarget::AllSubscribers => self
                .subscriptions
                .get(&key)
                .is_some_and(|set| set.iter().any(|u| self.centrals.contains_key(u))),
        }
    }

    /// 淘汰全部已超过空闲 TTL 且未订阅任何特征的中央设备。
    pub(super) fn retire_idle_unsubscribed(&mut self, now: Instant) -> Vec<RetiredCentral> {
        let expired: Vec<[u8; 16]> = self
            .centrals
            .iter()
            .filter(|(uuid, entry)| {
                !self.is_subscribed(uuid)
                    && now.saturating_duration_since(entry.last_activity) >= CENTRAL_IDLE_TTL
            })
            .map(|(uuid, _)| *uuid)
            .collect();
        let mut retired = Vec::with_capacity(expired.len());
        for uuid in expired {
            if let Some(entry) = self.centrals.remove(&uuid) {
                self.conn_to_central.remove(&entry.conn_id);
                retired.push(RetiredCentral {
                    conn_id: entry.conn_id,
                    _write_tx: entry.write_tx,
                });
            }
        }
        retired
    }

    /// 为即将接入的中央设备预清理超时与超容的未订阅连接，并签发端点与生命周期句柄。
    fn prepare_central_observation(
        &mut self,
        uuid_bytes: [u8; 16],
        now: Instant,
    ) -> (BleEndpoint, GattPeripheralLifetime, Vec<RetiredCentral>) {
        let mut retired = self.retire_idle_unsubscribed(now);

        // 新连接接入前若达到上限，优先淘汰最久未活跃的未订阅连接，为 lifetime 腾出槽位。
        if !self.centrals.contains_key(&uuid_bytes) {
            while self.centrals.len() >= MAX_TRACKED_CENTRALS {
                let Some(lru_uuid) = self
                    .centrals
                    .iter()
                    .filter(|(uuid, _)| !self.is_subscribed(uuid))
                    .min_by_key(|(_, entry)| entry.last_activity)
                    .map(|(uuid, _)| *uuid)
                else {
                    break;
                };
                if let Some(evicted) = self.centrals.remove(&lru_uuid) {
                    self.conn_to_central.remove(&evicted.conn_id);
                    retired.push(RetiredCentral {
                        conn_id: evicted.conn_id,
                        _write_tx: evicted.write_tx,
                    });
                }
            }
        }

        let endpoint = self
            .endpoints
            .issue(uuid_bytes.to_vec(), None, BleAddressKind::Unknown);
        (endpoint, self.lifetime.clone(), retired)
    }

    /// 在 `lifetime.observe_connection` 完成后登记或刷新中央设备条目与串行写队列。
    fn commit_central_observation(
        &mut self,
        uuid_bytes: [u8; 16],
        central_obj: O,
        ctx: GattConnectionContext,
        now: Instant,
    ) -> (GattConnectionContext, mpsc::Sender<WriteBatchTask>) {
        if let Some(entry) = self.centrals.get_mut(&uuid_bytes) {
            if entry.conn_id != ctx.id {
                self.conn_to_central.remove(&entry.conn_id);
                entry.conn_id = ctx.id.clone();
            }
            entry.central_obj = central_obj;
            entry.last_activity = now;
            if entry.write_tx.is_closed() {
                entry.write_tx = spawn_central_write_worker(
                    &self.runtime,
                    self.lifetime.clone(),
                    WRITE_QUEUE_CAPACITY,
                );
            }
            self.conn_to_central.insert(ctx.id.clone(), uuid_bytes);
            return (ctx, entry.write_tx.clone());
        }

        let write_tx = spawn_central_write_worker(
            &self.runtime,
            self.lifetime.clone(),
            WRITE_QUEUE_CAPACITY,
        );
        self.conn_to_central.insert(ctx.id.clone(), uuid_bytes);
        self.centrals.insert(
            uuid_bytes,
            CentralEntry {
                conn_id: ctx.id.clone(),
                central_obj,
                last_activity: now,
                write_tx: write_tx.clone(),
            },
        );
        (ctx, write_tx)
    }

    /// 清除全部中央设备映射并返回其写队列发送端，供锁外释放以关闭消费任务。
    pub(super) fn clear_centrals(&mut self) -> Vec<RetiredCentral> {
        self.conn_to_central.clear();
        self.subscriptions.clear();
        self.centrals
            .drain()
            .map(|(_, entry)| RetiredCentral {
                conn_id: entry.conn_id,
                _write_tx: entry.write_tx,
            })
            .collect()
    }
}

/// 为单个中央设备启动有界 FIFO 串行写消费任务，保证 ATT 写请求严格保序执行。
pub(super) fn spawn_central_write_worker(
    runtime: &Handle,
    lifetime: GattPeripheralLifetime,
    capacity: usize,
) -> mpsc::Sender<WriteBatchTask> {
    let (tx, mut rx) = mpsc::channel::<WriteBatchTask>(capacity);
    runtime.spawn(async move {
        while let Some(task) = rx.recv().await {
            let mut final_status = CB_ATT_ERROR_SUCCESS;
            for item in task.items {
                if let Err(err) = lifetime
                    .write(item.handler.as_ref(), &item.ctx, &item.data)
                    .await
                {
                    final_status = gatt_error_to_cb_att_status(err);
                    break;
                }
            }
            (task.respond)(final_status);
        }
    });
    tx
}

/// 尝试将写批次非阻塞入队；队列满或已关闭时返回原任务以便立即回复背压错误。
pub(super) fn enqueue_write_batch(
    tx: &mpsc::Sender<WriteBatchTask>,
    task: WriteBatchTask,
) -> std::result::Result<(), WriteBatchTask> {
    match tx.try_send(task) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(task))
        | Err(mpsc::error::TrySendError::Closed(task)) => Err(task),
    }
}

/// 在释放 `ServerRegistration` 锁后完成被淘汰连接的写队列关闭与断连回调。
pub(super) fn finalize_retired_centrals(
    lifetime: &GattPeripheralLifetime,
    retired: Vec<RetiredCentral>,
) {
    for item in retired {
        drop(item._write_tx);
        lifetime.disconnect(&item.conn_id);
    }
}

/// 在释放 `ServerRegistration` 锁的前提下完成空闲/LRU 淘汰、连接观察与登记，避免持锁回调 `lifetime`。
pub(super) fn observe_central_entry<O>(
    server_arc: &Mutex<ServerRegistration<O>>,
    uuid_bytes: [u8; 16],
    central_obj: O,
    handler: Arc<dyn GattPeripheralHandler>,
    now: Instant,
) -> GattResult<(GattConnectionContext, mpsc::Sender<WriteBatchTask>)> {
    let (endpoint, lifetime, retired) = {
        let mut reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
        reg.prepare_central_observation(uuid_bytes, now)
    };
    // 必须先释放注册锁并从 lifetime 断开被淘汰连接，再调用 observe_connection 以释放 128 连接槽位。
    finalize_retired_centrals(&lifetime, retired);

    let (ctx, _is_new) = lifetime.observe_connection(endpoint, handler)?;

    let mut reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
    Ok(reg.commit_central_observation(uuid_bytes, central_obj, ctx, now))
}

/// 将 `CBCentral` 映射到 `GattConnectionContext` 并维护本机订阅/连接索引与串行写队列。
///
/// # Safety
/// `central` 必须为空或指向外设角色 GCD 串行队列回调传入的有效 `CBCentral` 对象。
pub(super) unsafe fn observe_central(
    server_arc: &Mutex<ServerRegistration>,
    central: *mut AnyObject,
    handler: Arc<dyn GattPeripheralHandler>,
    now: Instant,
) -> GattResult<Option<(GattConnectionContext, mpsc::Sender<WriteBatchTask>)>> {
    if central.is_null() {
        return Ok(None);
    }
    // SAFETY: 由调用方保证 `central` 为有效 `CBCentral` 对象。
    let Some(uuid_bytes) = (unsafe { cb_peer_identifier_bytes(central) }) else {
        return Ok(None);
    };
    // SAFETY: 由调用方保证 `central` 为有效 `CBCentral`，按 Get Rule retain 后封装为 `SendObj`。
    let Some(central_obj) = (unsafe { SendObj::retain_ptr(central) }) else {
        return Ok(None);
    };
    observe_central_entry(server_arc, uuid_bytes, central_obj, handler, now).map(Some)
}

#[cfg(test)]
impl ServerRegistration<()> {
    pub(super) fn new_for_test(lifetime: GattPeripheralLifetime, runtime: Handle) -> Self {
        Self {
            lifetime,
            endpoints: BleEndpointScope::default(),
            runtime,
            characteristics: HashMap::new(),
            subscriptions: HashMap::new(),
            centrals: HashMap::new(),
            conn_to_central: HashMap::new(),
        }
    }
}
