//! CoreBluetooth 外设角色（`CBPeripheralManager`）与 GATT 服务端实现。
//!
//! 职责包括：
//! - 维护共享的 `CBPeripheralManager` 与 GCD 串行队列（供广播与 GATT Server 共用）；
//! - 注册 `CBMutableService` 与 `CBMutableCharacteristic`；
//! - 将 `didReceiveReadRequest:` / `didReceiveWriteRequests:` 与订阅事件接入 [`GattPeripheralLifetime`]；
//! - 通过 `updateValue:forCharacteristic:onSubscribedCentrals:` 与
//!   `peripheralManagerIsReadyToUpdateSubscribers:` 实现支持单连接定向与背压续传的通知循环。

use super::objc_util::{
    CB_ATT_ERROR_REQUEST_NOT_SUPPORTED, CB_ATT_ERROR_SUCCESS, CB_ATT_ERROR_UNLIKELY_ERROR,
    CB_MANAGER_STATE_POWERED_OFF, CB_MANAGER_STATE_POWERED_ON, CB_MANAGER_STATE_RESETTING,
    CB_MANAGER_STATE_UNAUTHORIZED, CB_MANAGER_STATE_UNKNOWN, CB_MANAGER_STATE_UNSUPPORTED,
    CB_PERM_READABLE, CB_PERM_WRITEABLE, CB_PROP_NOTIFY, CB_PROP_READ, CB_PROP_WRITE,
    CB_PROP_WRITE_WITHOUT_RESPONSE, KEY_ADV_LOCAL_NAME, KEY_ADV_SERVICE_UUIDS,
    KEY_INIT_SHOW_POWER_ALERT, SendObj, cbuuid_from_uuid, cbuuid_to_uuid,
    gatt_error_to_cb_att_status, nsarray_from_objects, nsdata_from_bytes, nsdata_to_vec,
    nsdictionary_from_pairs, nserror_description, nsnumber_from_bool, nsstring, nsuuid_to_bytes,
    slice_read_offset,
};
use anyhow::{Result, bail};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use interconnect_core::driver_api::{
    BleAddressKind, BleEndpoint, BleEndpointScope, BoxFuture, GattConnectionContext,
    GattConnectionId, GattNotification, GattNotificationTarget, GattNotifyMode,
    GattPeripheralHandler, GattPeripheralLifetime, GattPeripheralNotifier, GattPeripheralSession,
    GattReadContext, GattReadMode, GattRequestError, GattResult, GattServiceConfig, GattUuid,
    GattWriteContext, GattWriteKind, compute_notification_capacity,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use std::collections::{HashMap, HashSet};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

const PM_STATE_TIMEOUT: Duration = Duration::from_secs(5);
const PM_OP_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFY_BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(5);
/// 单连接 ATT 写请求有界 FIFO 队列容量。
const WRITE_QUEUE_CAPACITY: usize = 64;
/// 未订阅任何特征的中央设备空闲淘汰 TTL。
const CENTRAL_IDLE_TTL: Duration = Duration::from_secs(60);
/// 通知循环中定期巡检未订阅空闲连接的间隔。
const CENTRAL_SWEEP_INTERVAL: Duration = Duration::from_secs(15);
/// 服务端同时追踪的中央设备数量上限。
const MAX_TRACKED_CENTRALS: usize = 128;

type CharKey = (GattUuid, GattUuid);

struct ParsedWrite {
    handler: Arc<dyn GattPeripheralHandler>,
    ctx: GattWriteContext,
    data: Vec<u8>,
}

/// 单次 ATT 写批次任务：由单连接串行消费者顺序执行并在完成后回复状态码。
struct WriteBatchTask {
    items: Vec<ParsedWrite>,
    respond: Box<dyn FnOnce(isize) + Send>,
}

struct RegisteredCharacteristic {
    obj: SendObj,
    handler: Arc<dyn GattPeripheralHandler>,
    write_only_without_response: bool,
    notification_capacity_hint: usize,
}

/// 单个已观察中央设备的活跃记录（含串行写队列发送端与最近活跃时间）。
struct CentralEntry<O = SendObj> {
    conn_id: GattConnectionId,
    central_obj: O,
    last_activity: Instant,
    write_tx: mpsc::Sender<WriteBatchTask>,
}

/// 等待在释放注册锁之后执行断开通知与写队列关闭的已淘汰中央设备。
struct RetiredCentral {
    conn_id: GattConnectionId,
    /// 持有被淘汰连接的写队列发送端，在释放注册锁后再 drop 以干净终止消费任务。
    _write_tx: mpsc::Sender<WriteBatchTask>,
}

struct ServerRegistration<O = SendObj> {
    lifetime: GattPeripheralLifetime,
    endpoints: BleEndpointScope,
    runtime: Handle,
    characteristics: HashMap<CharKey, RegisteredCharacteristic>,
    /// 订阅追踪：`(service_uuid, char_uuid)` -> 已订阅的 `central_uuid` 集合。
    subscriptions: HashMap<CharKey, HashSet<[u8; 16]>>,
    /// 活跃 `CBCentral` 缓存：`central_uuid` -> [`CentralEntry`]。
    centrals: HashMap<[u8; 16], CentralEntry<O>>,
    /// 反向索引：`GattConnectionId` -> `central_uuid`。
    conn_to_central: HashMap<GattConnectionId, [u8; 16]>,
}

/// 已校验有效的通知发送目标快照（锁内克隆，锁外派发至 CoreBluetooth 队列）。
enum ResolvedNotifyTarget<O> {
    Connection(O),
    AllSubscribers(Vec<O>),
}

impl<O> ServerRegistration<O> {
    /// 判断指定中央设备当前是否至少订阅了一个特征。
    fn is_subscribed(&self, central_uuid: &[u8; 16]) -> bool {
        self.subscriptions
            .values()
            .any(|set| set.contains(central_uuid))
    }

    /// 判断指定中央设备当前是否订阅了目标特征。
    fn is_subscribed_to(&self, key: CharKey, central_uuid: &[u8; 16]) -> bool {
        self.subscriptions
            .get(&key)
            .is_some_and(|set| set.contains(central_uuid))
    }

    /// 校验通知目标是否仍处于活跃连接且已订阅目标特征，并返回锁外使用的对象快照。
    fn resolve_notification_target(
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
    fn is_notification_target_valid(&self, key: CharKey, target: &GattNotificationTarget) -> bool {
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
    fn retire_idle_unsubscribed(&mut self, now: Instant) -> Vec<RetiredCentral> {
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
    fn clear_centrals(&mut self) -> Vec<RetiredCentral> {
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
fn spawn_central_write_worker(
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
fn enqueue_write_batch(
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
fn finalize_retired_centrals(lifetime: &GattPeripheralLifetime, retired: Vec<RetiredCentral>) {
    for item in retired {
        drop(item._write_tx);
        lifetime.disconnect(&item.conn_id);
    }
}

/// 在释放 `ServerRegistration` 锁的前提下完成空闲/LRU 淘汰、连接观察与登记，避免持锁回调 `lifetime`。
fn observe_central_entry<O>(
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

struct PeripheralManagerInner {
    add_service_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    adv_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    server: Option<Arc<Mutex<ServerRegistration>>>,
}

struct PeripheralManagerShared {
    state_tx: watch::Sender<isize>,
    ready_to_update: Arc<Notify>,
    /// 订阅集合或活跃连接变化时唤醒等待中的背压重试与分片延时。
    subscription_changed: Arc<Notify>,
    /// 反向弱引用外设上下文，供异步写应答派发回外设串行 GCD 队列而不形成 `Arc` 引用环。
    context: OnceLock<Weak<PeripheralManagerContext>>,
    inner: Mutex<PeripheralManagerInner>,
}

impl PeripheralManagerShared {
    fn new() -> Self {
        let (state_tx, _) = watch::channel(CB_MANAGER_STATE_UNKNOWN);
        Self {
            state_tx,
            ready_to_update: Arc::new(Notify::new()),
            subscription_changed: Arc::new(Notify::new()),
            context: OnceLock::new(),
            inner: Mutex::new(PeripheralManagerInner {
                add_service_waiter: None,
                adv_waiter: None,
                server: None,
            }),
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Arc<PeripheralManagerShared>]
    struct PeripheralManagerDelegate;

    impl PeripheralManagerDelegate {
        #[unsafe(method(peripheralManagerDidUpdateState:))]
        fn did_update_state(&self, peripheral: *mut AnyObject) {
            if peripheral.is_null() {
                return;
            }
            let state: isize = unsafe { msg_send![peripheral, state] };
            self.ivars().state_tx.send_replace(state);
        }

        #[unsafe(method(peripheralManager:didAddService:error:))]
        fn did_add_service(
            &self,
            _peripheral: *mut AnyObject,
            _service: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { nserror_description(error) })
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add_service_waiter
                .take();
            if let Some(tx) = waiter {
                let _ = tx.send(result);
            }
        }

        #[unsafe(method(peripheralManagerDidStartAdvertising:error:))]
        fn did_start_advertising(&self, _peripheral: *mut AnyObject, error: *mut AnyObject) {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { nserror_description(error) })
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .adv_waiter
                .take();
            if let Some(tx) = waiter {
                let _ = tx.send(result);
            }
        }

        #[unsafe(method(peripheralManager:didReceiveReadRequest:))]
        fn did_receive_read_request(
            &self,
            peripheral: *mut AnyObject,
            request: *mut AnyObject,
        ) {
            if peripheral.is_null() || request.is_null() {
                return;
            }
            autoreleasepool(|_| {
                let server_arc = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .server
                    .clone();
                let Some(server_arc) = server_arc else {
                    let _: () = unsafe {
                        msg_send![peripheral, respondToRequest: request, withResult: CB_ATT_ERROR_REQUEST_NOT_SUPPORTED]
                    };
                    return;
                };

                let characteristic: *const AnyObject = unsafe { msg_send![request, characteristic] };
                let Some((service_uuid, char_uuid)) = extract_char_uuids(characteristic) else {
                    let _: () = unsafe {
                        msg_send![peripheral, respondToRequest: request, withResult: CB_ATT_ERROR_REQUEST_NOT_SUPPORTED]
                    };
                    return;
                };
                let offset: usize = unsafe { msg_send![request, offset] };
                let central: *mut AnyObject = unsafe { msg_send![request, central] };

                let (lifetime, handler) = {
                    let reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(ch) = reg.characteristics.get(&(service_uuid, char_uuid)) else {
                        drop(reg);
                        let _: () = unsafe {
                            msg_send![peripheral, respondToRequest: request, withResult: CB_ATT_ERROR_REQUEST_NOT_SUPPORTED]
                        };
                        return;
                    };
                    (reg.lifetime.clone(), ch.handler.clone())
                };

                let connection = match observe_central(
                    &server_arc,
                    central,
                    handler.clone(),
                    Instant::now(),
                ) {
                    Ok(conn) => conn.map(|(ctx, _)| ctx),
                    Err(err) => {
                        let status = gatt_error_to_cb_att_status(err);
                        let _: () = unsafe {
                            msg_send![peripheral, respondToRequest: request, withResult: status]
                        };
                        return;
                    }
                };
                let ctx = GattReadContext {
                    connection,
                    service_uuid,
                    characteristic_uuid: char_uuid,
                    offset,
                };
                match lifetime
                    .read(handler.as_ref(), &ctx)
                    .and_then(|value| slice_read_offset(&value, offset))
                {
                    Ok(sliced) => {
                        let data = nsdata_from_bytes(&sliced);
                        let _: () = unsafe { msg_send![request, setValue: &*data] };
                        let _: () = unsafe {
                            msg_send![peripheral, respondToRequest: request, withResult: CB_ATT_ERROR_SUCCESS]
                        };
                    }
                    Err(err) => {
                        let status = gatt_error_to_cb_att_status(err);
                        let _: () = unsafe {
                            msg_send![peripheral, respondToRequest: request, withResult: status]
                        };
                    }
                }
            });
        }

        #[unsafe(method(peripheralManager:didReceiveWriteRequests:))]
        fn did_receive_write_requests(
            &self,
            peripheral: *mut AnyObject,
            requests: *mut AnyObject,
        ) {
            if peripheral.is_null() || requests.is_null() {
                return;
            }
            autoreleasepool(|_| {
                let count: usize = unsafe { msg_send![requests, count] };
                if count == 0 {
                    return;
                }
                let first_request: *mut AnyObject =
                    unsafe { msg_send![requests, objectAtIndex: 0usize] };
                let Some(first_req_obj) = (unsafe { SendObj::retain_ptr(first_request) }) else {
                    return;
                };
                let pm_weak = self.ivars().context.get().cloned();

                let server_arc = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .server
                    .clone();
                let Some(server_arc) = server_arc else {
                    let _: () = unsafe {
                        msg_send![peripheral, respondToRequest: first_request, withResult: CB_ATT_ERROR_REQUEST_NOT_SUPPORTED]
                    };
                    return;
                };

                // 先在同步回调中把全部写请求解析为纯 Rust 数据，避免跨异步边界持有临时 ObjC 指针。
                let mut parsed = Vec::with_capacity(count);
                let mut batch_write_tx: Option<mpsc::Sender<WriteBatchTask>> = None;
                let mut early_status: Option<isize> = None;
                let now = Instant::now();
                let lifetime = server_arc
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .lifetime
                    .clone();

                for idx in 0..count {
                    let req: *mut AnyObject =
                        unsafe { msg_send![requests, objectAtIndex: idx] };
                    if req.is_null() {
                        continue;
                    }
                    let characteristic: *const AnyObject =
                        unsafe { msg_send![req, characteristic] };
                    let Some((service_uuid, char_uuid)) = extract_char_uuids(characteristic) else {
                        early_status = Some(CB_ATT_ERROR_REQUEST_NOT_SUPPORTED);
                        break;
                    };
                    let (handler, kind) = {
                        let reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(ch) = reg.characteristics.get(&(service_uuid, char_uuid)) else {
                            early_status = Some(CB_ATT_ERROR_REQUEST_NOT_SUPPORTED);
                            break;
                        };
                        let kind = if ch.write_only_without_response {
                            GattWriteKind::WithoutResponse
                        } else {
                            GattWriteKind::WithResponse
                        };
                        (ch.handler.clone(), kind)
                    };
                    let offset: usize = unsafe { msg_send![req, offset] };
                    let central: *mut AnyObject = unsafe { msg_send![req, central] };
                    let (connection, write_tx) =
                        match observe_central(&server_arc, central, handler.clone(), now) {
                            Ok(Some(pair)) => pair,
                            Ok(None) => {
                                early_status = Some(CB_ATT_ERROR_UNLIKELY_ERROR);
                                break;
                            }
                            Err(err) => {
                                early_status = Some(gatt_error_to_cb_att_status(err));
                                break;
                            }
                        };
                    if batch_write_tx.is_none() {
                        batch_write_tx = Some(write_tx);
                    }
                    let value_obj: *const AnyObject = unsafe { msg_send![req, value] };
                    let data = unsafe { nsdata_to_vec(value_obj) };
                    let notifier = lifetime.notifier(&connection.id);
                    parsed.push(ParsedWrite {
                        handler,
                        ctx: GattWriteContext {
                            connection,
                            service_uuid,
                            characteristic_uuid: char_uuid,
                            kind,
                            offset,
                            notifier,
                        },
                        data,
                    });
                }

                if let Some(status) = early_status {
                    let _: () = unsafe {
                        msg_send![peripheral, respondToRequest: first_request, withResult: status]
                    };
                    return;
                }

                let Some(write_tx) = batch_write_tx else {
                    let _: () = unsafe {
                        msg_send![peripheral, respondToRequest: first_request, withResult: CB_ATT_ERROR_SUCCESS]
                    };
                    return;
                };

                // 投递至该连接专属的有界串行写队列；应答统一经外设串行 GCD 队列派发，
                // 避免在 Tokio worker 上直接调用 CoreBluetooth 对象或在池外析构 `CBATTRequest`。
                let task = WriteBatchTask {
                    items: parsed,
                    respond: Box::new(move |status| {
                        if let Some(pm) = pm_weak.and_then(|weak| weak.upgrade()) {
                            pm.exec_async_on_queue(move |manager| {
                                let _: () = unsafe {
                                    msg_send![
                                        manager,
                                        respondToRequest: first_req_obj.as_ref(),
                                        withResult: status
                                    ]
                                };
                                drop(first_req_obj);
                            });
                        }
                    }),
                };
                if let Err(task) = enqueue_write_batch(&write_tx, task) {
                    (task.respond)(CB_ATT_ERROR_UNLIKELY_ERROR);
                }
            });
        }

        #[unsafe(method(peripheralManager:central:didSubscribeToCharacteristic:))]
        fn did_subscribe_to_characteristic(
            &self,
            _peripheral: *mut AnyObject,
            central: *mut AnyObject,
            characteristic: *mut AnyObject,
        ) {
            if central.is_null() || characteristic.is_null() {
                return;
            }
            autoreleasepool(|_| {
                let server_arc = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .server
                    .clone();
                let Some(server_arc) = server_arc else {
                    return;
                };
                let Some(key) = extract_char_uuids(characteristic) else {
                    return;
                };
                let identifier: *const AnyObject = unsafe { msg_send![central, identifier] };
                let Some(central_uuid) = (unsafe { nsuuid_to_bytes(identifier) }) else {
                    return;
                };

                let handler = {
                    let reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(handler) = reg.characteristics.get(&key).map(|c| c.handler.clone())
                    else {
                        return;
                    };
                    handler
                };
                if matches!(
                    observe_central(&server_arc, central, handler, Instant::now()),
                    Ok(Some(_))
                ) {
                    let mut reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
                    reg.subscriptions
                        .entry(key)
                        .or_default()
                        .insert(central_uuid);
                }
            });
        }

        #[unsafe(method(peripheralManager:central:didUnsubscribeFromCharacteristic:))]
        fn did_unsubscribe_from_characteristic(
            &self,
            _peripheral: *mut AnyObject,
            central: *mut AnyObject,
            characteristic: *mut AnyObject,
        ) {
            if central.is_null() || characteristic.is_null() {
                return;
            }
            autoreleasepool(|_| {
                let server_arc = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .server
                    .clone();
                let Some(server_arc) = server_arc else {
                    return;
                };
                let Some(key) = extract_char_uuids(characteristic) else {
                    return;
                };
                let identifier: *const AnyObject = unsafe { msg_send![central, identifier] };
                let Some(central_uuid) = (unsafe { nsuuid_to_bytes(identifier) }) else {
                    return;
                };

                let disconnect_item = {
                    let mut reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(set) = reg.subscriptions.get_mut(&key) {
                        set.remove(&central_uuid);
                    }
                    if !reg.is_subscribed(&central_uuid) {
                        if let Some(entry) = reg.centrals.remove(&central_uuid) {
                            reg.conn_to_central.remove(&entry.conn_id);
                            Some((
                                reg.lifetime.clone(),
                                RetiredCentral {
                                    conn_id: entry.conn_id,
                                    _write_tx: entry.write_tx,
                                },
                            ))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some((lifetime, retired)) = disconnect_item {
                    finalize_retired_centrals(&lifetime, vec![retired]);
                }
                self.ivars().subscription_changed.notify_waiters();
            });
        }

        #[unsafe(method(peripheralManagerIsReadyToUpdateSubscribers:))]
        fn is_ready_to_update_subscribers(&self, _peripheral: *mut AnyObject) {
            self.ivars().ready_to_update.notify_waiters();
        }
    }
);

/// 从 `CBCharacteristic` 提取 `(service_uuid, characteristic_uuid)`。
fn extract_char_uuids(characteristic: *const AnyObject) -> Option<CharKey> {
    if characteristic.is_null() {
        return None;
    }
    let char_cbuuid: *const AnyObject = unsafe { msg_send![characteristic, UUID] };
    let char_uuid = unsafe { cbuuid_to_uuid(char_cbuuid) }?.as_u128();
    let service: *const AnyObject = unsafe { msg_send![characteristic, service] };
    if service.is_null() {
        return None;
    }
    let svc_cbuuid: *const AnyObject = unsafe { msg_send![service, UUID] };
    let svc_uuid = unsafe { cbuuid_to_uuid(svc_cbuuid) }?.as_u128();
    Some((svc_uuid, char_uuid))
}

/// 将 `CBCentral` 映射到 `GattConnectionContext` 并维护本机订阅/连接索引与串行写队列。
fn observe_central(
    server_arc: &Mutex<ServerRegistration>,
    central: *mut AnyObject,
    handler: Arc<dyn GattPeripheralHandler>,
    now: Instant,
) -> GattResult<Option<(GattConnectionContext, mpsc::Sender<WriteBatchTask>)>> {
    if central.is_null() {
        return Ok(None);
    }
    let identifier: *const AnyObject = unsafe { msg_send![central, identifier] };
    let Some(uuid_bytes) = (unsafe { nsuuid_to_bytes(identifier) }) else {
        return Ok(None);
    };
    let Some(central_obj) = (unsafe { SendObj::retain_ptr(central) }) else {
        return Ok(None);
    };
    observe_central_entry(server_arc, uuid_bytes, central_obj, handler, now).map(Some)
}

/// 共享的 CoreBluetooth 外设角色上下文（供广播会话与 GATT 服务端共用）。
pub(crate) struct PeripheralManagerContext {
    queue: DispatchRetained<DispatchQueue>,
    manager: SendObj,
    _delegate: SendObj,
    shared: Arc<PeripheralManagerShared>,
}

impl PeripheralManagerContext {
    /// 创建独立 GCD 串行队列并初始化 `CBPeripheralManager`。
    pub(crate) fn new() -> Result<Arc<Self>> {
        let shared = Arc::new(PeripheralManagerShared::new());
        let queue = DispatchQueue::new(
            "com.xiaomi.interconnect.ble.peripheral",
            DispatchQueueAttr::SERIAL,
        );

        let (manager, delegate) = autoreleasepool(|_| -> Result<(SendObj, SendObj)> {
            let this = PeripheralManagerDelegate::alloc().set_ivars(shared.clone());
            let delegate: Retained<PeripheralManagerDelegate> =
                unsafe { msg_send![super(this), init] };
            let delegate_obj = SendObj::new(unsafe { Retained::cast_unchecked(delegate) });

            let key = nsstring(KEY_INIT_SHOW_POWER_ALERT);
            let value = nsnumber_from_bool(false);
            let options = nsdictionary_from_pairs(&[(&*key, &*value)]);

            let cls = AnyClass::get(c"CBPeripheralManager")
                .ok_or_else(|| anyhow::anyhow!("CoreBluetooth CBPeripheralManager 类不可用"))?;
            let manager: Option<Retained<AnyObject>> = unsafe {
                let alloc: *mut AnyObject = msg_send![cls, alloc];
                let raw: *mut AnyObject = msg_send![
                    alloc,
                    initWithDelegate: delegate_obj.as_ref(),
                    queue: &*queue,
                    options: &*options
                ];
                Retained::from_raw(raw)
            };
            let manager =
                manager.ok_or_else(|| anyhow::anyhow!("初始化 CBPeripheralManager 失败"))?;
            Ok((SendObj::new(manager), delegate_obj))
        })?;

        let ctx = Arc::new(Self {
            queue,
            manager,
            _delegate: delegate,
            shared,
        });
        let _ = ctx.shared.context.set(Arc::downgrade(&ctx));
        Ok(ctx)
    }

    /// 等待 `CBPeripheralManager` 进入 `PoweredOn` 状态。
    pub(crate) async fn wait_powered_on(&self) -> Result<()> {
        let mut rx = self.shared.state_tx.subscribe();
        let settled = |s: isize| s != CB_MANAGER_STATE_UNKNOWN && s != CB_MANAGER_STATE_RESETTING;
        let state = {
            let current = *rx.borrow_and_update();
            if settled(current) {
                current
            } else {
                let _ = tokio::time::timeout(PM_STATE_TIMEOUT, rx.wait_for(|&s| settled(s))).await;
                *rx.borrow()
            }
        };
        match state {
            CB_MANAGER_STATE_POWERED_ON => Ok(()),
            CB_MANAGER_STATE_UNSUPPORTED => bail!("本机不支持 BLE 外设角色"),
            CB_MANAGER_STATE_UNAUTHORIZED => bail!("应用未获得 macOS 蓝牙外设权限"),
            CB_MANAGER_STATE_POWERED_OFF => bail!("蓝牙无线电已关闭"),
            other => bail!("CBPeripheralManager 状态未就绪: {other}"),
        }
    }

    /// 在外设角色专属 GCD 串行队列上同步执行闭包。
    pub(crate) fn exec_on_queue<R: Send>(&self, f: impl FnOnce(&AnyObject) -> R + Send) -> R {
        let manager = self.manager.clone();
        let mut out = None;
        self.queue.exec_sync(|| {
            out = Some(autoreleasepool(|_| f(manager.as_ref())));
        });
        out.expect("GCD 同步队列回调应执行完成")
    }

    /// 在外设角色专属 GCD 串行队列上异步派发闭包，避免在 Tokio worker 上直接操作 CoreBluetooth 对象。
    pub(crate) fn exec_async_on_queue(&self, f: impl FnOnce(&AnyObject) + Send + 'static) {
        let manager = self.manager.clone();
        self.queue.exec_async(move || {
            autoreleasepool(|_| f(manager.as_ref()));
        });
    }

    /// 启动仅包含服务 UUID（与可选本地名）的可连接广播。
    pub(crate) async fn start_advertising(
        &self,
        service_uuids: &[Uuid],
        local_name: Option<&str>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = guard.adv_waiter.replace(tx) {
                let _ = old.send(Err("已被新的广播请求取代".to_string()));
            }
        }
        let uuids = service_uuids.to_vec();
        let name = local_name.map(str::to_owned);
        self.exec_on_queue(move |manager| {
            let cbuuids: Vec<Retained<AnyObject>> =
                uuids.iter().map(|u| cbuuid_from_uuid(*u)).collect();
            let refs: Vec<&AnyObject> = cbuuids.iter().map(|u| &**u).collect();
            let svc_array = nsarray_from_objects(&refs);
            let svc_key = nsstring(KEY_ADV_SERVICE_UUIDS);

            let dict = if let Some(ref local_name) = name {
                let name_key = nsstring(KEY_ADV_LOCAL_NAME);
                let name_val = nsstring(local_name);
                nsdictionary_from_pairs(&[(&*svc_key, &*svc_array), (&*name_key, &*name_val)])
            } else {
                nsdictionary_from_pairs(&[(&*svc_key, &*svc_array)])
            };
            let _: () = unsafe { msg_send![manager, startAdvertising: &*dict] };
        });
        match tokio::time::timeout(PM_OP_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => bail!("CoreBluetooth 启动广播失败: {err}"),
            Ok(Err(_)) => bail!("CoreBluetooth 启动广播等待通道已关闭"),
            Err(_) => bail!("CoreBluetooth 启动广播超时"),
        }
    }

    /// 停止当前外设广播。
    pub(crate) fn stop_advertising(&self) {
        self.exec_on_queue(|manager| {
            let _: () = unsafe { msg_send![manager, stopAdvertising] };
        });
    }

    async fn add_service(&self, service: SendObj) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.add_service_waiter = Some(tx);
        }
        self.exec_on_queue(move |manager| {
            let _: () = unsafe { msg_send![manager, addService: service.as_ref()] };
        });
        match tokio::time::timeout(PM_OP_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => bail!("CoreBluetooth 注册 GATT 服务失败: {err}"),
            Ok(Err(_)) => bail!("CoreBluetooth 注册 GATT 服务等待通道已关闭"),
            Err(_) => bail!("CoreBluetooth 注册 GATT 服务超时"),
        }
    }
}

impl Drop for PeripheralManagerContext {
    fn drop(&mut self) {
        // 析构前在外设专属串行队列内先摘除委托，消除销毁窗口期的回调竞态。
        let manager = self.manager.clone();
        self.queue.exec_sync(move || {
            autoreleasepool(|_| {
                let nil: *const AnyObject = ptr::null();
                let _: () = unsafe { msg_send![manager.as_ref(), setDelegate: nil] };
            });
        });
    }
}

/// 正在运行的 macOS CoreBluetooth GATT 服务端会话。
pub(crate) struct MacosGattServer {
    pm: Arc<PeripheralManagerContext>,
    lifetime: GattPeripheralLifetime,
    known_notify_chars: HashSet<CharKey>,
    notify_tx: Option<mpsc::Sender<Vec<GattNotification>>>,
    worker: Option<JoinHandle<()>>,
    advertising_started: bool,
}

impl MacosGattServer {
    /// 校验配置、构建并注册 CoreBluetooth GATT 服务，同时启动定向通知发送循环。
    pub(crate) async fn start(
        pm: Arc<PeripheralManagerContext>,
        endpoints: BleEndpointScope,
        config: GattServiceConfig,
    ) -> Result<Self> {
        config.validate()?;
        pm.wait_powered_on().await?;

        let lifetime = GattPeripheralLifetime::default();
        let runtime = Handle::current();
        let mut characteristics = HashMap::new();
        let mut known_notify_chars = HashSet::new();
        let mut services_to_add = Vec::new();
        let mut advertise_service_uuid = None;
        let mut queue_capacity: usize = 32;

        for service_def in &config.services {
            let mut char_objs = Vec::with_capacity(service_def.characteristics.len());
            for ch_def in &service_def.characteristics {
                let mut props: usize = 0;
                let mut perms: usize = 0;
                if ch_def.read != GattReadMode::None {
                    props |= CB_PROP_READ;
                    perms |= CB_PERM_READABLE;
                }
                if ch_def.write {
                    props |= CB_PROP_WRITE;
                    perms |= CB_PERM_WRITEABLE;
                }
                if ch_def.write_without_response {
                    props |= CB_PROP_WRITE_WITHOUT_RESPONSE;
                    perms |= CB_PERM_WRITEABLE;
                }
                if ch_def.notify != GattNotifyMode::None {
                    props |= CB_PROP_NOTIFY;
                }
                if ch_def.notify == GattNotifyMode::Managed {
                    known_notify_chars.insert((service_def.uuid, ch_def.uuid));
                    queue_capacity = queue_capacity.max(ch_def.notification_queue_capacity);
                }

                let ch_obj = create_mutable_characteristic(ch_def.uuid, props, perms)?;
                characteristics.insert(
                    (service_def.uuid, ch_def.uuid),
                    RegisteredCharacteristic {
                        obj: ch_obj.clone(),
                        handler: service_def.handler.clone(),
                        write_only_without_response: ch_def.write_without_response && !ch_def.write,
                        notification_capacity_hint: ch_def.notification_capacity_hint,
                    },
                );
                char_objs.push(ch_obj);
            }
            let svc_obj = create_mutable_service(service_def.uuid, service_def.primary, &char_objs)?;
            services_to_add.push(svc_obj);
            if service_def.advertise_connectable {
                advertise_service_uuid = Some(Uuid::from_u128(service_def.uuid));
            }
        }

        let registration = Arc::new(Mutex::new(ServerRegistration {
            lifetime: lifetime.clone(),
            endpoints,
            runtime,
            characteristics,
            subscriptions: HashMap::new(),
            centrals: HashMap::new(),
            conn_to_central: HashMap::new(),
        }));

        {
            let mut guard = pm.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.server.is_some() {
                bail!("CoreBluetooth GATT 服务端已在运行");
            }
            guard.server = Some(registration.clone());
        }

        for svc_obj in services_to_add {
            if let Err(err) = pm.add_service(svc_obj).await {
                pm.shared
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .server = None;
                pm.exec_on_queue(|manager| {
                    let _: () = unsafe { msg_send![manager, removeAllServices] };
                });
                return Err(err);
            }
        }

        let mut advertising_started = false;
        if let Some(svc_uuid) = advertise_service_uuid {
            match pm.start_advertising(&[svc_uuid], None).await {
                Ok(()) => advertising_started = true,
                Err(err) => {
                    tracing::warn!(?err, "CoreBluetooth GATT 服务端可连接广播启动失败");
                }
            }
        }

        let (notify_tx, notify_rx) = mpsc::channel(queue_capacity);
        let sink_tx = notify_tx.clone();
        let sink_known = known_notify_chars.clone();
        lifetime
            .install_notification_sink(Arc::new(move |notifications| {
                if notifications.iter().any(|n| {
                    !sink_known.contains(&(n.service_uuid, n.characteristic_uuid))
                }) {
                    return Err(GattRequestError::NotSupported);
                }
                sink_tx
                    .try_send(notifications)
                    .map_err(|_| GattRequestError::Failed)
            }))
            .map_err(|err| anyhow::anyhow!("安装 GATT 定向通知入口失败: {err:?}"))?;

        let worker = tokio::spawn(run_notification_loop(
            pm.clone(),
            registration,
            lifetime.clone(),
            notify_rx,
        ));

        Ok(Self {
            pm,
            lifetime,
            known_notify_chars,
            notify_tx: Some(notify_tx),
            worker: Some(worker),
            advertising_started,
        })
    }
}

impl GattPeripheralNotifier for MacosGattServer {
    fn supports_connection_target(&self) -> bool {
        true
    }

    fn connection_active(&self, connection: &GattConnectionId) -> bool {
        self.lifetime.connection_endpoint(connection).is_some()
    }

    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()> {
        if !self.lifetime.is_active() {
            return Err(GattRequestError::Disconnected);
        }
        if notifications.iter().any(|n| {
            !self
                .known_notify_chars
                .contains(&(n.service_uuid, n.characteristic_uuid))
        }) {
            return Err(GattRequestError::NotSupported);
        }
        let Some(tx) = self.notify_tx.as_ref() else {
            return Err(GattRequestError::Disconnected);
        };
        tx.try_send(notifications)
            .map_err(|_| GattRequestError::Failed)
    }
}

/// 卸下当前服务端注册表并释放全部连接的写队列发送端，促使写消费任务退出。
fn detach_server_registration(pm: &PeripheralManagerContext) {
    let server = pm
        .shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .server
        .take();
    if let Some(reg_arc) = server {
        let retired = {
            let mut reg = reg_arc.lock().unwrap_or_else(|e| e.into_inner());
            reg.clear_centrals()
        };
        drop(retired);
    }
}

impl GattPeripheralSession for MacosGattServer {
    fn deactivate(&self) {
        self.lifetime.invalidate();
    }

    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.lifetime.invalidate();
            self.notify_tx = None;
            if let Some(handle) = self.worker.take() {
                let _ = handle.await;
            }
            if self.advertising_started {
                self.advertising_started = false;
                self.pm.stop_advertising();
            }
            detach_server_registration(&self.pm);
            self.pm.exec_on_queue(|manager| {
                let _: () = unsafe { msg_send![manager, removeAllServices] };
            });
        })
    }
}

impl Drop for MacosGattServer {
    fn drop(&mut self) {
        self.lifetime.invalidate();
        self.notify_tx = None;
        if let Some(handle) = self.worker.take() {
            handle.abort();
        }
        if self.advertising_started {
            self.advertising_started = false;
            self.pm.stop_advertising();
        }
        detach_server_registration(&self.pm);
        self.pm.exec_on_queue(|manager| {
            let _: () = unsafe { msg_send![manager, removeAllServices] };
        });
    }
}

/// 根据当前注册与生命周期状态清理失效目标的分片序号，防止断连或退订后序号泄漏或串用。
fn prune_sequences_for_target<O>(
    sequences: &mut HashMap<(GattUuid, GattUuid, GattNotificationTarget), u16>,
    key: CharKey,
    target: &GattNotificationTarget,
    reg: &ServerRegistration<O>,
    lifetime: &GattPeripheralLifetime,
) {
    if let GattNotificationTarget::Connection(conn_id) = target {
        let conn_alive = reg.conn_to_central.contains_key(conn_id)
            && lifetime.connection_endpoint(conn_id).is_some();
        if !conn_alive {
            sequences.retain(|(_, _, t), _| {
                !matches!(t, GattNotificationTarget::Connection(id) if id == conn_id)
            });
        } else {
            sequences.remove(&(key.0, key.1, target.clone()));
        }
    }
}

/// 巡检清理所有已断连或已取消对应特征订阅的连接序号条目。
fn prune_stale_sequences<O>(
    sequences: &mut HashMap<(GattUuid, GattUuid, GattNotificationTarget), u16>,
    reg: &ServerRegistration<O>,
    lifetime: &GattPeripheralLifetime,
) {
    sequences.retain(|(svc, ch, target), _| match target {
        GattNotificationTarget::AllSubscribers => true,
        GattNotificationTarget::Connection(conn_id) => {
            lifetime.connection_endpoint(conn_id).is_some()
                && reg.is_notification_target_valid((*svc, *ch), target)
        }
    });
}

/// 等待定向通知对应的连接断开；广播目标仅随注册停止而终止。
async fn wait_target_stopped(lifetime: &GattPeripheralLifetime, target: &GattNotificationTarget) {
    match target {
        GattNotificationTarget::Connection(conn_id) => {
            lifetime.connection_stopped(conn_id).await;
        }
        GattNotificationTarget::AllSubscribers => {
            std::future::pending::<()>().await;
        }
    }
}

/// 异步通知发送循环：支持按连接定向发送、背压续传，以及未订阅空闲连接的周期性清理。
async fn run_notification_loop(
    pm: Arc<PeripheralManagerContext>,
    registration: Arc<Mutex<ServerRegistration>>,
    lifetime: GattPeripheralLifetime,
    mut rx: mpsc::Receiver<Vec<GattNotification>>,
) {
    let mut sequences: HashMap<(GattUuid, GattUuid, GattNotificationTarget), u16> = HashMap::new();
    let mut sweep_tick = tokio::time::interval(CENTRAL_SWEEP_INTERVAL);
    sweep_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // 跳过启动时刻立即触发的首次 tick。
    sweep_tick.tick().await;

    loop {
        let batch = tokio::select! {
            biased;
            _ = lifetime.stopped() => break,
            batch = rx.recv() => match batch {
                Some(b) => Some(b),
                None => break,
            },
            _ = sweep_tick.tick() => None,
        };

        let Some(batch) = batch else {
            let retired = {
                let mut reg = registration.lock().unwrap_or_else(|e| e.into_inner());
                reg.retire_idle_unsubscribed(Instant::now())
            };
            let had_retired = !retired.is_empty();
            finalize_retired_centrals(&lifetime, retired);
            if had_retired {
                pm.shared.subscription_changed.notify_waiters();
            }
            let reg = registration.lock().unwrap_or_else(|e| e.into_inner());
            prune_stale_sequences(&mut sequences, &reg, &lifetime);
            continue;
        };

        for notification in batch {
            if !lifetime.is_active() {
                break;
            }
            let key = (notification.service_uuid, notification.characteristic_uuid);
            // 仅在注册锁内校验连接与特征订阅态并克隆对象与 hint，释放锁后再调用 GCD 队列查询 MTU，消除 ABBA 死锁。
            let snapshot = {
                let reg = registration.lock().unwrap_or_else(|e| e.into_inner());
                let Some(ch) = reg.characteristics.get(&key) else {
                    continue;
                };
                let char_obj = ch.obj.clone();
                let hint = ch.notification_capacity_hint;
                let Some(targets) = reg.resolve_notification_target(key, &notification.target)
                else {
                    prune_sequences_for_target(
                        &mut sequences,
                        key,
                        &notification.target,
                        &reg,
                        &lifetime,
                    );
                    continue;
                };
                (char_obj, hint, targets)
            };

            let (char_obj, hint, targets) = snapshot;
            let capacity = match targets {
                ResolvedNotifyTarget::Connection(central_obj) => {
                    let max_len = query_central_max_update_len(&pm, &central_obj);
                    max_len.unwrap_or_else(|| compute_notification_capacity([hint]))
                }
                ResolvedNotifyTarget::AllSubscribers(subscribed) => subscribed
                    .iter()
                    .filter_map(|c| query_central_max_update_len(&pm, c))
                    .min()
                    .unwrap_or_else(|| compute_notification_capacity([hint])),
            };

            let seq_key = (
                notification.service_uuid,
                notification.characteristic_uuid,
                notification.target.clone(),
            );
            let seq = if notification.reset_sequence {
                sequences.insert(seq_key.clone(), 0);
                0
            } else {
                *sequences.get(&seq_key).unwrap_or(&0)
            };
            let frames = (notification.frames)(capacity, seq);
            let next_seq = seq.wrapping_add(frames.len() as u16);
            sequences.insert(seq_key, next_seq);

            let frame_count = frames.len();
            let mut aborted = false;
            for (idx, frame) in frames.into_iter().enumerate() {
                if !send_frame_with_backpressure(
                    &pm,
                    &registration,
                    &lifetime,
                    key,
                    &notification.target,
                    &char_obj,
                    &frame,
                )
                .await
                {
                    aborted = true;
                    break;
                }
                if idx + 1 < frame_count && !notification.inter_fragment_delay.is_zero() {
                    let sleep = tokio::time::sleep(notification.inter_fragment_delay);
                    tokio::pin!(sleep);
                    loop {
                        let sub_changed = pm.shared.subscription_changed.notified();
                        tokio::pin!(sub_changed);
                        let valid = {
                            let reg = registration.lock().unwrap_or_else(|e| e.into_inner());
                            reg.is_notification_target_valid(key, &notification.target)
                        };
                        if !lifetime.is_active() || !valid {
                            aborted = true;
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = lifetime.stopped() => {
                                aborted = true;
                                break;
                            }
                            _ = wait_target_stopped(&lifetime, &notification.target) => {
                                aborted = true;
                                break;
                            }
                            _ = &mut sub_changed => {}
                            _ = &mut sleep => break,
                        }
                    }
                    if aborted {
                        break;
                    }
                }
            }
            if aborted {
                let reg = registration.lock().unwrap_or_else(|e| e.into_inner());
                prune_sequences_for_target(
                    &mut sequences,
                    key,
                    &notification.target,
                    &reg,
                    &lifetime,
                );
                continue;
            }
            if !notification.after_batch_delay.is_zero() {
                tokio::time::sleep(notification.after_batch_delay).await;
            }
        }
    }

    // 通知循环退出时释放剩余写队列发送端，保证全部单连接写消费任务退出。
    let retired = {
        let mut reg = registration.lock().unwrap_or_else(|e| e.into_inner());
        reg.clear_centrals()
    };
    drop(retired);
}

/// 查询 `CBCentral.maximumUpdateValueLength`；无效时返回 `None`。
fn query_central_max_update_len(
    pm: &PeripheralManagerContext,
    central: &SendObj,
) -> Option<usize> {
    let central = central.clone();
    let len = pm.exec_on_queue(move |_| -> usize {
        unsafe { msg_send![central.as_ref(), maximumUpdateValueLength] }
    });
    (len >= 20).then_some(len)
}

/// 单次通知发送尝试结果，区分发送成功、发送队列背压与目标在队列内失效。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendAttemptOutcome {
    Sent,
    Backpressure,
    TargetInvalid,
}

/// 带连接/订阅态逐次校验与固定分片背压截止时间的通用单帧发送循环（供真实驱动与确定性单测共用）。
async fn send_frame_with_retry_control<O, F>(
    registration: &Mutex<ServerRegistration<O>>,
    lifetime: &GattPeripheralLifetime,
    ready_to_update: &Notify,
    subscription_changed: &Notify,
    key: CharKey,
    target: &GattNotificationTarget,
    backpressure_timeout: Duration,
    mut send_once: F,
) -> bool
where
    F: FnMut() -> SendAttemptOutcome,
{
    // 为当前分片建立固定截止时间，避免其他无关设备的订阅变化持续重置 5 秒背压超时。
    let deadline_sleep =
        tokio::time::sleep_until(tokio::time::Instant::now() + backpressure_timeout);
    tokio::pin!(deadline_sleep);

    loop {
        if !lifetime.is_active() {
            return false;
        }
        // 在读取订阅状态与发送前先注册唤醒，避免并发窗口丢失 ready / unsubscribe 信号。
        let notified = ready_to_update.notified();
        tokio::pin!(notified);
        let mut sub_changed = Box::pin(subscription_changed.notified());

        // 快速预检：若目标已失效则无需派发到 CoreBluetooth 串行队列；必须释放锁后再调用 `send_once`。
        let valid = {
            let reg = registration.lock().unwrap_or_else(|e| e.into_inner());
            reg.is_notification_target_valid(key, target)
        };
        if !valid {
            return false;
        }

        match send_once() {
            SendAttemptOutcome::Sent => return true,
            SendAttemptOutcome::TargetInvalid => return false,
            SendAttemptOutcome::Backpressure => {}
        }

        loop {
            tokio::select! {
                biased;
                _ = lifetime.stopped() => return false,
                _ = wait_target_stopped(lifetime, target) => return false,
                _ = &mut sub_changed => {
                    // 先重武装再复核当前目标，避免并发退订丢唤醒；若仅为其他设备退订，不重置超时也不盲目重发。
                    sub_changed.set(subscription_changed.notified());
                    let still_valid = {
                        let reg = registration.lock().unwrap_or_else(|e| e.into_inner());
                        reg.is_notification_target_valid(key, target)
                    };
                    if !still_valid {
                        return false;
                    }
                }
                _ = &mut notified => break,
                _ = &mut deadline_sleep => {
                    tracing::warn!("CoreBluetooth 通知发送队列持续背压超时，丢弃当前帧");
                    return false;
                }
            }
        }
    }
}

/// 发送单帧通知；在 CoreBluetooth 串行队列内、调用 `updateValue` 前再次校验连接与特征订阅态，
/// 并在固定分片截止时间内响应队列就绪与连接/订阅状态变化。
async fn send_frame_with_backpressure(
    pm: &PeripheralManagerContext,
    registration: &Arc<Mutex<ServerRegistration>>,
    lifetime: &GattPeripheralLifetime,
    key: CharKey,
    target: &GattNotificationTarget,
    char_obj: &SendObj,
    payload: &[u8],
) -> bool {
    send_frame_with_retry_control(
        registration.as_ref(),
        lifetime,
        &pm.shared.ready_to_update,
        &pm.shared.subscription_changed,
        key,
        target,
        NOTIFY_BACKPRESSURE_TIMEOUT,
        || {
            let char_obj = char_obj.clone();
            let reg_arc = Arc::clone(registration);
            let lifetime_cloned = lifetime.clone();
            let target_cloned = target.clone();
            let bytes = payload.to_vec();
            pm.exec_on_queue(move |manager| -> SendAttemptOutcome {
                if !lifetime_cloned.is_active() {
                    return SendAttemptOutcome::TargetInvalid;
                }
                // 在 CoreBluetooth 串行队列内二次校验（单向锁序：GCD 队列 -> registration），
                // 确保排在队列前面的退订回调已被观测，且在调用 updateValue 前立即释放锁。
                let resolved = {
                    let reg = reg_arc.lock().unwrap_or_else(|e| e.into_inner());
                    reg.resolve_notification_target(key, &target_cloned)
                };
                let Some(resolved) = resolved else {
                    return SendAttemptOutcome::TargetInvalid;
                };
                let centrals_owned = match resolved {
                    ResolvedNotifyTarget::Connection(central_obj) => Some(vec![central_obj]),
                    ResolvedNotifyTarget::AllSubscribers(_) => None,
                };
                let data = nsdata_from_bytes(&bytes);
                let ok: Bool = if let Some(ref list) = centrals_owned {
                    let refs: Vec<&AnyObject> = list.iter().map(|c| c.as_ref()).collect();
                    let arr = nsarray_from_objects(&refs);
                    unsafe {
                        msg_send![
                            manager,
                            updateValue: &*data,
                            forCharacteristic: char_obj.as_ref(),
                            onSubscribedCentrals: &*arr
                        ]
                    }
                } else {
                    let nil: *const AnyObject = ptr::null();
                    unsafe {
                        msg_send![
                            manager,
                            updateValue: &*data,
                            forCharacteristic: char_obj.as_ref(),
                            onSubscribedCentrals: nil
                        ]
                    }
                };
                if ok.as_bool() {
                    SendAttemptOutcome::Sent
                } else {
                    SendAttemptOutcome::Backpressure
                }
            })
        },
    )
    .await
}

fn create_mutable_characteristic(
    uuid: GattUuid,
    properties: usize,
    permissions: usize,
) -> Result<SendObj> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CBMutableCharacteristic")
            .ok_or_else(|| anyhow::anyhow!("CBMutableCharacteristic 类不可用"))?;
        let cbuuid = cbuuid_from_uuid(Uuid::from_u128(uuid));
        let nil: *const AnyObject = ptr::null();
        let obj: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![cls, alloc];
            let raw: *mut AnyObject = msg_send![
                alloc,
                initWithType: &*cbuuid,
                properties: properties,
                value: nil,
                permissions: permissions
            ];
            Retained::from_raw(raw)
        };
        let obj = obj.ok_or_else(|| anyhow::anyhow!("构造 CBMutableCharacteristic 失败"))?;
        Ok(SendObj::new(obj))
    })
}

