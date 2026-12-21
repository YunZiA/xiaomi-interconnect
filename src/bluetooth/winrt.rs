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
use std::sync::{LazyLock, Mutex};

use windows::core::GUID;
use windows::Devices::Bluetooth::{
    BluetoothAdapter, BluetoothConnectionStatus, BluetoothLEDevice,
};
use windows::Devices::Radios::RadioState;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};

use crate::bluetooth::bluez_adapter::Address;

/// 初始化当前线程的 COM（MTA）。
///
/// WinRT 激活要求调用线程已初始化 COM；仓库里除 GPUI 主线程外，BLE 运行时线程、
/// GATT 写/通知线程、以及主 tokio 线程池上的 MiShare/响铃调用都没有初始化过。
/// 线程本地标记保证重复调用是廉价的空操作。
pub fn ensure_com_initialized() {
    use std::cell::Cell;
    thread_local! {
        static INITIALIZED: Cell<Option<bool>> = const { Cell::new(None) };
    }
    INITIALIZED.with(|state| {
        if state.get().is_some() {
            return;
        }
        // `S_FALSE` / `RPC_E_CHANGED_MODE` 说明本线程已初始化，忽略即可。
        let hr = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        state.set(Some(hr.is_ok()));
    });
}

/// `00000001-09da-4bed-9652-f507366fcfc5`（0xFCC0 写特征）。
pub const FCC0_WRITE_CHAR: GUID = GUID::from_u128(0x00000001_09da_4bed_9652_f507366fcfc5);
/// `00000002-09da-4bed-9652-f507366fcfc5`（0xFCC0 通知特征）。
pub const FCC0_NOTIFY_CHAR: GUID = GUID::from_u128(0x00000002_09da_4bed_9652_f507366fcfc5);
/// `00000007-09da-4bed-9652-f507366fcfc5`（0xFDAA 写特征）。
pub const FDAA_WRITE_CHAR: GUID = GUID::from_u128(0x00000007_09da_4bed_9652_f507366fcfc5);
/// `00000009-09da-4bed-9652-f507366fcfc5`（0xFDAA 通知特征）。
pub const FDAA_NOTIFY_CHAR: GUID = GUID::from_u128(0x00000009_09da_4bed_9652_f507366fcfc5);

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
    BluetoothAdapter::GetDefaultAsync()
        .context("BluetoothAdapter::GetDefaultAsync failed")?
        .join()
        .context("no Bluetooth adapter available")
}

/// 适配器对外显示的名字（`Radio::Name`，例如「DESKTOP-XXX」或厂商名）。
pub async fn adapter_name(adapter: &BluetoothAdapter) -> Option<String> {
    let radio = adapter.GetRadioAsync().ok()?.join().ok()?;
    let name = radio.Name().ok()?.to_string_lossy();
    let trimmed = name.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// 本机蓝牙 MAC（WinRT 只在部分适配器上返回非零值）。
pub fn local_address(adapter: &BluetoothAdapter) -> Option<Address> {
    let value = adapter.BluetoothAddress().ok()?;
    (value != 0).then(|| u64_to_addr(value))
}

/// 一次 `GetRadioAsync` 同时取无线电名字与开关状态。
///
/// 名字和状态来自同一个 `Radio` 对象；诊断页每两秒刷新一次，
/// 拆成两次查询等于每轮多一次跨进程调用，也可能读到不一致的组合。
pub async fn adapter_name_and_powered(adapter: &BluetoothAdapter) -> Option<(String, bool)> {
    let radio = adapter.GetRadioAsync().ok()?.join().ok()?;
    let name = radio
        .Name()
        .map(|name| name.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    let powered = radio.State().map(|state| state == RadioState::On).unwrap_or(false);
    Some((name, powered))
}

/// 无线电是否处于开启状态。WinRT 无法「打开」蓝牙，只能读取并如实上报。
pub async fn radio_is_on(adapter: &BluetoothAdapter) -> bool {
    match adapter.GetRadioAsync() {
        Ok(op) => match op.join() {
            Ok(radio) => radio.State().map(|s| s == RadioState::On).unwrap_or(false),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

static OPEN_DEVICES: LazyLock<Mutex<HashMap<u64, BluetoothLEDevice>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 打开（或复用）一个 `BluetoothLEDevice` 句柄。
///
/// 只缓存「连接中或已连接」的句柄：已断开的句柄重新 `FromBluetoothAddressAsync`
/// 才可能重新触发连接，复用旧的会一直看到 `Disconnected`。
pub async fn open_device(addr: Address) -> Result<BluetoothLEDevice> {
    ensure_com_initialized();
    let key = addr_to_u64(addr);
    if let Some(device) = OPEN_DEVICES.lock().unwrap().get(&key) {
        if device
            .ConnectionStatus()
            .map(|status| status == BluetoothConnectionStatus::Connected)
            .unwrap_or(false)
        {
            return Ok(device.clone());
        }
    }
    let device = BluetoothLEDevice::FromBluetoothAddressAsync(key)
        .with_context(|| format!("FromBluetoothAddressAsync({addr}) failed"))?
        .join()
        .with_context(|| format!("opening BluetoothLEDevice {addr} failed"))?;
    OPEN_DEVICES.lock().unwrap().insert(key, device.clone());
    Ok(device)
}

/// 记住一个已经建立的连接句柄（`GattClient` 连接成功后调用）。
pub fn remember_device(addr: Address, device: &BluetoothLEDevice) {
    OPEN_DEVICES
        .lock()
        .unwrap()
        .insert(addr_to_u64(addr), device.clone());
}

/// 句柄是否处于已连接状态；未打开过该设备时直接返回 `false`（不发起连接）。
pub fn cached_connection_status(addr: Address) -> bool {
    OPEN_DEVICES
        .lock()
        .unwrap()
        .get(&addr_to_u64(addr))
        .and_then(|device| device.ConnectionStatus().ok())
        .is_some_and(|status| status == BluetoothConnectionStatus::Connected)
}

/// 丢弃缓存的句柄。手机的 GATT 服务器不响应复用旧 `BluetoothLEDevice`/`GattSession`
/// 的新会话，因此 `Link` 正常释放时也必须调用（见 `gatt_client::winrt_backend::Drop`）；
/// 重复调用是空操作。
pub fn forget_device(addr: Address) {
    if let Some(device) = OPEN_DEVICES.lock().unwrap().remove(&addr_to_u64(addr)) {
        let _ = device.Close();
    }
}

// 配对（bond）不在本进程职责内：所有业务认证都是应用层 D2D，BLE 链路无需绑定即可工作
// （2026-11 真机验证：WinRT 完整握手 + 通道建立 + TrustedDeviceInfoFrame 交换，全程未配对）。
// 若手机单方面要求绑定，交由操作系统处理；我们不注册配对代理、不主动发起配对。
