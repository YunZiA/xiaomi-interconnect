//! BlueZ（Linux）GATT 客户端后端：连接、写特征、通知订阅。

use super::backend::{AddressType, DiscoveryBackend, RemoteCharacteristic, RemoteDevice};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_stream::StreamExt;
use tracing::{debug, info};

use interconnect_core::driver_api::BleAddress as Address;
use interconnect_core::driver_api::{BlePeerPolicy, BleScanObservation, GattNotifications};
use interconnect_core::driver_api::{BoxFuture, GattLink};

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

/// 随机地址只属于 LE；public 对象则必须显式选择 LE 地址类型，不能调用通用 Connect。
/// BlueZ Adapter1.ConnectDevice 是可选 API，已存在的双模对象也可能返回 AlreadyExists。
/// 这些情况安全失败并保留明确诊断原因，由观察到的同设备随机地址兜底，不降级到 BR/EDR。
async fn connect_le_endpoint(
    adapter: &dyn DiscoveryBackend,
    device: &Arc<dyn RemoteDevice>,
    mode: LeConnectMode,
    deadline: Duration,
    can_connect: &(dyn Fn() -> bool + Send + Sync),
) -> std::result::Result<Arc<dyn RemoteDevice>, String> {
    if !can_connect() {
        return Err("BLE candidate admission expired".into());
    }
    match mode {
        LeConnectMode::Random => {
            if device.address_type().await.ok() != Some(AddressType::LeRandom) || !can_connect() {
                return Err("endpoint is not an admitted LE random address".into());
            }
            let mut connect_failure = None;
            if !device.is_connected().await.unwrap_or(false) {
                if !can_connect() {
                    return Err("BLE candidate admission expired".into());
                }
                match timeout(deadline, device.connect()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let detail = error.to_string();
                        debug!(addr = %device.address(), %error, "BlueZ LE 连接尝试未成功");
                        connect_failure = Some(detail);
                    }
                    Err(_) => {
                        debug!(addr = %device.address(), ?deadline, "BlueZ LE 连接尝试超时");
                        connect_failure = Some(format!("LE connect timed out after {deadline:?}"));
                    }
                }
            }
            if device.is_connected().await.unwrap_or(false) {
                Ok(device.clone())
            } else {
                Err(connect_failure
                    .unwrap_or_else(|| "LE device remained disconnected after connect".into()))
            }
        }
        LeConnectMode::Public => {
            match timeout(deadline, adapter.connect_public_le(device.address())).await {
                Ok(Ok(link)) => Ok(link),
                Ok(Err(error)) => {
                    let detail = error.to_string();
                    debug!(%error, "Explicit LE public connection unavailable; no classic fallback");
                    Err(detail)
                }
                Err(_) => {
                    debug!(addr = %device.address(), ?deadline, "Explicit LE public connection timed out");
                    Err(format!("LE public connect timed out after {deadline:?}"))
                }
            }
        }
    }
}

/// 按给定退避序列重连主地址：仅 `LeConnectMode::Random` 允许重试；每次重试前复核准入。
async fn try_connect_primary_with_backoffs(
    adapter: &dyn DiscoveryBackend,
    device: &Arc<dyn RemoteDevice>,
    mode: LeConnectMode,
    per_attempt_timeout: Duration,
    backoffs: &[Duration],
    can_connect: &(dyn Fn() -> bool + Send + Sync),
) -> (Option<Arc<dyn RemoteDevice>>, Option<String>) {
    let max_attempts = if mode == LeConnectMode::Random {
        1 + backoffs.len()
    } else {
        1
    };
    let mut last_error = None;
    for attempt in 0..max_attempts {
        if !can_connect() {
            return (None, Some("BLE candidate admission expired".into()));
        }
        debug!(addr = %device.address(), attempt, "Connecting to LE device");
        match connect_le_endpoint(adapter, device, mode, per_attempt_timeout, can_connect).await {
            Ok(link) => return (Some(link), None),
            Err(error) => {
                last_error = Some(error);
                if let Some(&delay) = (mode == LeConnectMode::Random)
                    .then(|| backoffs.get(attempt))
                    .flatten()
                {
                    sleep(delay).await;
                } else {
                    break;
                }
            }
        }
    }
    (None, last_error)
}

