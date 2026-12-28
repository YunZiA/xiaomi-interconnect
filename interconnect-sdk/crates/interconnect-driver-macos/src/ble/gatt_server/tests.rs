//! GATT 服务端中央设备注册表、串行写队列与通知背压重试的确定性单元测试。

use super::central_table::{
    CENTRAL_IDLE_TTL, CharKey, MAX_TRACKED_CENTRALS, ParsedWrite, ServerRegistration,
    WriteBatchTask, enqueue_write_batch, finalize_retired_centrals, observe_central_entry,
    spawn_central_write_worker,
};
use super::notify_queue::{
    SendAttemptOutcome, prune_stale_sequences, send_frame_with_retry_control,
};
use crate::ble::objc_util::CB_ATT_ERROR_SUCCESS;
use interconnect_core::driver_api::{
    BleAddressKind, BleEndpointScope, BoxFuture, GattConnectionContext, GattConnectionId,
    GattNotificationTarget, GattPeripheralHandler, GattPeripheralLifetime, GattResult,
    GattWriteContext, GattWriteKind,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot};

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
        guard
            .subscriptions
            .entry(key_a)
            .or_default()
            .insert(central_uuid);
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
    let (conn2, _) = observe_central_entry(&reg, uuid2, (), handler, Instant::now()).unwrap();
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
