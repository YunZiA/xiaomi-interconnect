//! WinRT（Windows）GATT 客户端后端：连接、写特征、通知订阅。
//!
//! 与 BlueZ 的差异全部收在这一层：
//! - BlueZ 按 MTU 自动分片，WinRT 必须按 `GattSession.MaxPduSize - 3` 自己切；
//! - BlueZ 的通知是 D-Bus 流，WinRT 是 `ValueChanged` 事件 + CCCD 写入；
//! - WinRT 需要 `GattSession.MaintainConnection` 才能让链路在空闲时保持。

use anyhow::{Context, Result, bail};
use std::sync::{Mutex, MutexGuard};

use tokio::sync::mpsc;
use tracing::{debug, info};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;
use windows::core::{GUID, Ref};

use super::adapter::Adapter;
use super::winrt;
use interconnect_core::driver_api::BleAddress as Address;
use interconnect_core::driver_api::GattClientProfile;
use interconnect_core::driver_api::GattNotifications;
use interconnect_core::driver_api::{BoxFuture, GattLink};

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
    /// 打开指定蓝牙地址，按调用方特征组优先级定位写与通知特征并持有连接租约。
    pub async fn open(
        adapter: &Adapter,
        addr: Address,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        profiles: &[GattClientProfile],
    ) -> Result<(Self, Address, usize)> {
        if !can_connect() {
            bail!("BLE peer admission expired before opening WinRT device");
        }
        let device = adapter.cache.open(addr).await?;
        if !can_connect() {
            bail!("BLE peer admission expired before GATT discovery");
        }

        let ((primary, notify), profile_index) = Self::discover(device.device(), profiles)
            .await?
            .context("未找到完整 GATT 特征组")?;

        if !can_connect() {
            bail!("BLE peer admission expired during GATT discovery");
        }
        let session = match device.device().BluetoothDeviceId() {
            Ok(id) => match GattSession::FromDeviceIdAsync(&id) {
                Ok(op) => match winrt::wait_operation(op, |op| {
                    let _ = op.Cancel();
                })
                .await
                {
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

        debug!(
            %addr,
            profile_index,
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
            profile_index,
        ))
    }

    /// 依次尝试调用方声明的候选特征组，只有写与通知均存在才接受。
    async fn discover(
        device: &BluetoothLEDevice,
        profiles: &[GattClientProfile],
    ) -> Result<Option<((GattCharacteristic, GattCharacteristic), usize)>> {
        for (index, profile) in profiles.iter().enumerate() {
            if let Some(pair) = Self::find_pair(
                device,
                GUID::from_u128(profile.service_uuid.as_u128()),
                GUID::from_u128(profile.write_uuid.as_u128()),
                GUID::from_u128(profile.notify_uuid.as_u128()),
            )
            .await?
            {
                return Ok(Some((pair, index)));
            }
        }
        Ok(None)
    }

    async fn find_pair(
        device: &BluetoothLEDevice,
        service_uuid: GUID,
        write_uuid: GUID,
        notify_uuid: GUID,
    ) -> Result<Option<(GattCharacteristic, GattCharacteristic)>> {
        crate::com::ensure_com_initialized();
        // WinRT 的 `IVectorView` 不是 `Send`，只在当前轮询内取出服务对象。
        // Uncached 强制重新枚举：链路掉线后 WinRT 缓存的特征对象会失效
        // （写入报「对象已关闭」），Cached 模式会把失效对象原样返回。
        let service = {
            let result = winrt::wait_operation(
                device
                    .GetGattServicesForUuidWithCacheModeAsync(
                        service_uuid,
                        BluetoothCacheMode::Uncached,
                    )
                    .context("GetGattServicesForUuidAsync failed")?,
                |op| {
                    let _ = op.Cancel();
                },
            )
            .await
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
        crate::com::ensure_com_initialized();
        let result = winrt::wait_operation(
            service
                .GetCharacteristicsForUuidAsync(uuid)
                .context("GetCharacteristicsForUuidAsync failed")?,
            |op| {
                let _ = op.Cancel();
            },
        )
        .await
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
    /// WinRT 单次写入上限包含上层帧封装开销。
    fn frame_payload_capacity(&self, requested: usize, overhead: usize) -> usize {
        requested
            .min(self.max_write.saturating_sub(overhead))
            .max(1)
    }

    /// 无额外帧封装时按原生写入上限切分。
    fn fragment_capacity(&self, requested: usize) -> usize {
        requested.min(self.max_write).max(1)
    }

    fn invalidate(&self) {
        crate::com::ensure_com_initialized();
        if let Some(session) = &self.session {
            let _ = session.SetMaintainConnection(false);
            let _ = session.Close();
        }
        self.device.invalidate();
    }

    fn write_fragment<'a>(
        &'a self,
        chunk: &'a [u8],
        with_response: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            crate::com::ensure_com_initialized();
            let option = if with_response {
                GattWriteOption::WriteWithResponse
            } else {
                GattWriteOption::WriteWithoutResponse
            };
            let operation = {
                let buffer = winrt::vec_to_buffer(chunk)?;
                self.primary
                    .WriteValueWithOptionAsync(&buffer, option)
                    .context("WriteValueWithOptionAsync failed")?
            };
            let status = winrt::wait_operation(operation, |op| {
                let _ = op.Cancel();
            })
            .await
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
            crate::com::ensure_com_initialized();
            let (tx, rx) = mpsc::channel(64);
            let token = {
                let mut guard = self.handler_token.lock().unwrap();
                if guard.is_some() {
                    bail!("already subscribed to GATT notifications");
                }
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
                // 注册与占有事件令牌是一个同步操作，异步 CCCD 等待期间禁止重复订阅。
                *guard = Some(token);
                token
            };

            let mut pending = PendingSubscription {
                link: self,
                token: Some(token),
            };
            let result = winrt::wait_operation(
                self.notify
                    .WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
                        GattClientCharacteristicConfigurationDescriptorValue::Notify,
                    )
                    .context("WriteClientCharacteristicConfigurationDescriptor failed")?,
                |op| {
                    let _ = op.Cancel();
                },
            )
            .await
            .context("CCCD write did not complete")?;
            let status = result
                .Status()
                .context("reading CCCD write status failed")?;
            if status != GattCommunicationStatus::Success {
                bail!("phone rejected GATT notification subscription (status {status:?})");
            }
            pending.token = None;
            Ok(GattNotifications::new(rx, None))
        })
    }
}