impl Link {
    /// 连接目标设备并按调用方的优先级定位写/通知特征。
    ///
    /// 返回 `(Link, 实际使用的地址, 特征组索引)`：对端可能换了 RPA，
    /// 上层需要用实际地址更新缓存。
    pub async fn open(
        adapter: &dyn DiscoveryBackend,
        preferred_addr: Address,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        policy: &dyn BlePeerPolicy,
    ) -> Result<(Self, Address, usize)> {
        if !can_connect() {
            anyhow::bail!("BLE peer admission expired before opening LE endpoint");
        }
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
        let mut last_error: Option<String> = None;
        if connected.is_none() {
            if let Some(mode) = target.mode {
                let (link, error) = try_connect_primary_with_backoffs(
                    adapter,
                    &device,
                    mode,
                    RANDOM_LE_CONNECT_TIMEOUT,
                    RANDOM_LE_RETRY_BACKOFFS,
                    can_connect,
                )
                .await;
                connected = link;
                if error.is_some() {
                    last_error = error;
                }
            } else {
                last_error = Some("unsupported or unknown LE address type".into());
            }
        }
        if connected.is_none() {
            for (candidate, mode) in siblings {
                match connect_le_endpoint(
                    adapter,
                    &candidate,
                    mode,
                    Duration::from_secs(3),
                    can_connect,
                )
                .await
                {
                    Ok(link) => {
                        connected = Some(link);
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                    }
                }
            }
        }
        if !can_connect() {
            anyhow::bail!("BLE peer admission expired during LE connection");
        }
        let device = connected.ok_or_else(|| match last_error {
            Some(detail) => anyhow::anyhow!("No eligible LE endpoint could be connected ({detail})"),
            None => anyhow::anyhow!("No eligible LE endpoint could be connected"),
        })?;
        let active_addr = device.address();
        if active_addr != preferred_addr {
            info!(from = %preferred_addr, to = %active_addr, "Connected via matching sibling LE endpoint");
        }
        // 最多等待 4 秒，由 BlueZ 完成 GATT 服务解析。
        for _ in 0..80 {
            if device.is_services_resolved().await.unwrap_or(false) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }

        debug!(%preferred_addr, "Discovering GATT services...");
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

        info!(preferred_addr = %active_addr, "Located Xiaomi Continuity Primary and Notify characteristics");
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

    /// 与 Windows WinRT 后端对齐的链路失效钩子；BlueZ 连接由 `Drop` 释放，此处无操作。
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
    use crate::ble::backend::{DeviceChange, DiscoveryEvent, EventStream, RemoteService};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use uuid::Uuid;

    struct MockDevice {
        addr: Address,
        fail_until_attempt: usize,
        attempts: AtomicUsize,
        connected: AtomicBool,
        error_text: String,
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
                if attempt < self.fail_until_attempt {
                    anyhow::bail!("{}", self.error_text);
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
            unreachable!("fixture unused")
        }
        fn services(&self) -> BoxFuture<'_, Result<Vec<Box<dyn RemoteService>>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    struct MockBackend {
        devices: Mutex<HashMap<Address, Arc<dyn RemoteDevice>>>,
    }

    impl DiscoveryBackend for MockBackend {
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

    #[tokio::test]
    async fn random_le_connect_retries_third_attempt_and_preserves_bluez_error() {
        let addr = Address([0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
        let backend = MockBackend { devices: Mutex::new(HashMap::new()) };

        let succeeds_on_third: Arc<dyn RemoteDevice> = Arc::new(MockDevice {
            addr,
            fail_until_attempt: 2,
            attempts: AtomicUsize::new(0),
            connected: AtomicBool::new(false),
            error_text: "le-connection-abort-by-local".into(),
        });
        let backoffs = [Duration::from_millis(5), Duration::from_millis(5)];
        let (link, err) = try_connect_primary_with_backoffs(
            &backend,
            &succeeds_on_third,
            LeConnectMode::Random,
            Duration::from_secs(1),
            &backoffs,
            &|| true,
        )
        .await;
        assert!(link.is_some());
        assert!(err.is_none());

        let always_fails = Arc::new(MockDevice {
            addr,
            fail_until_attempt: 10,
            attempts: AtomicUsize::new(0),
            connected: AtomicBool::new(false),
            error_text: "InProgress".into(),
        });
        let dyn_always_fails: Arc<dyn RemoteDevice> = always_fails.clone();
        let (link, err) = try_connect_primary_with_backoffs(
            &backend,
            &dyn_always_fails,
            LeConnectMode::Random,
            Duration::from_secs(1),
            &backoffs,
            &|| true,
        )
        .await;
        assert!(link.is_none());
        assert_eq!(always_fails.attempts.load(Ordering::Acquire), 3);
        assert!(err.unwrap().contains("InProgress"));

        // 准入失效时必须在下一次尝试前立刻早退。
        let allow = AtomicBool::new(false);
        let aborted: Arc<dyn RemoteDevice> = Arc::new(MockDevice {
            addr,
            fail_until_attempt: 10,
            attempts: AtomicUsize::new(0),
            connected: AtomicBool::new(false),
            error_text: "unused".into(),
        });
        let (link, err) = try_connect_primary_with_backoffs(
            &backend,
            &aborted,
            LeConnectMode::Random,
            Duration::from_secs(1),
            &backoffs,
            &|| allow.load(Ordering::Acquire),
        )
        .await;
        assert!(link.is_none());
        assert!(err.unwrap().contains("admission expired"));
    }
}
