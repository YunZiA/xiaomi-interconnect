//! BlueZ（Linux）GATT 客户端后端：连接、写特征、通知订阅。

mod connect;
pub(super) use connect::Connector;

use super::backend::{AddressType, RemoteCharacteristic, RemoteDevice};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_stream::StreamExt;
use tracing::{debug, info};

use interconnect_core::driver_api::BleAddress as Address;
use interconnect_core::driver_api::{BlePeerPolicy, BleScanObservation, GattNotifications};
use interconnect_core::driver_api::{BoxFuture, GattConnectPending, GattLink};

/// 一个已定位到 Xiaomi 主写/通知特征的 BlueZ 连接。
pub struct Link {
    /// 只用于保活：BlueZ 特征句柄依赖设备句柄存活。
    _device: Arc<dyn RemoteDevice>,
    primary_char: Box<dyn RemoteCharacteristic>,
    notify_char: Box<dyn RemoteCharacteristic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeConnectMode {
    Random,
    Public,
}

struct EndpointEvidence {
    mode: Option<LeConnectMode>,
    observation: BleScanObservation,
}

fn le_connect_mode(
    address_type: Option<AddressType>,
    has_xiaomi_service_data: bool,
) -> Option<LeConnectMode> {
    match address_type {
        Some(AddressType::LeRandom) => Some(LeConnectMode::Random),
        Some(AddressType::LePublic) if has_xiaomi_service_data => Some(LeConnectMode::Public),
        _ => None,
    }
}

async fn endpoint_evidence(
    device: &dyn RemoteDevice,
    policy: &dyn BlePeerPolicy,
) -> EndpointEvidence {
    let observation = BleScanObservation {
        address: device.address(),
        service_data: device
            .service_data()
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        manufacturer_data: device
            .manufacturer_data()
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        ..Default::default()
    };
    EndpointEvidence {
        mode: le_connect_mode(
            device.address_type().await.ok(),
            policy.has_le_evidence(&observation),
        ),
        observation,
    }
}

fn same_ble_peer(
    target: &EndpointEvidence,
    candidate: &EndpointEvidence,
    policy: &dyn BlePeerPolicy,
) -> bool {
    candidate.mode.is_some()
        && policy.same_observed_peer(&target.observation, &candidate.observation)
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    struct FixturePolicy;
    impl BlePeerPolicy for FixturePolicy {
        fn gatt_profiles(&self) -> &[interconnect_core::driver_api::GattClientProfile] {
            &[]
        }
        fn has_le_evidence(&self, _: &BleScanObservation) -> bool {
            true
        }
        fn has_peer_hint(&self, observation: &BleScanObservation) -> bool {
            !observation.manufacturer_data.is_empty()
        }
        fn same_observed_peer(
            &self,
            target: &BleScanObservation,
            candidate: &BleScanObservation,
        ) -> bool {
            target.manufacturer_data == candidate.manufacturer_data
        }
    }

    fn evidence(
        id: [u8; 4],
        hash: [u8; 2],
        kind: u8,
        mode: Option<LeConnectMode>,
    ) -> EndpointEvidence {
        let mut bytes = id.to_vec();
        bytes.extend(hash);
        bytes.push(kind);
        EndpointEvidence {
            mode,
            observation: BleScanObservation {
                manufacturer_data: [(0x1234, bytes)].into_iter().collect(),
                ..Default::default()
            },
        }
    }

    #[test]
    fn classic_and_unproven_public_addresses_have_no_connection_mode() {
        assert_eq!(le_connect_mode(Some(AddressType::BrEdr), true), None);
        assert_eq!(le_connect_mode(Some(AddressType::LePublic), false), None);
        assert_eq!(le_connect_mode(None, true), None);
        assert_eq!(
            le_connect_mode(Some(AddressType::LePublic), true),
            Some(LeConnectMode::Public)
        );
        assert_eq!(
            le_connect_mode(Some(AddressType::LeRandom), false),
            Some(LeConnectMode::Random)
        );
    }

    #[test]
    fn sibling_requires_matching_identity_and_le_evidence_not_name() {
        let target = evidence([1, 2, 3, 4], [5, 6], 1, Some(LeConnectMode::Random));
        assert!(same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 6], 1, Some(LeConnectMode::Random)),
            &FixturePolicy
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 5], [5, 6], 1, Some(LeConnectMode::Random)),
            &FixturePolicy
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 7], 1, Some(LeConnectMode::Random)),
            &FixturePolicy
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 6], 4, Some(LeConnectMode::Random)),
            &FixturePolicy
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 6], 1, None),
            &FixturePolicy
        ));
    }
}