/// CCCD 写入尚未确认时持有事件注册的临时租约；错误或任务取消都会撤销订阅并关闭旧连接。
struct PendingSubscription<'a> {
    link: &'a Link,
    token: Option<i64>,
}

/// 清理事件注册时，即使令牌锁已中毒，也必须继续撤销原生回调与连接租约。
fn cleanup_handler_token(token: &Mutex<Option<i64>>) -> MutexGuard<'_, Option<i64>> {
    token
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Drop for PendingSubscription<'_> {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        crate::com::ensure_com_initialized();
        let mut current = cleanup_handler_token(&self.link.handler_token);
        if *current == Some(token) {
            let _ = self.link.notify.RemoveValueChanged(token);
            *current = None;
        }
        drop(current);
        self.link.invalidate();
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        crate::com::ensure_com_initialized();
        if let Some(token) = cleanup_handler_token(&self.handler_token).take() {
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

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    #[test]
    fn poisoned_handler_token_remains_available_for_cleanup() {
        let token = Mutex::new(Some(42));
        let _ = std::panic::catch_unwind(|| {
            let _guard = token.lock().unwrap();
            panic!("测试令牌锁中毒");
        });
        assert!(token.is_poisoned());
        assert_eq!(cleanup_handler_token(&token).take(), Some(42));
        assert_eq!(*cleanup_handler_token(&token), None);
    }
}
