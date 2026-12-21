//! 本地控制器地址探测与每个实例的诊断缓存。

/// 本机蓝牙控制器地址探测器（带 60 秒实例级缓存）。
#[derive(Default)]
pub struct LocalBluetoothIdentity {
    cached: std::sync::Mutex<Option<(std::time::Instant, String)>>,
}
impl LocalBluetoothIdentity {
    /// 读取本机默认蓝牙适配器地址（大写冒号分隔）；探测失败或地址为 0 时返回空串。
    pub fn address(&self) -> String {
        const TTL: std::time::Duration = std::time::Duration::from_secs(60);
        if let Ok(cached) = self.cached.lock() {
            if let Some((at, value)) = cached.as_ref() {
                if at.elapsed() < TTL {
                    return value.clone();
                }
            }
        }
        let address = windows_address().unwrap_or_default();
        if let Ok(mut cached) = self.cached.lock() {
            *cached = Some((std::time::Instant::now(), address.clone()));
        }
        address
    }
}

fn windows_address() -> Option<String> {
    use windows::Devices::Bluetooth::BluetoothAdapter;
    crate::com::ensure_com_initialized();
    let adapter = BluetoothAdapter::GetDefaultAsync().ok()?.join().ok()?;
    let address = adapter.BluetoothAddress().ok()?;
    if address == 0 {
        return None;
    }
    Some(super::winrt::u64_to_addr(address).to_string())
}