const RANDOM_LE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RANDOM_LE_RETRY_BACKOFFS: &[Duration] =
    &[Duration::from_millis(300), Duration::from_millis(600)];

impl Link {
    /// 连接目标设备并按调用方的优先级定位写/通知特征。
    ///
    /// 返回 `(Link, 实际使用的地址, 特征组索引)`：对端可能换了 RPA，
    /// 上层需要用实际地址更新缓存。
    pub(super) async fn open(
        connector: &mut Connector,
        preferred_addr: Address,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        policy: &dyn BlePeerPolicy,
    ) -> Result<(Self, Address, usize)> {
        if !can_connect() {
            anyhow::bail!("BLE peer admission expired before opening LE endpoint");
        }
        let adapter = &connector.adapter;
        let device = adapter
            .device(preferred_addr)
            .context("Failed to get device from adapter")?;
        let target = endpoint_evidence(device.as_ref(), policy).await;
        let mut connected = if target.mode == Some(LeConnectMode::Random)
            && device.is_connected().await.unwrap_or(false)
            && device.address_type().await.ok() == Some(AddressType::LeRandom)
        {
            Some(device.clone())
        } else {
            None
        };
        let mut siblings = Vec::new();
        if connected.is_none() && policy.has_peer_hint(&target.observation) {
            for address in adapter.device_addresses().await.unwrap_or_default() {
                if address.0 == preferred_addr.0 {
                    continue;
                }
                let Ok(candidate) = adapter.device(address) else {
                    continue;
                };
                let evidence = endpoint_evidence(candidate.as_ref(), policy).await;
                if same_ble_peer(&target, &evidence, policy) {
                    if let Some(mode) = evidence.mode {
                        siblings.push((candidate, mode));
                    }
                }
            }
        }

        // 已连接的同设备随机地址可直接复用；public 的 Connected 不证明当前 bearer 为 LE。
        for (candidate, mode) in &siblings {
            if *mode == LeConnectMode::Random
                && candidate.is_connected().await.unwrap_or(false)
                && candidate.address_type().await.ok() == Some(AddressType::LeRandom)
            {
                connected = Some(candidate.clone());
                break;
            }
        }
        let mut last_error = None;
        if connected.is_none() {
            if let Some(mode) = target.mode {
                match connector.connect(
                    &device,
                    mode,
                    RANDOM_LE_CONNECT_TIMEOUT,
                    RANDOM_LE_RETRY_BACKOFFS,
                    can_connect,
                )
                .await {
                    Ok(link) => connected = Some(link),
                    Err(error) if error.is::<GattConnectPending>() => return Err(error),
                    Err(error) => last_error = Some(error),
                }
            } else {
                last_error = Some(anyhow::anyhow!("不支持或无法识别的 LE 地址类型"));
            }
        }
        if connected.is_none() {
            for (candidate, mode) in siblings {
                match connector.connect(
                    &candidate,
                    mode,
                    Duration::from_secs(3),
                    &[],
                    can_connect,
                )
                .await
                {
                    Ok(link) => {
                        connected = Some(link);
                        break;
                    }
                    Err(error) if error.is::<GattConnectPending>() => return Err(error),
                    Err(error) => {
                        last_error = Some(error);
                    }
                }
            }
        }
        if !can_connect() {
            anyhow::bail!("BLE peer admission expired during LE connection");
        }
        let device = connected.ok_or_else(|| {
            last_error.unwrap_or_else(|| anyhow::anyhow!("没有可连接的 LE 端点"))
        })?;
        let active_addr = device.address();
        if active_addr != preferred_addr {
            info!("已通过同一设备的候选 LE 端点连接");
        }
        // 最多等待 4 秒，由 BlueZ 完成 GATT 服务解析。
        for _ in 0..80 {
            anyhow::ensure!(can_connect(), "GATT 服务发现期间准入已撤销");
            if device.is_services_resolved().await.unwrap_or(false) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }

        debug!("开始发现 GATT 服务");
        let mut found = None;
        'profiles: for (index, profile) in policy.gatt_profiles().iter().enumerate() {
            for service in device.services().await? {
                if service.uuid().await? != profile.service_uuid {
                    continue;
                }
                let mut primary = None;
                let mut notify = None;
                for characteristic in service.characteristics().await? {
                    let uuid = characteristic.uuid().await?;
                    if uuid == profile.write_uuid {
                        primary = Some(characteristic);
                    } else if uuid == profile.notify_uuid {
                        notify = Some(characteristic);
                    }
                }
                if let (Some(primary), Some(notify)) = (primary, notify) {
                    found = Some((primary, notify, index));
                    break 'profiles;
                }
            }
        }
        let (primary_char, notify_char, profile_index) = found.context("未找到完整 GATT 特征组")?;

