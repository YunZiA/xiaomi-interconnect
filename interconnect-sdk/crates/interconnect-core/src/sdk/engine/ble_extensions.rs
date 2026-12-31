//! SDK BLE 原生角色的可公开业务扩展入口。扩展只提供驱动、特征定义、观察与广播业务字节，
//! 扫描、GATT 外设和广播注册始终由当前 Engine 代次所有。

use super::{authenticated::AuthenticatedGeneration, EngineState, InterconnectEngine};
use super::super::{SdkResult, error::sdk_require};
use crate::{
    ble_proto::XiaomiBleAdvertisement,
    driver_api::{BleDriver, BoxFuture, GattServiceDefinition, StopToken},
    util::lock_policy::{CriticalMutex, LatchMutex},
};
use anyhow::Result;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Notify};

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
    last_a2_iv: u16,
    a2_payload: Vec<u8>,
    observations: VecDeque<BleObservation>,
    subscribers: Vec<mpsc::Sender<BleObservation>>,
}

pub(super) struct BleExtensions {
    driver_factory: LatchMutex<Option<Arc<dyn BleDriverFactory>>>,
    peripheral_factories: LatchMutex<Vec<Arc<BlePeripheralFactory>>>,
    state: CriticalMutex<RunState>,
}

impl Default for BleExtensions {
    fn default() -> Self {
        Self {
            driver_factory: LatchMutex::new(None),
            peripheral_factories: LatchMutex::new(Vec::new()),
            state: CriticalMutex::new(RunState::default(), "BLE 扩展广播状态"),
        }
    }
}

impl BleExtensions {
    pub(super) fn begin(&self, generation: u64, identity_revision: u64) {
        let Ok(mut state) = self.state.lock() else { return; };
        state.generation = Some(generation);
        state.identity_revision = identity_revision;
        state.advertisement_revision = 1;
        state.a2_payload.clear();
        state.observations.clear();
    }

    pub(super) fn finish(&self, generation: u64) {
        self.state.teardown(|state| {
            if state.generation != Some(generation) { return; }
            state.generation = None;
            state.a2_payload.clear();
            state.observations.clear();
        });
    }

    pub(super) fn driver_factory(&self) -> Option<Arc<dyn BleDriverFactory>> {
        self.driver_factory.with(|slot| slot.clone())
    }

    pub(super) fn peripheral_services(&self) -> Vec<GattServiceDefinition> {
        // 不持扩展注册锁执行业务工厂，防止工厂访问其他宿主能力时形成锁反转。
        let factories = self.peripheral_factories.with(|slot| slot.clone());
        factories.into_iter().flat_map(|factory| factory()).collect()
    }

    pub(super) fn advertisement_payload(&self, generation: u64, identity_revision: u64) -> Option<(u64, Vec<u8>)> {
        let state = self.state.lock().ok()?;
        (state.generation == Some(generation) && state.identity_revision == identity_revision)
            .then(|| (state.advertisement_revision, state.a2_payload.clone()))
    }

    pub(super) fn observe(&self, generation: u64, advertisement: XiaomiBleAdvertisement) {
        let Ok(mut state) = self.state.lock() else { return; };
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
    roles: Arc<crate::ble_proto::BleRoles>,
    authenticated: Option<Weak<AuthenticatedGeneration>>,
    ble_wake_seq: Arc<AtomicU64>,
    ble_worker_notify: Arc<Notify>,
}

impl BleAdvertisementPublisher {
    pub fn generation(&self) -> u64 { self.generation }

    /// 成功表示更新已进入当前广播工作者的最新值槽；不是原生广播送达保证。
    pub fn publish_a2(&self, payload: Vec<u8>) -> SdkResult<()> {
        sdk_require!(payload.is_empty() || (8..=u8::MAX as usize).contains(&payload.len()), InvalidArgument, "FCC0 广播业务数据长度无效");
        self.update(|state| {
            if !payload.is_empty() { self.require_business_advertising()?; }
            state.a2_payload = payload;
            Ok(())
        })
    }

    /// 用当前认证代次的密钥提交 FCC0 A2 明文，密钥及协议 IV 由 SDK 管理。
    pub fn publish_encrypted_a2(&self, clear: &[u8]) -> SdkResult<()> {
        sdk_require!((1..=u8::MAX as usize - 8).contains(&clear.len()), InvalidArgument, "FCC0 广播业务数据长度无效");
        self.update(|state| {
            let authenticated = self.require_business_advertising()?;
            let key = authenticated.advertising_key().ok_or_else(|| {
                super::super::SdkError::new(super::super::SdkErrorCode::AuthenticationFailed, "认证代次密钥不可用")
            })?;
            state.last_a2_iv = state.last_a2_iv.wrapping_add(1).max(1);
            let mut encryptor = crate::wire::adv_crypto::AdvertisingEncryptor::new(key, state.last_a2_iv);
            state.a2_payload = encryptor.encrypt_fcc0_payload(clear);
            Ok(())
        })
    }

