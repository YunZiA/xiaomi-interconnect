//! 原生 Wi-Fi P2P 驱动，通过 SDK 通用关联契约工作。

mod native;
mod virtual_go;
use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// 驱动实例持有能力快照、诊断和关联记录。
#[derive(Default)]
pub struct WindowsWifiP2pDriver {
    disable_virtual_go: bool,
    diagnostics: P2pDiagnostics,
    wifi_state: Arc<Mutex<Option<(Instant, WifiConnectionState)>>>,
    mac_frequency: Arc<Mutex<Option<(Instant, String, u32)>>>,
    winrt_probe: native::WinrtP2pProbe,
}

fn clear_wifi_caches(
    wifi_state: &Mutex<Option<(Instant, WifiConnectionState)>>,
    mac_frequency: &Mutex<Option<(Instant, String, u32)>>,
) {
    if let Ok(mut guard) = wifi_state.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = mac_frequency.lock() {
        *guard = None;
    }
}

/// 在释放原生 P2P 入组守卫并触发原网络恢复后清空网卡状态与频率缓存。
struct CacheInvalidatingJoinGuard {
    inner: Option<native::P2pWlanGuard>,
    wifi_state: Arc<Mutex<Option<(Instant, WifiConnectionState)>>>,
    mac_frequency: Arc<Mutex<Option<(Instant, String, u32)>>>,
}

impl P2pJoinGuard for CacheInvalidatingJoinGuard {}

impl Drop for CacheInvalidatingJoinGuard {
    fn drop(&mut self) {
        drop(self.inner.take());
        clear_wifi_caches(&self.wifi_state, &self.mac_frequency);
    }
}

impl WindowsWifiP2pDriver {
    /// 仅关闭本机建组，保留通过系统 WLAN 接口加入手机组的能力。
    pub fn without_virtual_go(mut self) -> Self {
        self.disable_virtual_go = true;
        self
    }

    /// 查询本机 `wlanapi` Wi-Fi Direct 驱动就绪状态（内部复用 60 秒探测缓存）。
    pub fn status(&self) -> P2pStatus {
        let mut status = self.diagnostics.status(native::probe);
        if self.disable_virtual_go {
            if let P2pStatus::Ready { capabilities, .. } = &mut status {
                capabilities.host_autonomous_go = false;
            }
        }
        status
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

    fn switches_primary_wifi(&self) -> bool {
        // 虚拟网卡 Autonomous GO 可用时不切换主物理 Wi-Fi；仅回退到 wlanapi 客户端入组时才会切网。
        !self.capabilities().host_autonomous_go
    }

    fn host_group(
        &self,
        config: &P2pHostConfig,
        stop: StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        anyhow::ensure!(!self.disable_virtual_go, "已停用 Windows 本地建组");
        virtual_go::host_autonomous_go(config, stop)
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
        let wifi_state = Arc::clone(&self.wifi_state);
        let mac_frequency = Arc::clone(&self.mac_frequency);
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            let (local_addr, interface, guard) = native::join(cfg, stop)?;
            // 入组切换 BSS 后立即清空缓存，使后续 ClientIntroduction 读取新关联 GO 的真实频率。
            clear_wifi_caches(&wifi_state, &mac_frequency);
            Ok(P2pAssociation {
                local_addr: local_addr.into(),
                interface: NetworkInterfaceId(interface),
                guard: Box::new(CacheInvalidatingJoinGuard {
                    inner: Some(guard),
                    wifi_state,
                    mac_frequency,
                }),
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