        info!("已定位小米互联 GATT 主写和通知特征");
        Ok((
            Self {
                _device: device,
                primary_char,
                notify_char,
            },
            active_addr,
            profile_index,
        ))
    }
}

impl GattLink for Link {
    /// BlueZ 自己按 MTU 分片，单帧尺寸保持 400 字节即可。
    fn frame_payload_capacity(&self, requested: usize, _overhead: usize) -> usize {
        requested
    }

    /// BlueZ 的物理连接可能由其他会话共用，此处不主动断开。
    fn invalidate(&self) {}

    /// 不含上层封装的写片段同样交给 BlueZ 分片。
    fn fragment_capacity(&self, requested: usize) -> usize {
        requested
    }

    /// 写一个 ATT 片段；`with_response = true` 时等待对端 ATT Write Response。
    fn write_fragment<'a>(
        &'a self,
        chunk: &'a [u8],
        with_response: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if with_response {
                match self.primary_char.write_with_response(chunk).await {
                    Ok(()) => Ok(()),
                    Err(_) => {
                        self.primary_char
                            .write(chunk)
                            .await
                            .context("Characteristic write failed")?;
                        sleep(Duration::from_millis(30)).await;
                        Ok(())
                    }
                }
            } else {
                self.primary_char
                    .write(chunk)
                    .await
                    .context("Characteristic write failed")
            }
        })
    }

    /// 订阅通知特征，并用后台任务把 D-Bus 流转成 `mpsc`。
    fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>> {
        Box::pin(async move {
            let stream = self
                .notify_char
                .notify()
                .await
                .context("Failed to subscribe to notify stream")?;
            self.notify_char.enable_client_configuration().await;
            let (tx, rx) = mpsc::channel(64);
            let handle = tokio::spawn(async move {
                tokio::pin!(stream);
                while let Some(data) = stream.next().await {
                    if tx.send(data).await.is_err() {
                        break;
                    }
                }
            });
            Ok(GattNotifications::new(rx, Some(handle)))
        })
    }
}

#[cfg(test)]
mod connect_retry_tests {
    use super::*;
    use crate::ble::backend::{DeviceChange, DiscoveryBackend, DiscoveryEvent, EventStream, RemoteService};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use uuid::Uuid;

    struct MockDevice {
        addr: Address,
        fail_until_attempt: usize,
        attempts: AtomicUsize,
        connected: AtomicBool,
        delay: Duration,
        external: bool,
    }

