//! WinRT（Windows）GATT 客户端后端：连接、写特征、通知订阅。
//!
//! 与 BlueZ 的差异全部收在这一层：
//! - BlueZ 按 MTU 自动分片，WinRT 必须按 `GattSession.MaxPduSize - 3` 自己切；
//! - BlueZ 的通知是 D-Bus 流，WinRT 是 `ValueChanged` 事件 + CCCD 写入；
//! - WinRT 需要 `GattSession.MaintainConnection` 才能让链路在空闲时保持。

use anyhow::{bail, Context, Result};
use std::sync::Mutex;

use tokio::sync::mpsc;
use tracing::{debug, info};
use windows::core::{Ref, GUID};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;

use interconnect_core::driver_api::{BoxFuture, GattLink};
use interconnect_core::driver_api::GattNotifications;
use super::adapter::Adapter;
use interconnect_core::driver_api::BleAddress as Address;
use interconnect_core::driver_api::ble_constants::{XIAOMI_BLE_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0};
use super::winrt;

/// 一个已定位到 Xiaomi 主写/通知特征的 WinRT 连接。
pub struct Link {
    /// 只用于保活：GATT 特征句柄依赖设备句柄存活。
    device: winrt::DeviceLease,
    primary: GattCharacteristic,
    notify: GattCharacteristic,
    /// `GattSession` 只负责保活与 MTU 查询，`None` 表示平台没有给出会话。
    session: Option<GattSession>,
    /// 单个 ATT 写请求最多能承载的字节数（`MaxPduSize - 3`）。
    max_write: usize,
    handler_token: Mutex<Option<i64>>,
}

impl Link {
    /// 打开至指定蓝牙地址的 WinRT BLE 设备连接，定位 `0xFCC0`（优先）或 `0xFDAA` 的写与通知特征并保持连接租约。
    pub async fn open(
        adapter: &Adapter,
        addr: Address,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(Self, Address, bool)> {
        if !can_connect() {
            bail!("BLE peer admission expired before opening WinRT device");
        }
        let device = adapter.cache.open(addr).await?;
        if !can_connect() {
            bail!("BLE peer admission expired before GATT discovery");
        }

        let mut is_fdaa = false;
        let pair = match Self::discover(device.device()).await {
            Ok(Some((chars, fdaa))) => {
                is_fdaa = fdaa;
                Some(chars)
            }
            Ok(None) => None,
            Err(err) => {
                return Err(err).context("discover Xiaomi GATT characteristics");
            }
        };

        let (primary, notify) = match pair {
            Some(pair) => pair,
            None => {
                // 句柄可能指向一个已经断开的旧连接，丢掉它下次重开。
                return Err(anyhow::anyhow!("Xiaomi GATT service not found on {addr}"));
            }
        };

        if !can_connect() {
            bail!("BLE peer admission expired during GATT discovery");
        }
        let session = match device.device().BluetoothDeviceId() {
            Ok(id) => match GattSession::FromDeviceIdAsync(&id) {
                Ok(op) => match op.join() {
                    Ok(session) => Some(session),
                    Err(err) => {
                        debug!(%addr, ?err, "GattSession unavailable, MTU falls back to default");
                        None
                    }
                },
                Err(err) => {
                    debug!(%addr, ?err, "GattSession::FromDeviceIdAsync failed");
                    None
                }
            },
            Err(err) => {
                debug!(%addr, ?err, "BluetoothLEDevice::BluetoothDeviceId failed");
                None
            }
        };
        if let Some(session) = &session {
            if let Err(err) = session.SetMaintainConnection(true) {
                debug!(%addr, ?err, "GattSession::SetMaintainConnection failed");
            }
        }
        let max_write = session
            .as_ref()
            .and_then(|session| session.MaxPduSize().ok())
            .map(|pdu| (pdu as usize).saturating_sub(3))
            .filter(|size| *size >= 20)
            .unwrap_or(20);

        info!(
            %addr,
            is_fdaa,
            max_write,
            "Located Xiaomi GATT characteristics over WinRT"
        );

        Ok((
            Self {
                device,
                primary,
                notify,
                session,
                max_write,
                handler_token: Mutex::new(None),
            },
            addr,
            is_fdaa,
        ))
    }

    /// 依次尝试 0xFCC0（HyperOS 4）与 0xFDAA（MIUI），返回 `(写, 通知, 是否 FDAA)`。
    async fn discover(
        device: &BluetoothLEDevice,
    ) -> Result<Option<((GattCharacteristic, GattCharacteristic), bool)>> {
        let fcc0 = GUID::from_u128(XIAOMI_BLE_SERVICE_UUID_FCC0.as_u128());
        if let Some(pair) = Self::find_pair(
            device,
            fcc0,
            winrt::FCC0_WRITE_CHAR,
            winrt::FCC0_NOTIFY_CHAR,
        )
        .await?
        {
            return Ok(Some((pair, false)));
        }
        let fdaa = GUID::from_u128(XIAOMI_BLE_SERVICE_UUID.as_u128());
        if let Some(pair) = Self::find_pair(
            device,
            fdaa,
            winrt::FDAA_WRITE_CHAR,
            winrt::FDAA_NOTIFY_CHAR,
        )
        .await?
        {
            return Ok(Some((pair, true)));
        }
        Ok(None)
    }

    async fn find_pair(
        device: &BluetoothLEDevice,
        service_uuid: GUID,
        write_uuid: GUID,
        notify_uuid: GUID,
    ) -> Result<Option<(GattCharacteristic, GattCharacteristic)>> {
        // WinRT 的 `IVectorView` 不是 `Send`，必须在 await 前把它丢掉。
        // Uncached 强制重新枚举：链路掉线后 WinRT 缓存的特征对象会失效
        // （写入报「对象已关闭」），Cached 模式会把失效对象原样返回。
        let service = {
            let result = device
                .GetGattServicesForUuidWithCacheModeAsync(
                    service_uuid,
                    BluetoothCacheMode::Uncached,
                )
                .context("GetGattServicesForUuidAsync failed")?
                .join()
                .context("GATT service discovery failed")?;
            if result
                .Status()
                .unwrap_or(GattCommunicationStatus::Unreachable)
                != GattCommunicationStatus::Success
            {
                return Ok(None);
            }
            let services = result
                .Services()
                .context("GattDeviceServicesResult::Services failed")?;
            if services.Size().unwrap_or(0) == 0 {
                return Ok(None);
            }
            services
                .GetAt(0)
                .context("GattDeviceService::GetAt failed")?
        };
        let write = Self::find_characteristic(&service, write_uuid).await?;
        let notify = Self::find_characteristic(&service, notify_uuid).await?;
        Ok(match (write, notify) {
            (Some(write), Some(notify)) => Some((write, notify)),
            _ => None,
        })
    }

    async fn find_characteristic(
        service: &GattDeviceService,
        uuid: GUID,
    ) -> Result<Option<GattCharacteristic>> {
        let result = service
            .GetCharacteristicsForUuidAsync(uuid)
            .context("GetCharacteristicsForUuidAsync failed")?
            .join()
            .context("GATT characteristic discovery failed")?;
        if result
            .Status()
            .unwrap_or(GattCommunicationStatus::Unreachable)
            != GattCommunicationStatus::Success
        {
            return Ok(None);
        }
        let characteristics = result
            .Characteristics()
            .context("GattCharacteristicsResult::Characteristics failed")?;
        if characteristics.Size().unwrap_or(0) == 0 {
            return Ok(None);
        }
        Ok(Some(
            characteristics
                .GetAt(0)
                .context("GattCharacteristic::GetAt failed")?,
        ))
    }
}

impl GattLink for Link {
    /// 0x55AA 帧头的 8 字节开销要扣掉，避免 ATT 层再分片。
    fn frame_payload_capacity(&self, requested: usize) -> usize {
        requested.min(self.max_write.saturating_sub(8)).max(1)
    }

