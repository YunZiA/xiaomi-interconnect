//! 原生 Wi-Fi P2P 驱动，通过 SDK 通用关联契约工作。

mod native;
use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::Instant;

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
pub struct WindowsWifiP2pDriver {
    diagnostics: P2pDiagnostics,
    wifi_state: Mutex<Option<(Instant, WifiConnectionState)>>,
    mac_frequency: Mutex<Option<(Instant, String, u32)>>,
    winrt_probe: native::WinrtP2pProbe,
}

impl WindowsWifiP2pDriver {
    /// 查询本机 `wlanapi` Wi-Fi Direct 驱动就绪状态（内部复用 60 秒探测缓存）。
    pub fn status(&self) -> P2pStatus {
        self.diagnostics.status(native::probe)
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

impl WifiP2pDriver for WindowsWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        match self.status() {
            P2pStatus::Ready { capabilities, .. } => capabilities,
            _ => P2pCapabilities::default(),
        }
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        let (mac_addr, frequency_mhz) = native::wifi_mac_and_freq(&self.mac_frequency);
        let state = native::wlan_connection_state(&self.wifi_state);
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
            let (local_addr, interface, guard) = native::join(cfg, stop)?;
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

impl WindowsWifiP2pDriver {
    /// 非阻塞查询 `Windows.Devices.WiFiDirect` 设备枚举是否可用（仅用于诊断展示）。
    pub fn winrt_p2p_available(&self) -> bool {
        self.winrt_probe.available()
    }
}
