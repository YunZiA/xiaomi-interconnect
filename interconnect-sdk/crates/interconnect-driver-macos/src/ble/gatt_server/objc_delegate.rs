//! `CBPeripheralManagerDelegate` Objective-C 回调桥接与 ATT 读写/订阅请求解析。

use super::PeripheralManagerContext;
use super::central_table::{
    CharKey, ParsedWrite, RetiredCentral, ServerRegistration, WriteBatchTask, enqueue_write_batch,
    finalize_retired_centrals, observe_central,
};
use crate::ble::objc_util::{
    CB_ATT_ERROR_REQUEST_NOT_SUPPORTED, CB_ATT_ERROR_SUCCESS, CB_ATT_ERROR_UNLIKELY_ERROR,
    CB_MANAGER_STATE_UNKNOWN, SendObj, cb_att_request_central, cb_att_request_characteristic,
    cb_att_request_offset, cb_att_request_set_value, cb_att_request_value, cb_attribute_uuid,
    cb_characteristic_service, cb_peer_identifier_bytes, cb_pm_respond_to_request, cb_state,
    gatt_error_to_cb_att_status, nsarray_count, nsarray_object_at, nserror_description,
    slice_read_offset,
};
use interconnect_core::driver_api::{GattReadContext, GattWriteContext, GattWriteKind};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;
use tokio::sync::{Notify, mpsc, oneshot, watch};

pub(super) struct PeripheralManagerInner {
    pub(super) add_service_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    pub(super) adv_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    pub(super) server: Option<Arc<Mutex<ServerRegistration>>>,
}

pub(super) struct PeripheralManagerShared {
    pub(super) state_tx: watch::Sender<isize>,
    pub(super) ready_to_update: Arc<Notify>,
    /// 订阅集合或活跃连接变化时唤醒等待中的背压重试与分片延时。
    pub(super) subscription_changed: Arc<Notify>,
    /// 反向弱引用外设上下文，供异步写应答派发回外设串行 GCD 队列而不形成 `Arc` 引用环。
    pub(super) context: OnceLock<Weak<PeripheralManagerContext>>,
    pub(super) inner: Mutex<PeripheralManagerInner>,
}

