//! WinRT（`Windows.Devices.Bluetooth`）BLE 底座。
//!
//! 这里只放「跨 GATT 客户端 / GATT 服务端 / 扫描器 / 广播器」共用的最小原语：
//! 地址与 WinRT `u64` 的互转、`IBuffer` 读写、默认适配器与射频状态、以及
//! 「已打开的设备句柄」缓存（WinRT 每次 `FromBluetoothAddressAsync` 都会新建一个
//! COM 对象，缓存可以让 `is_connected()` 变成纯查询而不是重新建立连接）。
//!
//! Windows 的 BLE 没有 BlueZ 那种「适配器对象上的方法」，所有角色（central /
//! peripheral）都由 WinRT 的 `BluetoothLEDevice`、`GattServiceProvider`、
//! `BluetoothLEAdvertisementWatcher/Publisher` 各自实现。

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::future::{Future, IntoFuture, poll_fn};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};

use windows::Devices::Bluetooth::{
    BluetoothAdapter, BluetoothConnectionStatus, BluetoothLEDevice,
};
use windows::Devices::Radios::RadioState;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};

use interconnect_core::driver_api::BleAddress as Address;

use crate::com::ensure_com_initialized;

/// WinRT 的 `AsyncFuture` 可随 Tokio 任务迁移线程；每次轮询都确保当前 COM 公寓已初始化。
/// 使用原生完成事件唤醒任务，不占用 Tokio worker 同步等待 WinRT 请求。
pub(super) async fn wait_operation<O, C>(operation: O, cancel: C) -> O::Output
where
    O: IntoFuture + Clone,
    C: FnOnce(O),
{
    struct CancelOnDrop<O, C: FnOnce(O)>(Option<(O, C)>);
    impl<O, C: FnOnce(O)> Drop for CancelOnDrop<O, C> {
        fn drop(&mut self) {
            if let Some((operation, cancel)) = self.0.take() {
                ensure_com_initialized();
                cancel(operation);
            }
        }
    }
    ensure_com_initialized();
    // 调用者取消任务时尽力撤销仍在进行的 WinRT 请求，而不是等待它完成。
    let mut guard = CancelOnDrop(Some((operation.clone(), cancel)));
    let mut future = std::pin::pin!(operation.into_future());
    let result = poll_fn(|cx| {
        ensure_com_initialized();
        future.as_mut().poll(cx)
    })
    .await;
    guard.0 = None;
    result
}

/// WinRT 的蓝牙地址是 48 位整数，高位在前的 `[u8; 6]` 与它一一对应。
pub const fn addr_to_u64(addr: Address) -> u64 {
    let b = addr.0;
    ((b[0] as u64) << 40)
        | ((b[1] as u64) << 32)
        | ((b[2] as u64) << 24)
        | ((b[3] as u64) << 16)
        | ((b[4] as u64) << 8)
        | (b[5] as u64)
}

