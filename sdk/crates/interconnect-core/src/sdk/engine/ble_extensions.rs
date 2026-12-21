//! SDK BLE 原生角色的可公开业务扩展入口。扩展只提供驱动、特征定义、观察与广播业务字节，
//! 扫描、GATT 外设和广播注册始终由当前 Engine 代次所有。

use super::{EngineState, InterconnectEngine};
use crate::{ble_proto::XiaomiBleAdvertisement, driver_api::{BleDriver, BoxFuture, GattServiceDefinition, StopToken}};
use anyhow::{ensure, Result};
use std::{collections::VecDeque, sync::{Arc, Mutex}, time::{Duration, Instant}};
use tokio::sync::mpsc;

/// 每次引擎启动打开实际平台驱动；不存在适配器时 WLAN 仍可独立运行。
pub trait BleDriverFactory: Send + Sync + 'static {
    fn open(&self) -> BoxFuture<'_, Result<Arc<dyn BleDriver>>>;
}

/// 原始观察是未认证发现数据，业务解密及认证仍须走对应安全门禁。
#[derive(Clone)]
pub struct BleObservation {
    pub generation: u64,
    pub observed_at: Instant,
    pub advertisement: XiaomiBleAdvertisement,
}

pub type BlePeripheralFactory = dyn Fn() -> Vec<GattServiceDefinition> + Send + Sync;

#[derive(Default)]
struct RunState {
    generation: Option<u64>,
    identity_revision: u64,
    advertisement_revision: u64,
    a2_payload: Vec<u8>,
    observations: VecDeque<BleObservation>,
    subscribers: Vec<mpsc::Sender<BleObservation>>,
}

#[derive(Default)]
pub(super) struct BleExtensions {
    driver_factory: Mutex<Option<Arc<dyn BleDriverFactory>>>,
    peripheral_factories: Mutex<Vec<Arc<BlePeripheralFactory>>>,
    state: Mutex<RunState>,
}

impl BleExtensions {
    pub(super) fn begin(&self, generation: u64, identity_revision: u64) {
        let mut state = self.state.lock().unwrap();
        state.generation = Some(generation);
        state.identity_revision = identity_revision;
        state.advertisement_revision = 1;
        state.a2_payload.clear();
        state.observations.clear();
    }

    pub(super) fn finish(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if state.generation != Some(generation) { return; }
        state.generation = None;
        state.a2_payload.clear();
        state.observations.clear();
    }

    pub(super) fn driver_factory(&self) -> Option<Arc<dyn BleDriverFactory>> { self.driver_factory.lock().unwrap().clone() }

    pub(super) fn peripheral_services(&self) -> Vec<GattServiceDefinition> {
        // 不持扩展注册锁执行业务工厂，防止工厂访问其他宿主能力时形成锁反转。
        let factories = self.peripheral_factories.lock().unwrap().clone();
        factories.into_iter().flat_map(|factory| factory()).collect()
    }

    pub(super) fn advertisement_payload(&self, generation: u64, identity_revision: u64) -> Option<(u64, Vec<u8>)> {
        let state = self.state.lock().unwrap();
        (state.generation == Some(generation) && state.identity_revision == identity_revision)
            .then(|| (state.advertisement_revision, state.a2_payload.clone()))
    }

    pub(super) fn observe(&self, generation: u64, advertisement: XiaomiBleAdvertisement) {
        let mut state = self.state.lock().unwrap();
        if state.generation != Some(generation) { return; }
        let observation = BleObservation { generation, observed_at: Instant::now(), advertisement };
        // 最新观察的有限缓存只用于订阅刚启动时的交接，旧代次一律不复用。
        let same = |old: &BleObservation| match (&old.advertisement.endpoint, &observation.advertisement.endpoint) {
            (Some(left), Some(right)) => left.peripheral_id == right.peripheral_id,
            (None, None) => old.advertisement.address == observation.advertisement.address,
            _ => false,
        };
        state.observations.retain(|old| !same(old) && old.observed_at.elapsed() <= Duration::from_secs(60));
        if state.observations.len() >= 64 { state.observations.pop_front(); }
        state.observations.push_back(observation.clone());
        state.subscribers.retain(|subscriber| {
            !matches!(subscriber.try_send(observation.clone()), Err(mpsc::error::TrySendError::Closed(_)))
        });
    }
}

