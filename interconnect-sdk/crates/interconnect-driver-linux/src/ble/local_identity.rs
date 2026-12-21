//! 本地控制器地址探测。查询失败时不宣称存在蓝牙地址。

/// 本机蓝牙控制器硬件地址探测器。
#[derive(Default)]
pub struct LocalBluetoothIdentity;

impl LocalBluetoothIdentity {
    /// 读取本机蓝牙控制器的公共 MAC 地址（大写冒号分隔）；探测失败或地址全零时返回空串。
    pub fn address(&self) -> String { linux_address() }
}

fn linux_address() -> String {
    if let Ok(entries) = std::fs::read_dir("/sys/class/bluetooth") {
        for entry in entries.flatten() {
            if let Ok(addr) = std::fs::read_to_string(entry.path().join("address")) {
                let trimmed = addr.trim().to_ascii_uppercase();
                if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                    return trimmed;
                }
            }
        }
    }
    if let Ok(out) = std::process::Command::new("bluetoothctl").arg("list").output() {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() == Some("Controller") {
                if let Some(mac) = parts.next() {
                    if mac.len() == 17 && mac.chars().filter(|&c| c == ':').count() == 5 {
                        return mac.to_ascii_uppercase();
                    }
                }
            }
        }
    }
    String::new()
}
