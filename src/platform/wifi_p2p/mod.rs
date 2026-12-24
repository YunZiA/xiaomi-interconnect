//! 应用按目标平台选择 Wi-Fi P2P 驱动；实际网络关联由 SDK 驱动 crate 实现。

#[cfg(target_os = "linux")]
pub use interconnect_driver_linux::wifi_p2p::LinuxWifiP2pDriver as PlatformWifiP2pDriver;
#[cfg(target_os = "windows")]
pub use interconnect_driver_windows::wifi_p2p::WindowsWifiP2pDriver as PlatformWifiP2pDriver;
#[cfg(target_os = "macos")]
pub use interconnect_driver_macos::wifi_p2p::MacosWifiP2pDriver as PlatformWifiP2pDriver;

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
mod unsupported {
    use interconnect_core::driver_api::{wifi_p2p::*, StopToken};

    #[derive(Default)]
    pub struct PlatformWifiP2pDriver {
        diagnostics: P2pDiagnostics,
    }

    impl PlatformWifiP2pDriver {
        pub fn status(&self) -> P2pStatus {
            P2pStatus::Unsupported {
                reason: "该平台没有 Wi-Fi Direct 接入实现".into(),
            }
        }

        pub fn join_stats(&self) -> (u64, u64) {
            self.diagnostics.join_stats()
        }

        pub fn last_join(&self) -> Option<P2pJoinRecord> {
            self.diagnostics.last_join()
        }
    }

    impl WifiP2pDriver for PlatformWifiP2pDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities::default()
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                frequency_mhz: 2437,
                ..Default::default()
            })
        }

        fn join_group(
            &self,
            cfg: &P2pJoinConfig,
            stop: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            self.diagnostics.join_recorded(cfg, stop, |_, _| {
                anyhow::bail!("该平台没有 Wi-Fi Direct 接入实现")
            })
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub use unsupported::PlatformWifiP2pDriver;