    /// 0xFDAA 是裸字节流（3 字节总长头 +  stuffing），按 ATT 上限切即可。
    fn fragment_capacity(&self, requested: usize) -> usize {
        requested.min(self.max_write).max(1)
    }

    fn invalidate(&self) {
        if let Some(session) = &self.session {
            let _ = session.SetMaintainConnection(false);
            let _ = session.Close();
        }
        self.device.invalidate();
    }

    fn write_fragment<'a>(&'a self, chunk: &'a [u8], with_response: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
        let buffer = winrt::vec_to_buffer(chunk)?;
        let option = if with_response {
            GattWriteOption::WriteWithResponse
        } else {
            GattWriteOption::WriteWithoutResponse
        };
        let status = self
            .primary
            .WriteValueWithOptionAsync(&buffer, option)
            .context("WriteValueWithOptionAsync failed")?
            .join()
            .context("GATT write did not complete")?;
        if status != GattCommunicationStatus::Success {
            bail!("GATT write failed (status {status:?})");
        }
        Ok(())
        })
    }

    /// 订阅通知特征：先挂 `ValueChanged` 事件，再写 CCCD 开启 Notify。
    fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>> {
        Box::pin(async move {
        {
            let guard = self.handler_token.lock().unwrap();
            if guard.is_some() {
                bail!("already subscribed to GATT notifications");
            }
        }
        let (tx, rx) = mpsc::channel(64);
        let token = match self.notify.ValueChanged(&TypedEventHandler::new(
            move |_sender, args: Ref<GattValueChangedEventArgs>| {
                if let Some(args) = args.as_ref() {
                    if let Ok(buffer) = args.CharacteristicValue() {
                        if let Ok(bytes) = winrt::buffer_to_vec(&buffer) {
                            let _ = tx.try_send(bytes);
                        }
                    }
                }
                Ok(())
            },
        )) {
            Ok(token) => token,
            Err(err) => {
                self.invalidate();
                return Err(err).context("GattCharacteristic::ValueChanged failed");
            }
        };

        let result = (|| -> Result<()> {
            let result = self
                .notify
                .WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
                    GattClientCharacteristicConfigurationDescriptorValue::Notify,
                )
                .context("WriteClientCharacteristicConfigurationDescriptor failed")?
                .join()
                .context("CCCD write did not complete")?;
            let status = result
                .Status()
                .context("reading CCCD write status failed")?;
            if status != GattCommunicationStatus::Success {
                bail!("phone rejected GATT notification subscription (status {status:?})");
            }
            Ok(())
        })();
        if let Err(err) = result {
            let _ = self.notify.RemoveValueChanged(token);
            self.invalidate();
            return Err(err);
        }
        *self.handler_token.lock().unwrap() = Some(token);
        Ok(GattNotifications::new(rx, None))
        })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(token) = self.handler_token.lock().unwrap().take() {
            let _ = self.notify.RemoveValueChanged(token);
        }
        // 每次释放都解除保活并清理所属设备 lease。手机不响应复用旧 GATT
        // 会话中的新请求，正常关闭路径也不能留下陈旧对象。
        if let Some(session) = &self.session {
            let _ = session.SetMaintainConnection(false);
            let _ = session.Close();
        }
        self.device.invalidate();
    }
}