    /// 当前角色须实际支持扩展广播，legacy 广播无法承载 A2。
    pub fn can_publish_a2(&self) -> bool {
        !self.stop.is_stopped() && self.require_business_advertising().is_ok()
    }

    fn require_business_advertising(&self) -> SdkResult<Arc<AuthenticatedGeneration>> {
        sdk_require!(self.roles.extended_advertising_active(self.generation), ServiceUnavailable, "FCC0 扩展广播不可用");
        self.authenticated.as_ref().and_then(Weak::upgrade).filter(|auth| auth.is_usable())
            .ok_or_else(|| super::super::SdkError::new(super::super::SdkErrorCode::AuthenticationFailed, "BLE 广播身份尚未认证"))
    }

    /// 宿主属性变更后可重新生成当前广播，同时保留最近的业务 A2 数据。
    pub fn refresh(&self) -> SdkResult<()> { self.update(|_| Ok(())) }

    fn update(&self, update: impl FnOnce(&mut RunState) -> SdkResult<()>) -> SdkResult<()> {
        sdk_require!(!self.stop.is_stopped(), Disconnected, "BLE 广播更新句柄已失效");
        {
            let mut state = self.extensions.state.lock()?;
            sdk_require!(!self.stop.is_stopped(), Disconnected, "BLE 广播更新句柄已失效");
            sdk_require!(state.generation == Some(self.generation) && state.identity_revision == self.identity_revision, Disconnected, "BLE 广播更新句柄已失效");
            update(&mut state)?;
            state.advertisement_revision = state.advertisement_revision.wrapping_add(1);
        }
        self.ble_wake_seq.fetch_add(1, Ordering::Release);
        self.ble_worker_notify.notify_waiters();
        Ok(())
    }
}

impl InterconnectEngine {
    pub fn register_ble_driver_factory(&self, factory: Arc<dyn BleDriverFactory>) -> SdkResult<()> {
        let lifecycle = self.inner.lock_lifecycle()?;
        sdk_require!(matches!(lifecycle.state, EngineState::Created | EngineState::Stopped), InvalidState, "BLE 驱动工厂应在启动前注册");
        sdk_require!(self.inner.drivers.ble.is_none(), InvalidState, "已提供固定 BLE 驱动");
        self.inner.ble_extensions.driver_factory.with(|slot| {
            sdk_require!(slot.is_none(), InvalidState, "BLE 驱动工厂已注册");
            *slot = Some(factory);
            Ok(())
        })
    }

    /// 工厂每代次只构造一次业务特征定义；SDK 将其与通用外设配置合并后原子注册。
    pub fn register_ble_peripheral_factory(&self, factory: Arc<BlePeripheralFactory>) -> SdkResult<()> {
        let lifecycle = self.inner.lock_lifecycle()?;
        sdk_require!(matches!(lifecycle.state, EngineState::Created | EngineState::Stopped), InvalidState, "BLE 外设扩展应在启动前注册");
        self.inner.ble_extensions.peripheral_factories.with(|factories| factories.push(factory));
        Ok(())
    }

    /// 订阅 SDK 唯一扫描器的原始观察。慢消费者只丢弃自己的观察，不阻塞发现与其他消费者。
    pub fn subscribe_ble_observations(&self, capacity: usize) -> mpsc::Receiver<BleObservation> {
        let capacity = capacity.clamp(1, 256);
        let (tx, rx) = mpsc::channel(capacity);
        let Ok(mut state) = self.inner.ble_extensions.state.lock() else {
            return rx;
        };
        state.observations.retain(|observation| observation.observed_at.elapsed() <= Duration::from_secs(60));
        let skip = state.observations.len().saturating_sub(capacity);
        for observation in state.observations.iter().skip(skip) { let _ = tx.try_send(observation.clone()); }
        state.subscribers.retain(|subscriber| !subscriber.is_closed());
        state.subscribers.push(tx);
        rx
    }

    /// 取得当前已运行广播的业务更新句柄；无账号、无广告角色或代次已停止时不可发布。
    pub fn ble_advertisement_publisher(&self) -> Option<BleAdvertisementPublisher> {
        let lifecycle = self.inner.lifecycle.lock().ok()?;
        let run = lifecycle.run.as_ref()?;
        let snapshot = self.inner.host_snapshot.lock().ok()?;
        if snapshot.account.is_none() || run.identity_revision != snapshot.identity_revision
            || run.stop.is_stopped() || !self.inner.ble.manufacturer_active(lifecycle.generation) { return None; }
        Some(BleAdvertisementPublisher {
            extensions: self.inner.ble_extensions.clone(),
            generation: lifecycle.generation,
            identity_revision: snapshot.identity_revision,
            stop: run.stop.clone(),
            roles: self.inner.ble.clone(),
            authenticated: run.authenticated.as_ref().map(Arc::downgrade),
            ble_wake_seq: self.inner.ble_wake_seq.clone(),
            ble_worker_notify: self.inner.ble_worker_notify.clone(),
        })
    }
}
