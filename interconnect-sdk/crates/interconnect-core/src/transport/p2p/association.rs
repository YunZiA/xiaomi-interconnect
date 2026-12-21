//! 互联协议入组配置与通用无线关联契约之间的适配。

use crate::driver_api::{
    wifi_p2p::{P2pAssociation, P2pJoinConfig, WifiP2pDriver},
    StopToken,
};

/// 将互联协议中的入组配置转换为平台网络参数，不把 KCP 或逻辑路由句柄传入平台。
pub fn connect_to_phone_p2p_group(
    driver: &dyn WifiP2pDriver,
    cfg: &crate::wire::netbus_frame::WifiP2pConfig,
    stop: StopToken,
) -> anyhow::Result<P2pAssociation> {
    stop.check()?;
    let joined = driver.join_group(&platform_join_config(cfg), stop.clone())?;
    stop.check()?;
    Ok(joined)
}

fn platform_join_config(cfg: &crate::wire::netbus_frame::WifiP2pConfig) -> P2pJoinConfig {
    P2pJoinConfig {
        ssid: cfg.ssid.clone(),
        pwd: cfg.pwd.clone(),
        auth_type: cfg.auth_type,
        band_type: cfg.band_type,
        channel: cfg.channel,
        local_ip: cfg.local_ip.clone(),
        mac_addr: cfg.mac_addr.clone(),
        peer_ipv4: cfg
            .kcp_server
            .as_ref()
            .and_then(|server| server.ip_addr.trim().parse().ok()),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::driver_api::wifi_p2p::{
        NetworkInterfaceId, P2pCapabilities, P2pJoinGuard, WifiInterfaceInfo,
    };
    use crate::wire::netbus_frame::{KcpConfig, WifiP2pConfig};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    pub(crate) struct FakeDriver {
        pub(crate) restored: Arc<AtomicBool>,
        pub(crate) stop_after_join: bool,
    }

    struct FakeGuard(Arc<AtomicBool>);
    impl P2pJoinGuard for FakeGuard {}
    impl Drop for FakeGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    impl WifiP2pDriver for FakeDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: false,
            }
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            None
        }
        fn join_group(&self, _: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
            if self.stop_after_join {
                stop.request_stop();
            }
            Ok(P2pAssociation {
                local_addr: "192.0.2.2".parse().unwrap(),
                interface: NetworkInterfaceId("fixture-iface".into()),
                guard: Box::new(FakeGuard(self.restored.clone())),
            })
        }
    }

    #[test]
    fn stop_between_association_and_kcp_drops_guard_before_returning() {
        let restored = Arc::new(AtomicBool::new(false));
        let driver = FakeDriver {
            restored: restored.clone(),
            stop_after_join: true,
        };
        assert!(connect_to_phone_p2p_group(
            &driver,
            &WifiP2pConfig::default(),
            StopToken::default()
        )
        .is_err());
        assert!(restored.load(Ordering::Acquire));
    }

    #[test]
    fn successful_association_preserves_interface_and_guard_lifetime() {
        let restored = Arc::new(AtomicBool::new(false));
        let driver = FakeDriver {
            restored: restored.clone(),
            stop_after_join: false,
        };
        let association =
            connect_to_phone_p2p_group(&driver, &WifiP2pConfig::default(), StopToken::default())
                .unwrap();
        assert_eq!(association.local_addr.to_string(), "192.0.2.2");
        assert_eq!(association.interface.0, "fixture-iface");
        assert!(!restored.load(Ordering::Acquire));
        drop(association);
        assert!(restored.load(Ordering::Acquire));
    }

    #[test]
    fn protocol_join_config_only_exposes_network_association_parameters() {
        let cfg = WifiP2pConfig {
            ssid: "DIRECT-EXAMPLE".into(),
            pwd: String::from("example-only"),
            auth_type: 2,
            band_type: 5,
            channel: 36,
            local_ip: "192.0.2.2".into(),
            mac_addr: "02:00:00:00:00:01".into(),
            kcp_server: Some(KcpConfig {
                ip_addr: "192.0.2.1".into(),
                port: 12345,
            }),
            ..Default::default()
        };
        let joined = platform_join_config(&cfg);
        assert_eq!(joined.ssid, cfg.ssid);
        assert_eq!(joined.pwd, cfg.pwd);
        assert_eq!(joined.auth_type, cfg.auth_type);
        assert_eq!(joined.band_type, cfg.band_type);
        assert_eq!(joined.channel, cfg.channel);
        assert_eq!(joined.mac_addr, cfg.mac_addr);
        assert_eq!(joined.local_ip, cfg.local_ip);
        assert_eq!(joined.peer_ipv4, Some("192.0.2.1".parse().unwrap()));
        let invalid = WifiP2pConfig {
            kcp_server: Some(KcpConfig {
                ip_addr: "not-an-ip".into(),
                port: 12345,
            }),
            ..cfg
        };
        assert_eq!(platform_join_config(&invalid).peer_ipv4, None);
    }
}
