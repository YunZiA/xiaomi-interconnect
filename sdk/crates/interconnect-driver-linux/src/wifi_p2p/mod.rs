//! 原生 Wi-Fi P2P 驱动，通过 SDK 通用关联契约工作。

mod native;
use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
const DEFAULT_P2P_CLIENT_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 2);

static P2P_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 同一时刻只允许一条 P2P 关联。
///
/// 各平台均使用独立的临时 profile，但并发 worker 仍会争用同一无线网卡。
/// 拿到 token 才能加入，drop 时自动释放。
struct P2pSessionToken(());

impl P2pSessionToken {
    /// 尝试取得唯一 P2P 会话令牌；已有会话时立即返回错误，不等待。
    fn acquire() -> anyhow::Result<Self> {
        if P2P_SESSION_ACTIVE.swap(true, Ordering::AcqRel) {
            anyhow::bail!("另一个 Wi-Fi Direct 会话正在进行，跳过本次升级");
        }
        Ok(Self(()))
    }
}

impl Drop for P2pSessionToken {
    /// 释放唯一 P2P 会话令牌，使后续关联尝试可以开始。
    fn drop(&mut self) {
        P2P_SESSION_ACTIVE.store(false, Ordering::Release);
    }
}

/// 驱动实例持有能力快照、诊断和关联记录。
#[derive(Default)]
pub struct LinuxWifiP2pDriver {
    diagnostics: P2pDiagnostics,
}

impl LinuxWifiP2pDriver {
    /// 查询本机 Wi-Fi Direct 驱动就绪状态（内部复用 60 秒探测缓存）。
    pub fn status(&self) -> P2pStatus {
        self.diagnostics.status(linux_probe)
    }
    /// 返回最近一次加入 P2P 组的诊断记录。
    pub fn last_join(&self) -> Option<P2pJoinRecord> {
        self.diagnostics.last_join()
    }
    /// 返回 `(累计加入尝试次数, 累计失败次数)`。
    pub fn join_stats(&self) -> (u64, u64) {
        self.diagnostics.join_stats()
    }
}

impl WifiP2pDriver for LinuxWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        match self.status() {
            P2pStatus::Ready { capabilities, .. } => capabilities,
            _ => P2pCapabilities::default(),
        }
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        let (mac_addr, frequency_mhz) = linux_wifi_mac_and_freq();
        let state = WifiConnectionState::Unknown;
        let status = self.status();
        let interface = if !status.interface_guid().is_empty() {
            Some(NetworkInterfaceId(status.interface_guid().to_string()))
        } else if !status.interface().is_empty() {
            Some(NetworkInterfaceId(status.interface().to_string()))
        } else {
            None
        };
        Some(WifiInterfaceInfo {
            state,
            mac_addr,
            frequency_mhz,
            interface,
        })
    }

    fn join_group(&self, cfg: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            let (local_addr, interface, guard) = native::connect(cfg, stop)?;
            Ok(P2pAssociation {
                local_addr: local_addr.into(),
                interface: NetworkInterfaceId(interface),
                guard: Box::new(guard),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_interface_lease_is_exclusive_and_released() {
        let token = P2pSessionToken::acquire().unwrap();
        assert!(P2pSessionToken::acquire().is_err());
        drop(token);
        assert!(P2pSessionToken::acquire().is_ok());
    }
}

fn linux_probe() -> P2pStatus {
    let available = std::process::Command::new("nmcli")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        return P2pStatus::Unsupported {
            reason: "未找到 nmcli（NetworkManager），无法加入 Wi-Fi Direct 组".to_owned(),
        };
    }
    let interface = std::fs::read_dir("/sys/class/net")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .find(|name| name.starts_with("wl") || name.starts_with("p2p"))
        .unwrap_or_default();
    if interface.is_empty() {
        return P2pStatus::Unsupported {
            reason: "未找到无线网卡（只有有线网络时无法加入 Wi-Fi Direct 组）".to_owned(),
        };
    }
    P2pStatus::Ready {
        backend: P2pBackend::Nmcli,
        interface,
        interface_guid: String::new(),
        capabilities: P2pCapabilities {
            join_legacy_ap: true,
            discover_group: true,
        },
    }
}

fn linux_wifi_mac_and_freq() -> (String, u32) {
    let mut wifi_mac = String::new();
    let mut wifi_iface = String::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("wl") || name.starts_with("p2p") {
                if let Ok(addr) = std::fs::read_to_string(entry.path().join("address")) {
                    let trimmed = addr.trim().to_ascii_uppercase();
                    if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                        wifi_mac = trimmed;
                        wifi_iface = name;
                        break;
                    }
                }
            }
        }
    }
    let mut freq_mhz = 2437_u32;
    if !wifi_iface.is_empty() {
        if let Ok(out) = std::process::Command::new("iw")
            .args(["dev", &wifi_iface, "link"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("freq:") {
                    if let Some(tok) = rest.split_whitespace().next() {
                        if let Ok(parsed) = tok.parse::<f64>() {
                            let mhz = parsed as u32;
                            if mhz >= 2400 {
                                freq_mhz = mhz;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    (wifi_mac, freq_mhz)
}
