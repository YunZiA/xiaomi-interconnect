//! GATT 服务端通知发送循环：支持按连接定向发送、背压续传与 `peripheralManagerIsReadyToUpdateSubscribers:` 唤醒协调。

use super::PeripheralManagerContext;
use super::central_table::{CharKey, ServerRegistration, finalize_retired_centrals};
use crate::ble::objc_util::{SendObj, cb_central_max_update_length, cb_pm_update_value};
use interconnect_core::driver_api::{
    GattNotification, GattNotificationTarget, GattPeripheralLifetime, GattUuid,
    compute_notification_capacity,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};

const NOTIFY_BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(5);
/// 通知循环中定期巡检未订阅空闲连接的间隔。
const CENTRAL_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// 已校验有效的通知发送目标快照（锁内克隆，锁外派发至 CoreBluetooth 队列）。
pub(super) enum ResolvedNotifyTarget<O> {
    Connection(O),
    AllSubscribers(Vec<O>),
}

/// 单次通知发送尝试结果，区分发送成功、发送队列背压与目标在队列内失效。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendAttemptOutcome {
    Sent,
    Backpressure,
    TargetInvalid,
}

/// 根据当前注册与生命周期状态清理失效目标的分片序号，防止断连或退订后序号泄漏或串用。
pub(super) fn prune_sequences_for_target<O>(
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
pub(super) fn prune_stale_sequences<O>(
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
pub(super) async fn run_notification_loop(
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
        // SAFETY: 当前闭包在外设角色专属 GCD 串行队列的 `autoreleasepool` 内执行，
        // `central` 为已 retain 的有效 `CBCentral`。
        unsafe { cb_central_max_update_length(central.as_ref()) }
    });
    (len >= 20).then_some(len)
}

/// 带连接/订阅态逐次校验与固定分片背压截止时间的通用单帧发送循环（供真实驱动与确定性单测共用）。
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_frame_with_retry_control<O, F>(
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
                // SAFETY: 当前闭包在外设角色专属 GCD 串行队列的 `autoreleasepool` 内执行，
                // `manager` 与 `char_obj` 均有效，`centrals_owned` 内的 `CBCentral` 已 retain。
                let ok = unsafe {
                    cb_pm_update_value(
                        manager,
                        &bytes,
                        char_obj.as_ref(),
                        centrals_owned.as_deref(),
                    )
                };
                if ok {
                    SendAttemptOutcome::Sent
                } else {
                    SendAttemptOutcome::Backpressure
                }
            })
        },
    )
    .await
}