fn create_mutable_service(
    uuid: GattUuid,
    primary: bool,
    characteristics: &[SendObj],
) -> Result<SendObj> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CBMutableService")
            .ok_or_else(|| anyhow::anyhow!("CBMutableService 类不可用"))?;
        let cbuuid = cbuuid_from_uuid(Uuid::from_u128(uuid));
        let svc: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![cls, alloc];
            let raw: *mut AnyObject =
                msg_send![alloc, initWithType: &*cbuuid, primary: Bool::new(primary)];
            Retained::from_raw(raw)
        };
        let svc = svc.ok_or_else(|| anyhow::anyhow!("构造 CBMutableService 失败"))?;
        let refs: Vec<&AnyObject> = characteristics.iter().map(|c| c.as_ref()).collect();
        let arr = nsarray_from_objects(&refs);
        let _: () = unsafe { msg_send![&*svc, setCharacteristics: &*arr] };
        Ok(SendObj::new(svc))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    struct RecordingHandler {
        writes: Mutex<Vec<Vec<u8>>>,
        disconnected: Mutex<Vec<GattConnectionId>>,
        block_first_write: Option<(Arc<Notify>, Arc<Notify>)>,
    }

    impl RecordingHandler {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                writes: Mutex::new(Vec::new()),
                disconnected: Mutex::new(Vec::new()),
                block_first_write: None,
            })
        }

        fn with_blocking_first_write() -> (Arc<Self>, Arc<Notify>, Arc<Notify>) {
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let handler = Arc::new(Self {
                writes: Mutex::new(Vec::new()),
                disconnected: Mutex::new(Vec::new()),
                block_first_write: Some((entered.clone(), release.clone())),
            });
            (handler, entered, release)
        }
    }

    impl GattPeripheralHandler for RecordingHandler {
        fn on_write<'a>(
            &'a self,
            _ctx: &'a GattWriteContext,
            value: &'a [u8],
        ) -> BoxFuture<'a, GattResult<()>> {
            let payload = value.to_vec();
            Box::pin(async move {
                let is_first = {
                    let mut writes = self.writes.lock().unwrap();
                    writes.push(payload);
                    writes.len() == 1
                };
                if is_first {
                    if let Some((entered, release)) = &self.block_first_write {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
                Ok(())
            })
        }

        fn on_disconnected(&self, connection: &GattConnectionId) {
            self.disconnected.lock().unwrap().push(connection.clone());
        }
    }

    fn test_uuid(id: u32) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[12..16].copy_from_slice(&id.to_be_bytes());
        bytes
    }

    fn make_write_task(
        handler: Arc<dyn GattPeripheralHandler>,
        lifetime: &GattPeripheralLifetime,
        conn: GattConnectionContext,
        payload: Vec<u8>,
        status_tx: oneshot::Sender<isize>,
    ) -> WriteBatchTask {
        let notifier = lifetime.notifier(&conn.id);
        WriteBatchTask {
            items: vec![ParsedWrite {
                handler,
                ctx: GattWriteContext {
                    connection: conn,
                    service_uuid: 0x1001,
                    characteristic_uuid: 0x2001,
                    kind: GattWriteKind::WithResponse,
                    offset: 0,
                    notifier,
                },
                data: payload,
            }],
            respond: Box::new(move |status| {
                let _ = status_tx.send(status);
            }),
        }
    }

    #[tokio::test]
    async fn per_connection_write_queue_preserves_fifo_order_and_applies_backpressure() {
        let lifetime = GattPeripheralLifetime::default();
        let endpoints = BleEndpointScope::default();
        let (handler, entered, release) = RecordingHandler::with_blocking_first_write();
        let endpoint = endpoints.issue(test_uuid(1).to_vec(), None, BleAddressKind::Unknown);
        let (conn, _) = lifetime
            .observe_connection(endpoint, handler.clone())
            .expect("注册连接应成功");

        // 使用容量 2 的有界写队列验证顺序与满载背压。
        let tx = spawn_central_write_worker(&Handle::current(), lifetime.clone(), 2);

        let (s1_tx, s1_rx) = oneshot::channel();
        let (s2_tx, s2_rx) = oneshot::channel();
        let (s3_tx, s3_rx) = oneshot::channel();
        let (s4_tx, _s4_rx) = oneshot::channel();

        // 第 1 条立即被消费者取出并阻塞在 on_write 内。
        assert!(
            enqueue_write_batch(
                &tx,
                make_write_task(handler.clone(), &lifetime, conn.clone(), vec![1], s1_tx),
            )
            .is_ok()
        );
        entered.notified().await;

        // 队列容量为 2，第 2、3 条入队成功，第 4 条触发背压被拒绝。
        assert!(
            enqueue_write_batch(
                &tx,
                make_write_task(handler.clone(), &lifetime, conn.clone(), vec![2], s2_tx),
            )
            .is_ok()
        );
        assert!(
            enqueue_write_batch(
                &tx,
                make_write_task(handler.clone(), &lifetime, conn.clone(), vec![3], s3_tx),
            )
            .is_ok()
        );
        let overflow = enqueue_write_batch(
            &tx,
            make_write_task(handler.clone(), &lifetime, conn.clone(), vec![4], s4_tx),
        );
        assert!(overflow.is_err(), "队列满时应立即拒绝新批次以施加背压");

        // 放行第 1 条，随后 1/2/3 应严格按 FIFO 顺序完成并均返回 SUCCESS。
        release.notify_one();
        assert_eq!(s1_rx.await.unwrap(), CB_ATT_ERROR_SUCCESS);
        assert_eq!(s2_rx.await.unwrap(), CB_ATT_ERROR_SUCCESS);
        assert_eq!(s3_rx.await.unwrap(), CB_ATT_ERROR_SUCCESS);
        assert_eq!(
            *handler.writes.lock().unwrap(),
            vec![vec![1], vec![2], vec![3]]
        );
    }

    #[tokio::test]
    async fn unsubscribed_centrals_retire_by_ttl_and_lru_while_subscribed_persist() {
        let lifetime = GattPeripheralLifetime::default();
        let handler = RecordingHandler::new();
        let reg = Mutex::new(ServerRegistration::<()>::new_for_test(
            lifetime.clone(),
            Handle::current(),
        ));
        let base = Instant::now();

        // 0 号已订阅，1..MAX_TRACKED_CENTRALS 为未订阅连接。
        let subscribed_uuid = test_uuid(0);
        assert!(observe_central_entry(&reg, subscribed_uuid, (), handler.clone(), base).is_ok());
        reg.lock()
            .unwrap()
            .subscriptions
            .entry((0x1001, 0x2001))
            .or_default()
            .insert(subscribed_uuid);

        let mut oldest_unsubscribed_conn = None;
        for i in 1..MAX_TRACKED_CENTRALS as u32 {
            let (ctx, _) = observe_central_entry(
                &reg,
                test_uuid(i),
                (),
                handler.clone(),
                base + Duration::from_millis(i as u64),
            )
            .expect("容量内注册应成功");
            if i == 1 {
                oldest_unsubscribed_conn = Some(ctx.id);
            }
        }
        assert_eq!(reg.lock().unwrap().centrals.len(), MAX_TRACKED_CENTRALS);

        // 超过容量插入新连接时，应先淘汰并断开 1 号（最旧未订阅），再成功注册新连接且保留 0 号（已订阅）。
        assert!(
            observe_central_entry(
                &reg,
                test_uuid(999),
                (),
                handler.clone(),
                base + Duration::from_secs(1),
            )
            .is_ok()
        );
        {
            let guard = reg.lock().unwrap();
            assert!(guard.centrals.contains_key(&subscribed_uuid));
            assert!(!guard.centrals.contains_key(&test_uuid(1)));
            assert!(guard.centrals.contains_key(&test_uuid(999)));
        }
        assert_eq!(
            handler.disconnected.lock().unwrap().as_slice(),
            &[oldest_unsubscribed_conn.unwrap()]
        );

        // 超过 60s 空闲 TTL 巡检时，全部未订阅连接被淘汰，已订阅连接保持存活。
        let retired = reg
            .lock()
            .unwrap()
            .retire_idle_unsubscribed(base + CENTRAL_IDLE_TTL + Duration::from_secs(2));
        assert_eq!(retired.len(), MAX_TRACKED_CENTRALS - 1);
        finalize_retired_centrals(&lifetime, retired);
        let guard = reg.lock().unwrap();
        assert_eq!(guard.centrals.len(), 1);
        assert!(guard.centrals.contains_key(&subscribed_uuid));
    }

    #[tokio::test]
    async fn notification_target_requires_characteristic_subscription_and_prunes_sequences_on_disconnect()
    {
        let lifetime = GattPeripheralLifetime::default();
        let reg = Mutex::new(ServerRegistration::new_for_test(
            lifetime.clone(),
            Handle::current(),
        ));
        let handler = RecordingHandler::new();
        let central_uuid = test_uuid(10);
        let key_a: CharKey = (0x1001, 0x2001);
        let key_b: CharKey = (0x1001, 0x2002);

        let (conn, _) =
            observe_central_entry(&reg, central_uuid, (), handler, Instant::now()).unwrap();
        let target = GattNotificationTarget::Connection(conn.id.clone());

        // 尚未订阅 key_a 时，即便连接在 centrals 中，也不得发送定向通知。
        {
            let guard = reg.lock().unwrap();
            assert!(guard.resolve_notification_target(key_a, &target).is_none());
            assert!(!guard.is_notification_target_valid(key_a, &target));
        }

        // 仅订阅 key_a 后，key_a 合法，key_b 仍非法。
        {
            let mut guard = reg.lock().unwrap();
            guard.subscriptions.entry(key_a).or_default().insert(central_uuid);
            assert!(guard.resolve_notification_target(key_a, &target).is_some());
            assert!(guard.resolve_notification_target(key_b, &target).is_none());
        }

        // 记录序号后断开连接，序号巡检必须清理已断连连接的全部条目，保留 AllSubscribers。
        let mut sequences = HashMap::new();
        sequences.insert((key_a.0, key_a.1, target.clone()), 7u16);
        sequences.insert((key_b.0, key_b.1, target.clone()), 3u16);
        sequences.insert(
            (key_a.0, key_a.1, GattNotificationTarget::AllSubscribers),
            9u16,
        );

        lifetime.disconnect(&conn.id);
        {
            let mut guard = reg.lock().unwrap();
            guard.subscriptions.remove(&key_a);
            guard.centrals.remove(&central_uuid);
            guard.conn_to_central.remove(&conn.id);
            prune_stale_sequences(&mut sequences, &guard, &lifetime);
        }
        assert!(!sequences.contains_key(&(key_a.0, key_a.1, target.clone())));
        assert!(!sequences.contains_key(&(key_b.0, key_b.1, target)));
        assert_eq!(
            sequences.get(&(key_a.0, key_a.1, GattNotificationTarget::AllSubscribers)),
            Some(&9u16)
        );
    }

    #[tokio::test]
    async fn backpressure_retry_aborts_immediately_on_disconnect_or_unsubscribe() {
        let lifetime = GattPeripheralLifetime::default();
        let reg = Arc::new(Mutex::new(ServerRegistration::new_for_test(
            lifetime.clone(),
            Handle::current(),
        )));
        let handler = RecordingHandler::new();
        let key: CharKey = (0x1001, 0x2001);

        // 场景 1：背压等待期间退订目标特征，必须立即退出而不等待 5 秒超时。
        let uuid1 = test_uuid(21);
        let (conn1, _) =
            observe_central_entry(&reg, uuid1, (), handler.clone(), Instant::now()).unwrap();
        reg.lock()
            .unwrap()
            .subscriptions
            .entry(key)
            .or_default()
            .insert(uuid1);

        let ready = Arc::new(Notify::new());
        let sub_changed = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let send_task = {
            let reg = Arc::clone(&reg);
            let lifetime = lifetime.clone();
            let ready = Arc::clone(&ready);
            let sub_changed = Arc::clone(&sub_changed);
            let entered = Arc::clone(&entered);
            let attempts = Arc::clone(&attempts);
            let target = GattNotificationTarget::Connection(conn1.id.clone());
            tokio::spawn(async move {
                send_frame_with_retry_control(
                    reg.as_ref(),
                    &lifetime,
                    &ready,
                    &sub_changed,
                    key,
                    &target,
                    Duration::from_secs(5),
                    || {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        SendAttemptOutcome::Backpressure
                    },
                )
                .await
            })
        };

        entered.notified().await;
        if let Some(set) = reg.lock().unwrap().subscriptions.get_mut(&key) {
            set.remove(&uuid1);
        }
        sub_changed.notify_waiters();

        let sent = tokio::time::timeout(Duration::from_secs(1), send_task)
            .await
            .expect("退订后背压重试应立即中止，不得苦等超时")
            .unwrap();
        assert!(!sent);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 场景 2：背压等待期间连接断开（lifetime.disconnect），同样立即中止。
        let uuid2 = test_uuid(22);
        let (conn2, _) =
            observe_central_entry(&reg, uuid2, (), handler, Instant::now()).unwrap();
        reg.lock()
            .unwrap()
            .subscriptions
            .entry(key)
            .or_default()
            .insert(uuid2);

        let entered2 = Arc::new(Notify::new());
        let attempts2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send_task2 = {
            let reg = Arc::clone(&reg);
            let lifetime = lifetime.clone();
            let ready = Arc::clone(&ready);
            let sub_changed = Arc::clone(&sub_changed);
            let entered2 = Arc::clone(&entered2);
            let attempts2 = Arc::clone(&attempts2);
            let target = GattNotificationTarget::Connection(conn2.id.clone());
            tokio::spawn(async move {
                send_frame_with_retry_control(
                    reg.as_ref(),
                    &lifetime,
                    &ready,
                    &sub_changed,
                    key,
                    &target,
                    Duration::from_secs(5),
                    || {
                        attempts2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered2.notify_one();
                        SendAttemptOutcome::Backpressure
                    },
                )
                .await
            })
        };

        entered2.notified().await;
        lifetime.disconnect(&conn2.id);

        let sent2 = tokio::time::timeout(Duration::from_secs(1), send_task2)
            .await
            .expect("断连后背压重试应立即中止")
            .unwrap();
        assert!(!sent2);
        assert_eq!(attempts2.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn in_queue_recheck_aborts_without_waiting_when_target_invalidated_before_send() {
        let lifetime = GattPeripheralLifetime::default();
        let reg = Arc::new(Mutex::new(ServerRegistration::new_for_test(
            lifetime.clone(),
            Handle::current(),
        )));
        let handler = RecordingHandler::new();
        let key: CharKey = (0x1001, 0x2001);
        let uuid = test_uuid(31);
        let (conn, _) = observe_central_entry(&reg, uuid, (), handler, Instant::now()).unwrap();
        reg.lock()
            .unwrap()
            .subscriptions
            .entry(key)
            .or_default()
            .insert(uuid);

        let ready = Notify::new();
        let sub_changed = Notify::new();
        let target = GattNotificationTarget::Connection(conn.id.clone());
        let mut update_value_called = false;

        // 模拟预检通过后、串行队列内实际调用 updateValue 前，排在前面的退订回调已使目标失效。
        let sent = tokio::time::timeout(
            Duration::from_secs(1),
            send_frame_with_retry_control(
                reg.as_ref(),
                &lifetime,
                &ready,
                &sub_changed,
                key,
                &target,
                Duration::from_secs(5),
                || {
                    if let Some(set) = reg.lock().unwrap().subscriptions.get_mut(&key) {
                        set.remove(&uuid);
                    }
                    let resolved = {
                        let guard = reg.lock().unwrap();
                        guard.resolve_notification_target(key, &target)
                    };
                    if resolved.is_none() {
                        return SendAttemptOutcome::TargetInvalid;
                    }
                    update_value_called = true;
                    SendAttemptOutcome::Sent
                },
            ),
        )
        .await
        .expect("队列内二次校验发现失效后应立即返回，不进入背压等待");

        assert!(!sent);
        assert!(!update_value_called, "目标失效时不得继续调用 updateValue");
    }

    #[tokio::test]
    async fn unrelated_subscription_changes_do_not_reset_backpressure_deadline() {
        let lifetime = GattPeripheralLifetime::default();
        let reg = Arc::new(Mutex::new(ServerRegistration::new_for_test(
            lifetime.clone(),
            Handle::current(),
        )));
        let handler = RecordingHandler::new();
        let key: CharKey = (0x1001, 0x2001);
        let uuid = test_uuid(32);
        let (conn, _) = observe_central_entry(&reg, uuid, (), handler, Instant::now()).unwrap();
        reg.lock()
            .unwrap()
            .subscriptions
            .entry(key)
            .or_default()
            .insert(uuid);

        let ready = Arc::new(Notify::new());
        let sub_changed = Arc::new(Notify::new());
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let target = GattNotificationTarget::Connection(conn.id.clone());

        // 后台持续触发无关订阅变更（模拟其他设备频繁退订），验证不会重置当前分片的固定截止时间。
        let noise_sub = Arc::clone(&sub_changed);
        let noise_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            loop {
                interval.tick().await;
                noise_sub.notify_waiters();
            }
        });

        let started = Instant::now();
        let attempts_cloned = Arc::clone(&attempts);
        let sent = tokio::time::timeout(
            Duration::from_millis(500),
            send_frame_with_retry_control(
                reg.as_ref(),
                &lifetime,
                &ready,
                &sub_changed,
                key,
                &target,
                Duration::from_millis(120),
                move || {
                    attempts_cloned.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    SendAttemptOutcome::Backpressure
                },
            ),
        )
        .await
        .expect("无关订阅变化不得导致分片背压超时被无限重置");

        noise_task.abort();
        assert!(!sent);
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "未收到 ready_to_update 前，无关订阅变化不应触发多余重发"
        );
    }
}

#[cfg(test)]
impl ServerRegistration<()> {
    fn new_for_test(lifetime: GattPeripheralLifetime, runtime: Handle) -> Self {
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
