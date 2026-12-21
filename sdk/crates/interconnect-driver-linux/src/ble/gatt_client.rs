//! BlueZ（Linux）GATT 客户端后端：连接、写特征、通知订阅。

use anyhow::{Context, Result};
use bluer::gatt::remote::Characteristic;
use bluer::{AddressType, Device};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_stream::StreamExt;
use tracing::{debug, info};

use interconnect_core::driver_api::{BoxFuture, GattLink};
use interconnect_core::driver_api::GattNotifications;
use interconnect_core::sdk::ble::XiaomiBleAdvertisement;
use bluer::Adapter;
use interconnect_core::driver_api::BleAddress as Address;
use interconnect_core::driver_api::ble_constants::{
    GATT_CHAR_FCC0_NOTIFY_UUID, GATT_CHAR_FCC0_WRITE_UUID, GATT_CHAR_NOTIFY_UUID, GATT_CHAR_PRIMARY_UUID, XIAOMI_BLE_SERVICE_UUID,
    XIAOMI_BLE_SERVICE_UUID_FCC0, XIAOMI_MANUFACTURER_ID,
};

/// 一个已定位到 Xiaomi 主写/通知特征的 BlueZ 连接。
pub struct Link {
    /// 只用于保活：BlueZ 特征句柄依赖设备句柄存活。
    _device: Device,
    primary_char: Characteristic,
    notify_char: Characteristic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeConnectMode {
    Random,
    Public,
}

struct EndpointEvidence {
    mode: Option<LeConnectMode>,
    advertisement: Option<XiaomiBleAdvertisement>,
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

async fn endpoint_evidence(device: &Device) -> EndpointEvidence {
    let service_data = device
        .service_data()
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let fcc0 = service_data
        .get(&XIAOMI_BLE_SERVICE_UUID_FCC0)
        .and_then(|data| XiaomiBleAdvertisement::parse_fcc0(Address(device.address().0), None, data));
    let fdaa = service_data
        .get(&XIAOMI_BLE_SERVICE_UUID)
        .filter(|data| !data.is_empty());
    let has_xiaomi_service_data = fcc0.is_some() || fdaa.is_some();
    let advertisement = if fcc0.is_some() {
        fcc0
    } else {
        let mut data = device
            .manufacturer_data()
            .await
            .ok()
            .flatten()
            .and_then(|mut data| data.remove(&XIAOMI_MANUFACTURER_ID))
            .unwrap_or_default();
        if let Some(fdaa) = fdaa {
            data.extend_from_slice(fdaa);
        }
        XiaomiBleAdvertisement::parse(Address(device.address().0), None, &data)
    };
    EndpointEvidence {
        mode: le_connect_mode(device.address_type().await.ok(), has_xiaomi_service_data),
        advertisement,
    }
}

fn same_ble_peer(target: &EndpointEvidence, candidate: &EndpointEvidence) -> bool {
    if candidate.mode.is_none() {
        return false;
    }
    let (Some(target), Some(candidate)) = (&target.advertisement, &candidate.advertisement) else {
        return false;
    };
    target
        .id_hash
        .as_deref()
        .is_some_and(|id| id.len() == 4 && candidate.id_hash.as_deref() == Some(id))
        && target
            .uid_hash
            .is_none_or(|hash| candidate.uid_hash == Some(hash))
        && target
            .device_type
            .is_none_or(|kind| candidate.device_type == Some(kind))
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    fn evidence(
        id: [u8; 4],
        hash: [u8; 2],
        kind: u8,
        mode: Option<LeConnectMode>,
    ) -> EndpointEvidence {
        let mut bytes =
            interconnect_core::sdk::ble::build_fcc0_service_data(id, hash, "同名设备", &[]);
        bytes[2] = kind;
        EndpointEvidence {
            mode,
            advertisement: XiaomiBleAdvertisement::parse_fcc0(Address::default(), None, &bytes),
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
            &evidence([1, 2, 3, 4], [5, 6], 1, Some(LeConnectMode::Random))
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 5], [5, 6], 1, Some(LeConnectMode::Random))
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 7], 1, Some(LeConnectMode::Random))
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 6], 4, Some(LeConnectMode::Random))
        ));
        assert!(!same_ble_peer(
            &target,
            &evidence([1, 2, 3, 4], [5, 6], 1, None)
        ));
    }
}

