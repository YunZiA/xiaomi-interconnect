//! MacBook 出站互传在收到收件许可后发起协商，首轮和后续角色查询共享本次服务授权。

use interconnect_core::sdk::{
    protocol::netbus_frame::{LogiConnServerQueryFrame, LogiConnUpgradeFrame},
    P2pPolicy,
};

pub(super) fn query(
    policy: &P2pPolicy,
    service_name: &str,
    peer: Option<&LogiConnServerQueryFrame>,
) -> anyhow::Result<LogiConnUpgradeFrame> {
    match peer {
        None => policy
            .build_p2p_upgrade_query_frame_for_service(service_name, false)
            .ok_or_else(|| anyhow::anyhow!("当前策略不允许发起 Wi-Fi 直连协商")),
        // 手机再次询问时仍按原服务复核当前身份代次和每种角色的入组许可。
        Some(query) => policy
            .p2p_query_response_for_named_service(service_name, false, true, Some(query), "", false)
            .ok_or_else(|| anyhow::anyhow!("当前策略与手机提供的 Wi-Fi 直连角色没有交集")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::{
        wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiConnectionState, WifiInterfaceInfo,
            WifiP2pDriver,
        },
        StopToken,
    };
    use interconnect_core::sdk::{
        host_adapter::{HostAdapter, HostSnapshot, LocalInterfaceInfo, LocalNetworkIdentity},
        protocol::netbus_frame::{LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame},
        HardwareDescriptor, P2pPreference, ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP,
    };
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    const SERVICE: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";

    /// 沿用宿主默认的仅并发策略，只有本次授权允许切换主网。原子值模拟当前身份代次。
    struct DirectSendHost(AtomicU64);

    impl HostAdapter for DirectSendHost {
        fn snapshot(&self) -> HostSnapshot {
            unreachable!()
        }
        fn hardware_descriptor(&self) -> HardwareDescriptor {
            unreachable!()
        }
        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
            Vec::new()
        }
        fn local_network_identity(&self) -> LocalNetworkIdentity {
            Default::default()
        }
        fn allow_explicit_direct_send(&self, service: &str, revision: u64) -> bool {
            service == SERVICE && self.0.load(Ordering::Acquire) == revision
        }
    }

    struct SoftApClientDriver;
    impl WifiP2pDriver for SoftApClientDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: false,
                host_autonomous_go: false,
            }
        }
        fn supports_role_pair_type(&self, role_pair_type: i32) -> bool {
            matches!(role_pair_type, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP)
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                ..Default::default()
            })
        }
        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("测试不执行入组")
        }
    }

    #[test]
    fn role_selection_is_owned_by_core_negotiation() {
        // 无 P2P 能力的默认驱动不得伪造角色组合。
        let no_p2p = P2pPolicy::default();
        assert!(no_p2p
            .build_p2p_upgrade_query_frame()
            .server_query
            .unwrap()
            .p2p_role_pair
            .unwrap()
            .role_pairs
            .is_empty());

        let policy = P2pPolicy::new(Arc::new(SoftApClientDriver), P2pPreference::Auto);
        let initial = query(&policy, SERVICE, None).unwrap();
        let roles = initial
            .server_query
            .unwrap()
            .p2p_role_pair
            .unwrap()
            .role_pairs;
        assert_eq!(
            roles.iter().map(|r| r.role_pair_type).collect::<Vec<_>>(),
            [ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP]
        );
        assert!(roles.iter().all(|r| r.can_be_client && !r.can_be_server));

        let peer_soft_ap = phone_query(ROLE_PAIR_STA_SOFT_AP);
        let reply = query(&policy, SERVICE, Some(&peer_soft_ap)).unwrap();
        assert_eq!(
            P2pPolicy::client_role_pair_types_in_reply(&reply),
            [ROLE_PAIR_STA_SOFT_AP]
        );
    }

    fn phone_query(role_pair_type: i32) -> LogiConnServerQueryFrame {
        LogiConnServerQueryFrame {
            can_be_server: true,
            can_be_client: Some(false),
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                role_pairs: vec![LogiConnP2pRolePairInfo {
                    role_pair_type,
                    priority: 77,
                    can_be_server: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn phone_requery_checks_the_same_service_and_identity_revision() {
        let host = Arc::new(DirectSendHost(AtomicU64::new(7)));
        let base = P2pPolicy::new(Arc::new(SoftApClientDriver), P2pPreference::Auto)
            .with_host(host.clone());
        let direct = base.for_explicit_direct_send(SERVICE, 7).unwrap();
        let initial = query(&direct, SERVICE, None).unwrap();
        assert_eq!(
            P2pPolicy::client_role_pair_types_in_reply(&initial),
            [ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP]
        );
        for role in [ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP] {
            let peer = phone_query(role);
            let reply = query(&direct, SERVICE, Some(&peer)).unwrap();
            assert_eq!(P2pPolicy::client_role_pair_types_in_reply(&reply), [role]);
            assert!(query(&base, SERVICE, Some(&peer)).is_err());
            assert!(query(&direct, "fixture:other", Some(&peer)).is_err());
        }
        assert!(query(&direct, SERVICE, Some(&phone_query(99))).is_err());
        host.0.store(8, Ordering::Release);
        assert!(query(&direct, SERVICE, None).is_err());
        assert!(query(&direct, SERVICE, Some(&phone_query(ROLE_PAIR_STA_SOFT_AP))).is_err());
    }
}
