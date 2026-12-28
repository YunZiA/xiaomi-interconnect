//! 单次 BLE 运行的角色所有权。适配器、观察、广播与服务端由同一代次管理，
//! 诊断能力从实际持有的角色推导，旧代次不能覆盖新代次的句柄。

use super::{BleSessionManager, XiaomiAdvPayloadBuilder, XiaomiBleAdvertisement, continuity_gatt_notifications};
use crate::driver_api::{
    BleAdapterInfo, BleAdvertiseSession, BleCapabilities, BleDriver, BleScanConfig,
    BleScanObservation, BleScanSession, BleStatus, GattConnectionId, GattNotificationTarget,
    GattPeripheralSession, GattServiceConfig,
};
use crate::util::lock_policy::CacheMutex;
use std::sync::Arc;
use tokio::sync::mpsc;

pub struct BleRoles {
    state: CacheMutex<RoleState>,
    scan_operation: tokio::sync::Mutex<()>,
    adv_operation: tokio::sync::Mutex<()>,
    peripheral_operation: tokio::sync::Mutex<()>,
}

impl Default for BleRoles {
    fn default() -> Self {
        Self {
            state: CacheMutex::with_repair(RoleState::default(), "BLE 角色状态", repair_role_state),
            scan_operation: tokio::sync::Mutex::new(()),
            adv_operation: tokio::sync::Mutex::new(()),
            peripheral_operation: tokio::sync::Mutex::new(()),
        }
    }
}

fn repair_role_state(state: &mut RoleState) {
    let old = std::mem::take(state);
    if let Some(manager) = &old.sessions {
        manager.deactivate();
    }
    if let Some(peripheral) = &old.resources.peripheral {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| peripheral.deactivate())).is_err() {
            tracing::error!("BLE 角色状态自愈时撤销外设异常");
        }
    }
}

#[derive(Default)]
struct RoleState {
    generation: Option<u64>,
    driver: Option<Arc<dyn BleDriver>>,
    sessions: Option<Arc<BleSessionManager>>,
    info: Option<BleAdapterInfo>,
    resources: RoleResources,
    failure: Option<BleStatus>,
    last_capabilities: BleCapabilities,
    advertiser_updating: Option<bool>,
}

#[derive(Default)]
pub struct RoleResources {
    scanner: Option<Box<dyn BleScanSession>>,
    advertiser: Option<Box<dyn BleAdvertiseSession>>,
    peripheral: Option<Box<dyn GattPeripheralSession>>,
    sessions: Option<Arc<BleSessionManager>>,
}

impl RoleResources {
    pub async fn stop(mut self) {
        if let Some(sessions) = self.sessions.take() {
            sessions.request_stop();
        }
        if let Some(mut scanner) = self.scanner.take() {
            let _ = scanner.stop().await;
        }
        if let Some(mut advertiser) = self.advertiser.take() {
            let _ = advertiser.stop().await;
        }
        if let Some(mut peripheral) = self.peripheral.take() {
            let _ = peripheral.stop().await;
        }
    }
}

impl RoleState {
    fn current_capabilities(&self) -> BleCapabilities {
        let driver = self.driver.as_ref().map(|driver| driver.capabilities()).unwrap_or_default();
        BleCapabilities {
            observe: self.resources.scanner.is_some(),
            connect: self.sessions.is_some() && driver.connect,
            serve: self.resources.peripheral.is_some(),
            advertise_manufacturer: self.resources.advertiser.is_some() || self.advertiser_updating.is_some(),
            advertise_connectable: self.resources.peripheral.is_some(),
            extended_advertising: self.extended_advertising(),
            mtu_hint: driver.mtu_hint,
        }
    }

    fn extended_advertising(&self) -> bool {
        self.resources.advertiser.as_ref().map(|role| role.extended_supported())
            .or(self.advertiser_updating).unwrap_or(false)
    }

    fn drain(&mut self) -> RoleResources {
        let capabilities = self.current_capabilities();
        if self.generation.is_some() {
            self.last_capabilities = capabilities;
        }
        self.generation = None;
        self.advertiser_updating = None;
        self.driver = None;
        if let Some(sessions) = self.sessions.take() {
            sessions.deactivate();
            self.resources.sessions = Some(sessions);
        }
        if let Some(peripheral) = &self.resources.peripheral {
            peripheral.deactivate();
        }
        std::mem::take(&mut self.resources)
    }
}