/// 将 WinRT 的 48 位蓝牙地址整数还原为高位在前的六字节 [`Address`]。
pub const fn u64_to_addr(value: u64) -> Address {
    Address([
        ((value >> 40) & 0xFF) as u8,
        ((value >> 32) & 0xFF) as u8,
        ((value >> 24) & 0xFF) as u8,
        ((value >> 16) & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        (value & 0xFF) as u8,
    ])
}

/// 把一个 `IBuffer` 完整读成 `Vec<u8>`。
pub fn buffer_to_vec(buffer: &IBuffer) -> Result<Vec<u8>> {
    let reader = DataReader::FromBuffer(buffer).context("DataReader::FromBuffer failed")?;
    let len = reader.UnconsumedBufferLength().unwrap_or(0) as usize;
    let mut bytes = vec![0u8; len];
    if len > 0 {
        reader.ReadBytes(&mut bytes).context("ReadBytes failed")?;
    }
    Ok(bytes)
}

/// 把字节切片包装成 WinRT `IBuffer`。
pub fn vec_to_buffer(data: &[u8]) -> Result<IBuffer> {
    let writer = DataWriter::new().context("DataWriter::new failed")?;
    writer.WriteBytes(data).context("WriteBytes failed")?;
    writer.DetachBuffer().context("DetachBuffer failed")
}

/// 取本机默认蓝牙适配器；没有硬件或无线电被移除时返回 `Err`。
pub async fn default_adapter() -> Result<BluetoothAdapter> {
    ensure_com_initialized();
    wait_operation(
        BluetoothAdapter::GetDefaultAsync()
            .context("BluetoothAdapter::GetDefaultAsync failed")?,
        |op| { let _ = op.Cancel(); },
    )
        .await
        .context("no Bluetooth adapter available")
}

/// 本机蓝牙 MAC（WinRT 只在部分适配器上返回非零值）。
pub fn local_address(adapter: &BluetoothAdapter) -> Option<Address> {
    ensure_com_initialized();
    let value = adapter.BluetoothAddress().ok()?;
    (value != 0).then(|| u64_to_addr(value))
}

/// 一次 `GetRadioAsync` 同时取无线电名字与开关状态。
///
/// 名字和状态来自同一个 `Radio` 对象；诊断页每两秒刷新一次，
/// 拆成两次查询等于每轮多一次跨进程调用，也可能读到不一致的组合。
pub async fn adapter_name_and_powered(adapter: &BluetoothAdapter) -> Option<(String, bool)> {
    ensure_com_initialized();
    let radio = wait_operation(adapter.GetRadioAsync().ok()?, |op| { let _ = op.Cancel(); }).await.ok()?;
    let name = radio
        .Name()
        .map(|name| name.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    let powered = radio.State().map(|state| state == RadioState::On).unwrap_or(false);
    Some((name, powered))
}

/// 无线电是否处于开启状态。WinRT 无法「打开」蓝牙，只能读取并如实上报。
pub async fn radio_is_on(adapter: &BluetoothAdapter) -> bool {
    ensure_com_initialized();
    match adapter.GetRadioAsync() {
        Ok(op) => match wait_operation(op, |op| { let _ = op.Cancel(); }).await {
            Ok(radio) => radio.State().map(|s| s == RadioState::On).unwrap_or(false),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// 连接缓存只属于创建它的适配器实例；令牌防止旧 Link 清理后来建立的连接。
#[derive(Default)]
pub struct DeviceCache {
    entries: Mutex<HashMap<u64, DeviceRecord>>,
    next_lease: AtomicU64,
}

struct DeviceRecord {
    lease: u64,
    device: BluetoothLEDevice,
}

/// 绑定单次连接租约的 WinRT `BluetoothLEDevice` 句柄守卫；释放或失效时仅清理自身租约对应的缓存条目。
pub struct DeviceLease {
    cache: Arc<DeviceCache>,
    address: Address,
    lease: u64,
    device: BluetoothLEDevice,
}

impl DeviceLease {
    /// 返回关联的原生 WinRT `BluetoothLEDevice` 引用。
    pub fn device(&self) -> &BluetoothLEDevice { &self.device }
    /// 若缓存中仍记录着本租约，则移除并关闭对应的 `BluetoothLEDevice` 句柄。
    pub fn invalidate(&self) { self.cache.release(self.address, self.lease); }
}

impl Drop for DeviceLease {
    fn drop(&mut self) { self.invalidate(); }
}

impl DeviceCache {
    /// 只复用仍连接的对象；独立 lease 在失败、取消或正常释放时都清理所属句柄。
    pub async fn open(self: &Arc<Self>, addr: Address) -> Result<DeviceLease> {
        ensure_com_initialized();
        let key = addr_to_u64(addr);
        let lease = self.next_lease.fetch_add(1, Ordering::Relaxed);
        {
            let mut entries = self.entries.lock().unwrap();
            if let Some(record) = entries.get_mut(&key) {
                if record.device.ConnectionStatus()
                    .is_ok_and(|status| status == BluetoothConnectionStatus::Connected)
                {
                    record.lease = lease;
                    return Ok(DeviceLease {
                        cache: self.clone(), address: addr, lease, device: record.device.clone(),
                    });
                }
            }
        }

        let device = wait_operation(
            BluetoothLEDevice::FromBluetoothAddressAsync(key)
                .with_context(|| format!("FromBluetoothAddressAsync({addr}) failed"))?,
            |op| { let _ = op.Cancel(); },
        )
            .await
            .with_context(|| format!("opening BluetoothLEDevice {addr} failed"))?;
        let old = self.entries.lock().unwrap().insert(key, DeviceRecord {
            lease, device: device.clone(),
        });
        if let Some(old) = old {
            // 系统可能复用同一个 COM 对象；仅在对象确实不同时关闭旧句柄。
            if old.device != device { let _ = old.device.Close(); }
        }
        Ok(DeviceLease { cache: self.clone(), address: addr, lease, device })
    }

    /// 查询缓存中指定蓝牙地址的设备当前是否仍处于已连接状态。
    pub fn is_connected(&self, addr: Address) -> bool {
        ensure_com_initialized();
        self.entries.lock().unwrap().get(&addr_to_u64(addr))
            .and_then(|record| record.device.ConnectionStatus().ok())
            .is_some_and(|status| status == BluetoothConnectionStatus::Connected)
    }

    fn release(&self, addr: Address, lease: u64) {
        ensure_com_initialized();
        let key = addr_to_u64(addr);
        let mut entries = self.entries.lock().unwrap();
        if entries.get(&key).is_some_and(|record| record.lease == lease) {
            if let Some(record) = entries.remove(&key) {
                let _ = record.device.Close();
            }
        }
    }
}

// 配对（bond）不在本进程职责内：所有业务认证都是应用层 D2D，BLE 链路无需绑定即可工作
// （2026-11 真机验证：WinRT 完整握手 + 通道建立 + TrustedDeviceInfoFrame 交换，全程未配对）。
// 若手机单方面要求绑定，交由操作系统处理；我们不注册配对代理、不主动发起配对。

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::task::Poll;

    #[tokio::test]
    async fn pending_operation_yields_and_cancels_once_on_drop() {
        let cancelled = Cell::new(0);
        let mut waiter = Box::pin(wait_operation(std::future::pending::<()>(), |_| {
            cancelled.set(cancelled.get() + 1);
        }));
        poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        }).await;
        assert_eq!(cancelled.get(), 0);
        drop(waiter);
        assert_eq!(cancelled.get(), 1);
    }

    #[tokio::test]
    async fn completed_operation_is_not_cancelled() {
        let result = wait_operation(std::future::ready(42), |_| {
            panic!("已完成的原生请求不能被取消");
        }).await;
        assert_eq!(result, 42);
    }
}