/// 随机地址只属于 LE；public 对象则必须显式选择 LE 地址类型，不能调用通用 Connect。
/// BlueZ Adapter1.ConnectDevice 是可选 API，已存在的双模对象也可能返回 AlreadyExists。
/// 这些情况安全失败，由观察到的同设备随机地址兜底，不降级到 BR/EDR。
async fn connect_le_endpoint(
    adapter: &Adapter,
    device: &Device,
    mode: LeConnectMode,
    deadline: Duration,
    can_connect: &(dyn Fn() -> bool + Send + Sync),
) -> Option<Device> {
    if !can_connect() {
        return None;
    }
    match mode {
        LeConnectMode::Random => {
            if device.address_type().await.ok() != Some(AddressType::LeRandom) || !can_connect() {
                return None;
            }
            if !device.is_connected().await.unwrap_or(false) {
                if !can_connect() {
                    return None;
                }
                let _ = timeout(deadline, device.connect()).await;
            }
            device
                .is_connected()
                .await
                .unwrap_or(false)
                .then(|| device.clone())
        }
        LeConnectMode::Public => {
            match timeout(
                deadline,
                adapter.connect_device(device.address(), AddressType::LePublic),
            )
            .await
            {
                Ok(Ok(link)) => Some(link),
                Ok(Err(error)) => {
                    debug!(%error, "Explicit LE public connection unavailable; no classic fallback");
                    None
                }
                Err(_) => None,
            }
        }
    }
}