impl PeripheralManagerShared {
    pub(super) fn new() -> Self {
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

/// 构造 `PeripheralManagerDelegate` ObjC 委托实例并封装为 [`SendObj`]。
pub(super) fn create_delegate(shared: Arc<PeripheralManagerShared>) -> SendObj {
    let this = PeripheralManagerDelegate::alloc().set_ivars(shared);
    // SAFETY: `this` 为已设置 ivars 的有效 `Allocated<PeripheralManagerDelegate>`，调用父类 `init` 遵循 Create Rule。
    let delegate: Retained<PeripheralManagerDelegate> = unsafe { msg_send![super(this), init] };
    // SAFETY: `PeripheralManagerDelegate` 继承自 `NSObject`，可安全向上转型为 `AnyObject`。
    let erased = unsafe { Retained::cast_unchecked(delegate) };
    SendObj::new(erased)
}

/// 从 `CBCharacteristic` 提取 `(service_uuid, characteristic_uuid)`。
///
/// # Safety
/// `characteristic` 必须为空或指向当前 `autoreleasepool` 内有效的 `CBCharacteristic`。
unsafe fn extract_char_uuids(characteristic: *const AnyObject) -> Option<CharKey> {
    if characteristic.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `characteristic` 为有效 `CBCharacteristic`。
    let char_uuid = unsafe { cb_attribute_uuid(characteristic) }?.as_u128();
    // SAFETY: 由调用方保证 `characteristic` 为有效 `CBCharacteristic`。
    let service = unsafe { cb_characteristic_service(characteristic) };
    if service.is_null() {
        return None;
    }
    // SAFETY: `service` 非空且来自有效 `CBCharacteristic.service`。
    let svc_uuid = unsafe { cb_attribute_uuid(service) }?.as_u128();
    Some((svc_uuid, char_uuid))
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
            // SAFETY: CoreBluetooth 在外设角色专属 GCD 串行队列回调此方法，`peripheral` 非空有效。
            let state = unsafe { cb_state(peripheral) };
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
                autoreleasepool(|_| {
                    // SAFETY: `error` 非空且由 CoreBluetooth 回调传入，位于当前 `autoreleasepool` 内。
                    Err(unsafe { nserror_description(error) })
                })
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
                autoreleasepool(|_| {
                    // SAFETY: `error` 非空且由 CoreBluetooth 回调传入，位于当前 `autoreleasepool` 内。
                    Err(unsafe { nserror_description(error) })
                })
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
                    // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `request` 均非空有效。
                    unsafe {
                        cb_pm_respond_to_request(
                            peripheral,
                            request,
                            CB_ATT_ERROR_REQUEST_NOT_SUPPORTED,
                        );
                    }
                    return;
                };

                // SAFETY: `request` 非空有效。
                let characteristic = unsafe { cb_att_request_characteristic(request) };
                // SAFETY: `characteristic` 来自有效 `CBATTRequest`，且位于 `autoreleasepool` 内。
                let Some((service_uuid, char_uuid)) = (unsafe { extract_char_uuids(characteristic) })
                else {
                    // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `request` 均有效。
                    unsafe {
                        cb_pm_respond_to_request(
                            peripheral,
                            request,
                            CB_ATT_ERROR_REQUEST_NOT_SUPPORTED,
                        );
                    }
                    return;
                };
                // SAFETY: `request` 非空有效。
                let offset = unsafe { cb_att_request_offset(request) };
                // SAFETY: `request` 非空有效。
                let central = unsafe { cb_att_request_central(request) };

                let (lifetime, handler) = {
                    let reg = server_arc.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(ch) = reg.characteristics.get(&(service_uuid, char_uuid)) else {
                        drop(reg);
                        // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `request` 均有效。
                        unsafe {
                            cb_pm_respond_to_request(
                                peripheral,
                                request,
                                CB_ATT_ERROR_REQUEST_NOT_SUPPORTED,
                            );
                        }
                        return;
                    };
                    (reg.lifetime.clone(), ch.handler.clone())
                };

                // SAFETY: `central` 来自外设串行队列回调中的有效 `CBATTRequest`。
                let observed = unsafe {
                    observe_central(&server_arc, central, handler.clone(), Instant::now())
                };
                let connection = match observed {
                    Ok(conn) => conn.map(|(ctx, _)| ctx),
                    Err(err) => {
                        let status = gatt_error_to_cb_att_status(err);
                        // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `request` 均有效。
                        unsafe { cb_pm_respond_to_request(peripheral, request, status) };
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
                        // SAFETY: 当前位于外设角色 GCD 串行队列回调的 `autoreleasepool` 内，`request` 有效。
                        unsafe { cb_att_request_set_value(request, &sliced) };
                        // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `request` 均有效。
                        unsafe {
                            cb_pm_respond_to_request(peripheral, request, CB_ATT_ERROR_SUCCESS);
                        }
                    }
                    Err(err) => {
                        let status = gatt_error_to_cb_att_status(err);
                        // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `request` 均有效。
                        unsafe { cb_pm_respond_to_request(peripheral, request, status) };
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
                // SAFETY: `requests` 为 CoreBluetooth 回调传入的有效 `NSArray<CBATTRequest>`。
                let count = unsafe { nsarray_count(requests) };
                if count == 0 {
                    return;
                }
                // SAFETY: 已确认 `count > 0`，索引 0 合法。
                let first_request = unsafe { nsarray_object_at(requests, 0) };
                // SAFETY: `first_request` 为数组内有效 `CBATTRequest`，按 Get Rule retain 后封装为 `SendObj`。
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
                    // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `first_request` 均有效。
                    unsafe {
                        cb_pm_respond_to_request(
                            peripheral,
                            first_request,
                            CB_ATT_ERROR_REQUEST_NOT_SUPPORTED,
                        );
                    }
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
                    // SAFETY: `idx < count`，在数组边界内。
                    let req = unsafe { nsarray_object_at(requests, idx) };
                    if req.is_null() {
                        continue;
                    }
                    // SAFETY: `req` 非空有效。
                    let characteristic = unsafe { cb_att_request_characteristic(req) };
                    // SAFETY: `characteristic` 来自有效 `CBATTRequest`，且位于 `autoreleasepool` 内。
                    let Some((service_uuid, char_uuid)) =
                        (unsafe { extract_char_uuids(characteristic) })
                    else {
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
                    // SAFETY: `req` 非空有效。
                    let offset = unsafe { cb_att_request_offset(req) };
                    // SAFETY: `req` 非空有效。
                    let central = unsafe { cb_att_request_central(req) };
                    // SAFETY: `central` 来自有效 `CBATTRequest`。
                    let observed =
                        unsafe { observe_central(&server_arc, central, handler.clone(), now) };
                    let (connection, write_tx) = match observed {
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
                    // SAFETY: `req` 非空有效。
                    let data = unsafe { cb_att_request_value(req) };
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
                    // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `first_request` 均有效。
                    unsafe { cb_pm_respond_to_request(peripheral, first_request, status) };
                    return;
                }

                let Some(write_tx) = batch_write_tx else {
                    // SAFETY: 当前位于外设角色 GCD 串行队列回调，`peripheral` 与 `first_request` 均有效。
                    unsafe {
                        cb_pm_respond_to_request(peripheral, first_request, CB_ATT_ERROR_SUCCESS);
                    }
                    return;
                };

                // 投递至该连接专属的有界串行写队列；应答统一经外设串行 GCD 队列派发，
                // 避免在 Tokio worker 上直接调用 CoreBluetooth 对象或在池外析构 `CBATTRequest`。
                let task = WriteBatchTask {
                    items: parsed,
                    respond: Box::new(move |status| {
                        if let Some(pm) = pm_weak.and_then(|weak| weak.upgrade()) {
                            pm.exec_async_on_queue(move |manager| {
                                // SAFETY: 当前闭包在外设角色专属 GCD 串行队列的 `autoreleasepool` 内执行，
                                // `manager` 与已 retain 的 `first_req_obj` 均有效。
                                unsafe {
                                    cb_pm_respond_to_request(
                                        manager,
                                        first_req_obj.as_ref(),
                                        status,
                                    );
                                }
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
                // SAFETY: `characteristic` 非空有效，且位于 `autoreleasepool` 内。
                let Some(key) = (unsafe { extract_char_uuids(characteristic) }) else {
                    return;
                };
                // SAFETY: `central` 非空有效。
                let Some(central_uuid) = (unsafe { cb_peer_identifier_bytes(central) }) else {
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
                // SAFETY: `central` 非空有效，来自外设串行队列回调。
                let observed =
                    unsafe { observe_central(&server_arc, central, handler, Instant::now()) };
                if matches!(observed, Ok(Some(_))) {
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
                // SAFETY: `characteristic` 非空有效，且位于 `autoreleasepool` 内。
                let Some(key) = (unsafe { extract_char_uuids(characteristic) }) else {
                    return;
                };
                // SAFETY: `central` 非空有效。
                let Some(central_uuid) = (unsafe { cb_peer_identifier_bytes(central) }) else {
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