    impl RemoteDevice for MockDevice {
        fn address(&self) -> Address { self.addr }
        fn address_type(&self) -> BoxFuture<'_, Result<AddressType>> {
            Box::pin(async { Ok(AddressType::LeRandom) })
        }
        fn is_connected(&self) -> BoxFuture<'_, Result<bool>> {
            Box::pin(async { Ok(self.connected.load(Ordering::Acquire)) })
        }
        fn connect(&self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async {
                let attempt = self.attempts.fetch_add(1, Ordering::AcqRel);
                if !self.delay.is_zero() {
                    sleep(self.delay).await;
                }
                #[cfg(feature = "bluer-backend")]
                if self.external {
                    return Err(bluer::Error { kind: bluer::ErrorKind::InProgress, message: String::new() }.into());
                }
                if attempt < self.fail_until_attempt {
                    anyhow::bail!("模拟原生连接失败");
                }
                self.connected.store(true, Ordering::Release);
                Ok(())
            })
        }
        fn is_services_resolved(&self) -> BoxFuture<'_, Result<bool>> { Box::pin(async { Ok(true) }) }
        fn rssi(&self) -> BoxFuture<'_, Result<Option<i16>>> { Box::pin(async { Ok(None) }) }
        fn name(&self) -> BoxFuture<'_, Result<Option<String>>> { Box::pin(async { Ok(None) }) }
        fn alias(&self) -> BoxFuture<'_, Result<String>> { Box::pin(async { Ok(String::new()) }) }
        fn service_data(&self) -> BoxFuture<'_, Result<Option<HashMap<Uuid, Vec<u8>>>>> {
            Box::pin(async { Ok(None) })
        }
        fn manufacturer_data(&self) -> BoxFuture<'_, Result<Option<HashMap<u16, Vec<u8>>>>> {
            Box::pin(async { Ok(None) })
        }
        fn events(&self) -> BoxFuture<'_, Result<EventStream<'_, DeviceChange>>> {
            Box::pin(async move {
                assert!(self.external);
                if self.fail_until_attempt == 0 {
                    self.connected.store(true, Ordering::Release);
                }
                Ok(Box::pin(tokio_stream::pending()) as EventStream<'_, DeviceChange>)
            })
        }
        fn services(&self) -> BoxFuture<'_, Result<Vec<Box<dyn RemoteService>>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[derive(Default)]
    struct MockBackend {
        devices: Mutex<HashMap<Address, Arc<dyn RemoteDevice>>>,
        initiating: Mutex<Option<bool>>,
    }

    impl DiscoveryBackend for MockBackend {
        fn le_initiating(&self, _: Address) -> Option<bool> {
            *self.initiating.lock().unwrap()
        }
        fn set_discovery_filter(&self, _: bool) -> BoxFuture<'_, Result<()>> { Box::pin(async { Ok(()) }) }
        fn discover_devices(&self) -> BoxFuture<'_, Result<EventStream<'_, DiscoveryEvent>>> {
            unreachable!("fixture unused")
        }
        fn device_addresses(&self) -> BoxFuture<'_, Result<Vec<Address>>> {
            Box::pin(async { Ok(self.devices.lock().unwrap().keys().copied().collect()) })
        }
        fn device(&self, address: Address) -> Result<Arc<dyn RemoteDevice>> {
            self.devices.lock().unwrap().get(&address).cloned().context("missing fixture device")
        }
        fn connect_public_le(&self, _: Address) -> BoxFuture<'_, Result<Arc<dyn RemoteDevice>>> {
            Box::pin(async { anyhow::bail!("public unsupported") })
        }
    }

    fn connector() -> Connector {
        Connector::new(Arc::new(MockBackend::default()))
    }

    fn fixture(fail_until_attempt: usize, delay: Duration) -> MockDevice {
        MockDevice {
            addr: Address([2, 0, 0, 0, 0, 1]), fail_until_attempt, delay,
            attempts: AtomicUsize::new(0), connected: AtomicBool::new(false), external: false,
        }
    }

    async fn connect(connector: &mut Connector, device: &Arc<MockDevice>) -> Result<Arc<dyn RemoteDevice>> {
        connector.connect(&(device.clone() as Arc<dyn RemoteDevice>), LeConnectMode::Random,
            RANDOM_LE_CONNECT_TIMEOUT, RANDOM_LE_RETRY_BACKOFFS, &|| true).await
    }

    #[tokio::test(start_paused = true)]
    async fn connected_public_device_never_substitutes_an_unverified_bearer_for_le() {
        let mut gate = connector();
        let device = Arc::new(fixture(0, Duration::ZERO));
        device.connected.store(true, Ordering::Release);
        let result = gate.connect(&(device.clone() as Arc<dyn RemoteDevice>), LeConnectMode::Public,
            RANDOM_LE_CONNECT_TIMEOUT, RANDOM_LE_RETRY_BACKOFFS, &|| true).await;
        assert!(result.is_err());
        assert_eq!(device.attempts.load(Ordering::Acquire), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn only_completed_failures_retry_and_revocation_stops_backoff() {
        let mut gate = connector();
        let device = Arc::new(fixture(2, Duration::ZERO));
        assert_eq!(connect(&mut gate, &device).await.unwrap().address(), device.addr);
        assert_eq!(device.attempts.load(Ordering::Acquire), 3);
        let revoked = Arc::new(fixture(3, Duration::ZERO));
        let start = tokio::time::Instant::now();
        let error = gate.connect(&(revoked.clone() as Arc<dyn RemoteDevice>), LeConnectMode::Random,
            RANDOM_LE_CONNECT_TIMEOUT, RANDOM_LE_RETRY_BACKOFFS,
            &|| start.elapsed() < Duration::from_millis(100)).await.err().unwrap();
        assert!(!error.is::<GattConnectPending>());
        assert_eq!(revoked.attempts.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_keeps_native_attempt_until_final_error_then_allows_fresh_connect() {
        let mut gate = connector();
        let device = Arc::new(fixture(1, Duration::from_secs(21)));
        let start = tokio::time::Instant::now();
        for _ in 0..3 {
            assert!(connect(&mut gate, &device).await.err().unwrap().is::<GattConnectPending>());
        }
        assert_eq!(start.elapsed(), RANDOM_LE_CONNECT_TIMEOUT);
        assert_eq!(device.attempts.load(Ordering::Acquire), 1);
        let other = Arc::new(MockDevice { addr: Address([2, 0, 0, 0, 0, 2]), ..fixture(0, Duration::ZERO) });
        assert!(connect(&mut gate, &other).await.err().unwrap().is::<GattConnectPending>());
        assert_eq!(other.attempts.load(Ordering::Acquire), 0);
        sleep(Duration::from_secs(17)).await;
        assert_eq!(connect(&mut gate, &other).await.unwrap().address(), other.addr);
        assert_eq!(other.attempts.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn missing_reply_releases_the_controller_only_after_observed_kernel_completion() {
        let backend = Arc::new(MockBackend::default());
        *backend.initiating.lock().unwrap() = Some(true);
        let mut gate = Connector::new(backend.clone());
        let stalled = Arc::new(fixture(0, Duration::from_secs(120)));
        let next = Arc::new(fixture(0, Duration::ZERO));
        assert!(connect(&mut gate, &stalled).await.err().unwrap().is::<GattConnectPending>());
        assert!(connect(&mut gate, &next).await.err().unwrap().is::<GattConnectPending>());
        *backend.initiating.lock().unwrap() = None;
        sleep(Duration::from_secs(16)).await;
        assert!(connect(&mut gate, &next).await.err().unwrap().is::<GattConnectPending>());
        assert_eq!(next.attempts.load(Ordering::Acquire), 0);
        *backend.initiating.lock().unwrap() = Some(false);
        assert_eq!(connect(&mut gate, &next).await.unwrap().address(), next.addr);
        assert_eq!(next.attempts.load(Ordering::Acquire), 1);
        sleep(Duration::from_secs(120)).await;
        assert!(!stalled.connected.load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_without_a_previous_match_is_inconclusive_and_live_connect_outlasts_bus_timeout() {
        let backend = Arc::new(MockBackend::default());
        *backend.initiating.lock().unwrap() = Some(false);
        let mut gate = Connector::new(backend.clone());
        let stalled = Arc::new(fixture(0, Duration::from_secs(120)));
        let next = Arc::new(MockDevice { addr: Address([2, 0, 0, 0, 0, 2]), ..fixture(0, Duration::ZERO) });
        assert!(connect(&mut gate, &stalled).await.err().unwrap().is::<GattConnectPending>());
        assert!(connect(&mut gate, &next).await.err().unwrap().is::<GattConnectPending>());
        *backend.initiating.lock().unwrap() = Some(true);
        sleep(Duration::from_secs(41)).await;
        assert!(connect(&mut gate, &next).await.err().unwrap().is::<GattConnectPending>());
        assert_eq!(next.attempts.load(Ordering::Acquire), 0);
        *backend.initiating.lock().unwrap() = Some(false);
        assert_eq!(connect(&mut gate, &next).await.unwrap().address(), next.addr);
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_controller_and_lost_reply_cannot_block_new_peers_forever() {
        let mut gate = connector();
        let stalled = Arc::new(fixture(0, Duration::from_secs(120)));
        let next = Arc::new(MockDevice { addr: Address([2, 0, 0, 0, 0, 2]), ..fixture(0, Duration::ZERO) });
        assert!(connect(&mut gate, &stalled).await.err().unwrap().is::<GattConnectPending>());
        sleep(Duration::from_secs(41)).await;
        assert_eq!(connect(&mut gate, &next).await.unwrap().address(), next.addr);
        assert_eq!(stalled.attempts.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_takeover_uses_remaining_budget_and_late_success_without_reconnecting() {
        let mut gate = connector();
        let device = Arc::new(fixture(0, Duration::from_secs(7)));
        let start = tokio::time::Instant::now();
        assert!(tokio::time::timeout(Duration::from_secs(2), connect(&mut gate, &device)).await.is_err());
        assert!(connect(&mut gate, &device).await.err().unwrap().is::<GattConnectPending>());
        assert_eq!(start.elapsed(), RANDOM_LE_CONNECT_TIMEOUT);
        sleep(Duration::from_secs(3)).await;
        assert_eq!(connect(&mut gate, &device).await.unwrap().address(), device.addr);
        assert_eq!(device.attempts.load(Ordering::Acquire), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_takeover_receives_success_but_revoked_admission_cannot_take_a_link() {
        let mut gate = connector();
        let device = Arc::new(fixture(0, Duration::from_secs(3)));
        assert!(tokio::time::timeout(Duration::from_secs(1), connect(&mut gate, &device)).await.is_err());
        assert_eq!(connect(&mut gate, &device).await.unwrap().address(), device.addr);
        assert_eq!(device.attempts.load(Ordering::Acquire), 1);
        let revoked = Arc::new(fixture(0, Duration::from_secs(1)));
        assert!(gate.connect(&(revoked.clone() as Arc<dyn RemoteDevice>), LeConnectMode::Random,
            RANDOM_LE_CONNECT_TIMEOUT, RANDOM_LE_RETRY_BACKOFFS,
            &|| !revoked.connected.load(Ordering::Acquire)).await.is_err());
        assert_eq!(revoked.attempts.load(Ordering::Acquire), 1);
    }

    #[cfg(feature = "bluer-backend")]
    #[tokio::test(start_paused = true)]
    async fn in_progress_waits_for_connection_without_resubmitting() {
        for completes in [true, false] {
            let mut gate = connector();
            let device = Arc::new(MockDevice { external: true, ..fixture(usize::from(!completes), Duration::ZERO) });
            let result = connect(&mut gate, &device).await;
            if completes {
                assert_eq!(result.unwrap().address(), device.addr);
            } else {
                assert!(result.err().unwrap().is::<GattConnectPending>());
            }
            assert_eq!(device.attempts.load(Ordering::Acquire), 1);
        }
    }
}