impl Link {
    /// 连接目标设备并定位 0xFCC0（优先）或 0xFDAA 的写/通知特征。
    ///
    /// 返回 `(Link, 实际使用的地址, 是否为 0xFDAA)`：手机可能换了 RPA，
    /// 上层需要用实际地址更新缓存。
    pub async fn open(
        adapter: &Adapter,
        preferred_addr: Address,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(Self, Address, bool)> {
        if !can_connect() {
            anyhow::bail!("BLE peer admission expired before opening LE endpoint");
        }
        let device = adapter
            .device(bluer::Address(preferred_addr.0))
            .context("Failed to get device from adapter")?;
        let target = endpoint_evidence(&device).await;
        let mut connected = if target.mode == Some(LeConnectMode::Random)
            && device.is_connected().await.unwrap_or(false)
            && device.address_type().await.ok() == Some(AddressType::LeRandom)
        {
            Some(device.clone())
        } else {
            None
        };
        let mut siblings = Vec::new();
        if connected.is_none()
            && target
                .advertisement
                .as_ref()
                .and_then(|adv| adv.id_hash.as_ref())
                .is_some_and(|id| id.len() == 4)
        {
            for address in adapter.device_addresses().await.unwrap_or_default() {
                if address.0 == preferred_addr.0 {
                    continue;
                }
                let Ok(candidate) = adapter.device(address) else {
                    continue;
                };
                let evidence = endpoint_evidence(&candidate).await;
                if same_ble_peer(&target, &evidence) {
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
        if connected.is_none() {
            if let Some(mode) = target.mode {
                for attempt in 0..2 {
                    debug!(addr = %preferred_addr, attempt, "Connecting to LE device");
                    if let Some(link) = connect_le_endpoint(
                        adapter,
                        &device,
                        mode,
                        Duration::from_secs(4),
                        can_connect,
                    )
                    .await
                    {
                        connected = Some(link);
                        break;
                    }
                    if attempt == 0 && mode == LeConnectMode::Random {
                        sleep(Duration::from_millis(250)).await;
                    } else {
                        break;
                    }
                }
            }
        }
        if connected.is_none() {
            for (candidate, mode) in siblings {
                if let Some(link) = connect_le_endpoint(
                    adapter,
                    &candidate,
                    mode,
                    Duration::from_secs(3),
                    can_connect,
                )
                .await
                {
                    connected = Some(link);
                    break;
                }
            }
        }
        if !can_connect() {
            anyhow::bail!("BLE peer admission expired during LE connection");
        }
        let device = connected.context("No eligible LE endpoint could be connected")?;
        let active_addr = Address(device.address().0);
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
        let mut primary_char = None;
        let mut notify_char = None;
        let mut is_fdaa = false;
        // 优先使用 HyperOS 的 FCC0 服务。
        for service in device.services().await? {
            let suuid = service.uuid().await?;
            if suuid == XIAOMI_BLE_SERVICE_UUID_FCC0 {
                for char in service.characteristics().await? {
                    let uuid = char.uuid().await?;
                    if uuid == GATT_CHAR_FCC0_WRITE_UUID {
                        primary_char = Some(char);
                    } else if uuid == GATT_CHAR_FCC0_NOTIFY_UUID
                    {
                        notify_char = Some(char);
                    }
                }
                if primary_char.is_some() && notify_char.is_some() {
                    debug!(%preferred_addr, "Found HyperOS 0xFCC0 Primary (00000001) and Notify (00000002)");
                    break;
                }
            }
        }

        // FCC0 未解析到所需特征时回退旧版 FDAA。
        if primary_char.is_none() || notify_char.is_none() {
            primary_char = None;
            notify_char = None;
            for service in device.services().await? {
                let suuid = service.uuid().await?;
                if suuid == XIAOMI_BLE_SERVICE_UUID {
                    for char in service.characteristics().await? {
                        let uuid = char.uuid().await?;
                        if uuid == GATT_CHAR_PRIMARY_UUID {
                            primary_char = Some(char);
                        } else if uuid == GATT_CHAR_NOTIFY_UUID {
                            notify_char = Some(char);
                        }
                    }
                    if primary_char.is_some() && notify_char.is_some() {
                        is_fdaa = true;
                        debug!(%preferred_addr, "Found legacy 0xFDAA Primary (00000007) and Notify (00000009)");
                        break;
                    }
                }
            }
        }

        let primary_char = primary_char.ok_or_else(|| {
            anyhow::anyhow!("GATT Primary Write characteristic not found on {active_addr}")
        })?;
        let notify_char = notify_char.ok_or_else(|| {
            anyhow::anyhow!("GATT Notify characteristic not found on {active_addr}")
        })?;

        info!(preferred_addr = %active_addr, "Located Xiaomi Continuity Primary and Notify characteristics");
        Ok((
            Self {
                _device: device,
                primary_char,
                notify_char,
            },
            active_addr,
            is_fdaa,
        ))
    }
}

impl GattLink for Link {
    /// BlueZ 自己按 MTU 分片，单帧尺寸保持 400 字节即可。
    fn frame_payload_capacity(&self, requested: usize) -> usize {
        requested
    }

    /// 与 Windows WinRT 后端对齐的链路失效钩子；BlueZ 连接由 `Drop` 释放，此处无操作。
    fn invalidate(&self) {}

    /// 0xFDAA 裸片段同样交给 BlueZ 分片。
    fn fragment_capacity(&self, requested: usize) -> usize {
        requested
    }

    /// 写一个 ATT 片段；`with_response = true` 时等待对端 ATT Write Response。
    fn write_fragment<'a>(&'a self, chunk: &'a [u8], with_response: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
        if with_response {
            let request = bluer::gatt::remote::CharacteristicWriteRequest {
                op_type: bluer::gatt::WriteOp::Request,
                ..Default::default()
            };
            match self.primary_char.write_ext(chunk, &request).await {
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
        if let Ok(descs) = self.notify_char.descriptors().await {
            let cccd_uuid = uuid::Uuid::from_u128(0x00002902_0000_1000_8000_00805f9b34fb);
            for desc in descs {
                if desc.uuid().await.ok() == Some(cccd_uuid) {
                    let _ = desc.write(&[0x01, 0x00]).await;
                    break;
                }
            }
        }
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