impl BleRoles {
    pub fn begin(&self, generation: u64) -> RoleResources {
        let mut state = self.state.lock();
        let old = state.drain();
        state.generation = Some(generation);
        state.failure = None;
        old
    }

    pub fn finish(&self, generation: u64) -> Option<RoleResources> {
        let mut state = self.state.lock();
        (state.generation == Some(generation)).then(|| state.drain())
    }

    /// 只用于尚未提交的启动代次。丢弃可能因为原生回调 panic 而毒化的角色状态，不读取其中的能力声明。
    pub(crate) fn abort_start(&self, generation: u64) -> Option<RoleResources> {
        let mut state = self.state.lock();
        if state.generation != Some(generation) { return None; }
        let old = std::mem::take(&mut *state);
        drop(state);
        let mut resources = old.resources;
        if let Some(manager) = old.sessions { resources.sessions = Some(manager); }
        if let Some(manager) = &resources.sessions { manager.deactivate(); }
        if let Some(peripheral) = &resources.peripheral {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| peripheral.deactivate())).is_err() {
                tracing::error!("启动失败后撤销 BLE 外设异常");
            }
        }
        Some(resources)
    }

    pub fn stop(&self) -> RoleResources {
        self.state.lock().drain()
    }

    pub fn install_driver(
        &self,
        generation: u64,
        driver: Arc<dyn BleDriver>,
    ) -> Option<Arc<BleSessionManager>> {
        let mut state = self.state.lock();
        if state.generation != Some(generation) || state.driver.is_some() {
            return None;
        }
        state.info = driver.local_adapter_info();
        state.driver = Some(driver.clone());
        let sessions = Arc::new(BleSessionManager::new(driver));
        state.sessions = Some(sessions.clone());
        Some(sessions)
    }

    /// 中心角色的连接入口；停止后立即不可用，不保留过期的平台适配器。
    pub fn link(&self) -> Option<Arc<BleSessionManager>> {
        let state = self.state.lock();
        state.driver.as_ref()?.capabilities().connect.then(|| state.sessions.clone()).flatten()
    }

    fn driver_for(&self, generation: u64) -> anyhow::Result<Arc<dyn BleDriver>> {
        let state = self.state.lock();
        anyhow::ensure!(state.generation == Some(generation), "BLE 运行代次已失效");
        state
            .driver
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("BLE 适配器不可用"))
    }

    pub fn set_failure(&self, generation: u64, failure: BleStatus) {
        let mut state = self.state.lock();
        if state.generation == Some(generation) {
            state.failure = Some(failure);
        }
    }

    pub fn generation(&self) -> Option<u64> {
        self.state.lock().generation
    }

    pub(crate) fn manufacturer_supported(&self, generation: u64) -> bool {
        let state = self.state.lock();
        state.generation == Some(generation) && state.driver.as_ref().is_some_and(|driver| driver.capabilities().advertise_manufacturer)
    }

    pub(crate) fn manufacturer_active(&self, generation: u64) -> bool {
        let state = self.state.lock();
        state.generation == Some(generation) && (state.resources.advertiser.is_some() || state.advertiser_updating.is_some())
    }

    pub(crate) fn extended_advertising_active(&self, generation: u64) -> bool {
        let state = self.state.lock();
        state.generation == Some(generation) && state.extended_advertising()
    }

    pub fn update_info(&self, expected_generation: Option<u64>, info: Option<BleAdapterInfo>) -> bool {
        let mut state = self.state.lock();
        if state.generation == expected_generation && state.info != info {
            tracing::debug!("BLE 适配器诊断信息已更新");
            state.info = info;
            return true;
        }
        false
    }

    pub fn snapshot(&self) -> (BleStatus, Option<BleAdapterInfo>) {
        let state = self.state.lock();
        let capabilities = state.current_capabilities();
        // 驱动存活时实时读取其当前适配器状态，避免开关蓝牙后继续返回安装时刻的静态快照。
        let info = state
            .driver
            .as_ref()
            .and_then(|driver| driver.local_adapter_info())
            .or_else(|| state.info.clone());
        let status = if let Some(failure) = state.failure.as_ref() {
            failure.clone()
        } else if capabilities.observe || capabilities.connect || capabilities.serve || capabilities.advertise_manufacturer {
            BleStatus::Running {
                capabilities,
                adapter: info
                    .as_ref()
                    .map(|i| i.name.clone())
                    .filter(|n| !n.is_empty()),
            }
        } else {
            BleStatus::NotStarted {
                capabilities: if state.generation.is_some() {
                    capabilities
                } else {
                    state.last_capabilities
                },
            }
        };
        (status, info)
    }

    pub async fn peripheral(
        &self,
        generation: u64,
        config: GattServiceConfig,
    ) -> anyhow::Result<()> {
        let _operation = self.peripheral_operation.lock().await;
        let driver = self.driver_for(generation)?;
        anyhow::ensure!(self.state.lock().resources.peripheral.is_none(), "BLE 外设已启动");
        let mut server = driver.start_peripheral(config).await?;
        {
            let mut state = self.state.lock();
            if state.generation == Some(generation) {
                state.resources.peripheral = Some(server);
                return Ok(());
            }
        }
        server.stop().await;
        anyhow::bail!("BLE 运行代次已失效")
    }

    pub async fn observe(
        &self,
        generation: u64,
        tx: mpsc::Sender<BleScanObservation>,
    ) -> anyhow::Result<()> {
        let _operation = self.scan_operation.lock().await;
        let driver = self.driver_for(generation)?;
        anyhow::ensure!(self.state.lock().resources.scanner.is_none(), "BLE 扫描已启动");
        let mut scanner = driver.start_scanner(BleScanConfig {
            mode: Default::default(), filter: XiaomiBleAdvertisement::scan_filter(), observations: tx,
        }).await?;
        {
            let mut state = self.state.lock();
            if state.generation == Some(generation) {
                state.resources.scanner = Some(scanner);
                return Ok(());
            }
        }
        scanner.stop().await;
        anyhow::bail!("BLE 运行代次已失效")
    }

    /// 广播的初次注册和后续更新共用入口；异步操作期间不持有状态锁。
    pub async fn advertise(
        &self,
        generation: u64,
        builder: &XiaomiAdvPayloadBuilder,
    ) -> anyhow::Result<()> {
        let _operation = self.adv_operation.lock().await;
        let driver = self.driver_for(generation)?;
        let config = builder.driver_config();
        let existing = {
            let mut state = self.state.lock();
            anyhow::ensure!(state.generation == Some(generation), "BLE 运行代次已失效");
            let existing = state.resources.advertiser.take();
            // 更新期间仍保持原广播能力，避免暂时借出的角色令业务发布句柄失效。
            state.advertiser_updating = existing.as_ref().map(|role| role.extended_supported());
            existing
        };
        let (mut advertiser, result) = match existing {
            Some(mut advertiser) => {
                let result = advertiser.update(config).await;
                (advertiser, result)
            }
            None => (driver.start_advertiser(config).await?, Ok(())),
        };
        if let Err(err) = result {
            {
                let mut state = self.state.lock();
                if state.generation == Some(generation) { state.advertiser_updating = None; }
            }
            advertiser.stop().await;
            return Err(err);
        }
        {
            let mut state = self.state.lock();
            if state.generation == Some(generation) {
                state.advertiser_updating = None;
                state.resources.advertiser = Some(advertiser);
                return Ok(());
            }
        }
        advertiser.stop().await;
        anyhow::bail!("BLE 运行代次已失效")
    }

    /// 通过指定运行代次的外设发送通知，旧处理任务不能访问新外设。
    pub fn accepts_connection(&self, generation: u64, peer: &str) -> bool {
        let state = self.state.lock();
        state.generation == Some(generation) && state.resources.peripheral.as_ref()
            .is_some_and(|server| server.connection_active(&GattConnectionId(peer.into())))
    }

    pub fn notify(&self, generation: u64, peer: &str, packet: &[u8], reset_seq: bool) {
        if let Err(error) = self.try_notify(generation, peer, packet, reset_seq) {
            tracing::debug!(?error, "GATT 通知投递失败");
        }
    }

    pub(crate) fn try_notify(&self, generation: u64, peer: &str, packet: &[u8], reset_seq: bool) -> crate::driver_api::GattResult<()> {
        use crate::driver_api::GattRequestError;
        let state = self.state.lock();
        if state.generation != Some(generation) || peer.is_empty() {
            return Err(GattRequestError::Disconnected);
        }
        if let Some(server) = state.resources.peripheral.as_ref() {
            let connection = GattConnectionId(peer.into());
            if !server.connection_active(&connection) { return Err(GattRequestError::Disconnected); }
            // WinRT 支持按连接定向；BlueZ 现有特征通知 API 不暴露订阅者身份，
            // 明确保留这一路径的兼容广播行为。协议认证和加密由 Core / 会话层负责。
            let target = if server.supports_connection_target() {
                GattNotificationTarget::Connection(connection)
            } else {
                GattNotificationTarget::AllSubscribers
            };
            server.queue_notifications(continuity_gatt_notifications(packet, reset_seq, target))
        } else {
            Err(GattRequestError::Disconnected)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{
        BleAddress, BleAdvConfig, BleEndpoint, BlePeerPolicy, BoxFuture, ConnectionAdmission,
        GattConnection, GattConnector,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DynamicInfoDriver {
        powered: Arc<AtomicBool>,
    }

    impl GattConnector for DynamicInfoDriver {
        fn endpoint_for_address(&self, _address: BleAddress) -> Option<BleEndpoint> {
            None
        }
        fn owns_endpoint(&self, _endpoint: &BleEndpoint) -> bool {
            false
        }
        fn is_connected<'a>(&'a self, _endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn open<'a>(
            &'a self,
            _endpoint: BleEndpoint,
            _admission: ConnectionAdmission<'a>,
            _policy: &'a dyn BlePeerPolicy,
        ) -> BoxFuture<'a, anyhow::Result<GattConnection>> {
            Box::pin(async { anyhow::bail!("fixture") })
        }
    }

    impl BleDriver for DynamicInfoDriver {
        fn capabilities(&self) -> BleCapabilities {
            BleCapabilities {
                connect: true,
                ..Default::default()
            }
        }
        fn local_adapter_info(&self) -> Option<BleAdapterInfo> {
            Some(BleAdapterInfo {
                name: "FixtureAdapter".into(),
                address: None,
                powered: self.powered.load(Ordering::Acquire),
                discoverable: false,
                pairable: false,
            })
        }
        fn start_scanner(
            &self,
            _config: BleScanConfig,
        ) -> BoxFuture<'_, anyhow::Result<Box<dyn BleScanSession>>> {
            Box::pin(async { anyhow::bail!("fixture") })
        }
        fn start_advertiser(
            &self,
            _config: BleAdvConfig,
        ) -> BoxFuture<'_, anyhow::Result<Box<dyn BleAdvertiseSession>>> {
            Box::pin(async { anyhow::bail!("fixture") })
        }
        fn start_peripheral(
            &self,
            _config: GattServiceConfig,
        ) -> BoxFuture<'_, anyhow::Result<Box<dyn GattPeripheralSession>>> {
            Box::pin(async { anyhow::bail!("fixture") })
        }
    }

    #[test]
    fn snapshot_reads_live_adapter_info_from_active_driver() {
        let powered = Arc::new(AtomicBool::new(true));
        let roles = BleRoles::default();
        roles.begin(1);
        roles
            .install_driver(
                1,
                Arc::new(DynamicInfoDriver {
                    powered: Arc::clone(&powered),
                }),
            )
            .expect("应成功安装测试驱动");

        assert_eq!(roles.snapshot().1.map(|info| info.powered), Some(true));
        powered.store(false, Ordering::Release);
        assert_eq!(roles.snapshot().1.map(|info| info.powered), Some(false));
    }

    #[test]
    fn stale_generation_cannot_finish_or_replace_current_roles() {
        let roles = BleRoles::default();
        roles.begin(1);
        roles.stop();
        roles.begin(3);
        roles.set_failure(
            1,
            BleStatus::Failed {
                error: "旧代次".into(),
            },
        );
        assert!(roles.finish(1).is_none());
        assert!(matches!(roles.snapshot().0, BleStatus::NotStarted { .. }));
        assert!(roles.finish(3).is_some());
    }
}