/// 只允许提交本代次 FCC0 的已编码 A2 业务数据，不允许业务覆盖广播身份字段。
#[derive(Clone)]
pub struct BleAdvertisementPublisher {
    extensions: Arc<BleExtensions>,
    generation: u64,
    identity_revision: u64,
    stop: StopToken,
}

impl BleAdvertisementPublisher {
    pub fn generation(&self) -> u64 { self.generation }

    /// 成功表示更新已进入当前广播工作者的最新值槽；不是原生广播送达保证。
    pub fn publish_a2(&self, payload: Vec<u8>) -> Result<()> {
        ensure!(payload.is_empty() || (8..=u8::MAX as usize).contains(&payload.len()), "FCC0 广播业务数据长度无效");
        self.update(Some(payload))
    }

    /// 宿主属性变更后可重新生成当前广播，同时保留最近的业务 A2 数据。
    pub fn refresh(&self) -> Result<()> { self.update(None) }

    fn update(&self, payload: Option<Vec<u8>>) -> Result<()> {
        self.stop.check()?;
        let mut state = self.extensions.state.lock().unwrap();
        self.stop.check()?;
        ensure!(state.generation == Some(self.generation) && state.identity_revision == self.identity_revision, "BLE 广播更新句柄已失效");
        if let Some(payload) = payload { state.a2_payload = payload; }
        state.advertisement_revision = state.advertisement_revision.wrapping_add(1);
        Ok(())
    }
}

impl InterconnectEngine {
    pub fn register_ble_driver_factory(&self, factory: Arc<dyn BleDriverFactory>) -> Result<()> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(matches!(lifecycle.state, EngineState::Created | EngineState::Stopped), "BLE 驱动工厂应在启动前注册");
        ensure!(self.inner.drivers.ble.is_none(), "已提供固定 BLE 驱动");
        let mut slot = self.inner.ble_extensions.driver_factory.lock().unwrap();
        ensure!(slot.is_none(), "BLE 驱动工厂已注册");
        *slot = Some(factory);
        Ok(())
    }

    /// 工厂每代次只构造一次业务特征定义；SDK 将其与通用外设配置合并后原子注册。
    pub fn register_ble_peripheral_factory(&self, factory: Arc<BlePeripheralFactory>) -> Result<()> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(matches!(lifecycle.state, EngineState::Created | EngineState::Stopped), "BLE 外设扩展应在启动前注册");
        self.inner.ble_extensions.peripheral_factories.lock().unwrap().push(factory);
        Ok(())
    }

    /// 订阅 SDK 唯一扫描器的原始观察。慢消费者只丢弃自己的观察，不阻塞发现与其他消费者。
    pub fn subscribe_ble_observations(&self, capacity: usize) -> mpsc::Receiver<BleObservation> {
        let capacity = capacity.clamp(1, 256);
        let (tx, rx) = mpsc::channel(capacity);
        let mut state = self.inner.ble_extensions.state.lock().unwrap();
        state.observations.retain(|observation| observation.observed_at.elapsed() <= Duration::from_secs(60));
        let skip = state.observations.len().saturating_sub(capacity);
        for observation in state.observations.iter().skip(skip) { let _ = tx.try_send(observation.clone()); }
        state.subscribers.retain(|subscriber| !subscriber.is_closed());
        state.subscribers.push(tx);
        rx
    }

    /// 取得当前已运行广播的业务更新句柄；无账号、无广告角色或代次已停止时不可发布。
    pub fn ble_advertisement_publisher(&self) -> Option<BleAdvertisementPublisher> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        let run = lifecycle.run.as_ref()?;
        let snapshot = self.inner.host_snapshot.lock().unwrap();
        if snapshot.account.is_none() || run.stop.is_stopped() || !self.inner.ble.manufacturer_active(lifecycle.generation) { return None; }
        Some(BleAdvertisementPublisher { extensions: self.inner.ble_extensions.clone(), generation: lifecycle.generation,
            identity_revision: snapshot.identity_revision, stop: run.stop.clone() })
    }
}
