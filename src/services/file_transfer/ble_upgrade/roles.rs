//! 已获收件许可的 MacBook 出站互传使用独立的角色列表，避免改变投屏与同网策略。

use interconnect_core::sdk::{
    protocol::netbus_frame::{
        LogiConnServerQueryFrame, LogiConnUpgradeFrame,
    },
    P2pPolicy,
};

pub(super) fn query(
    policy: &P2pPolicy,
    service_name: &str,
    peer: Option<&LogiConnServerQueryFrame>,
) -> anyhow::Result<LogiConnUpgradeFrame> {
    let frame = match peer {
        None => policy
            .build_p2p_upgrade_query_frame_for_service(service_name, false)
            .ok_or_else(|| anyhow::anyhow!("当前策略不允许发起 Wi-Fi 直连协商"))?,
        Some(query) => {
            anyhow::ensure!(
                policy.allow_client_join_for_service(service_name, false),
                "当前策略不允许作为客户端切换 Wi-Fi 入组"
            );
            let reply = policy.build_p2p_upgrade_reply_for_query(Some(query), "");
            anyhow::ensure!(
                !P2pPolicy::client_role_pair_types_in_reply(&reply).is_empty(),
                "手机未提供本机驱动支持的 Wi-Fi 直连角色"
            );
            reply
        }
    };
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::{
        wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiInterfaceInfo, WifiP2pDriver,
        },
        StopToken,
    };
    use interconnect_core::sdk::{
        protocol::netbus_frame::{LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame},
        P2pPreference, ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP,
    };
    use std::sync::Arc;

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
            None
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
        let initial = query(&policy, "com.miui.mishare.connectivity:miLyraShareTransfer", None).unwrap();
        let roles = initial.server_query.unwrap().p2p_role_pair.unwrap().role_pairs;
        assert_eq!(
            roles.iter().map(|r| r.role_pair_type).collect::<Vec<_>>(),
            [ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP]
        );
        assert!(roles.iter().all(|r| r.can_be_client && !r.can_be_server));

        let peer_soft_ap = LogiConnServerQueryFrame {
            can_be_server: true,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                role_pairs: vec![LogiConnP2pRolePairInfo {
                    role_pair_type: ROLE_PAIR_STA_SOFT_AP,
                    priority: 77,
                    can_be_server: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let reply = query(
            &policy,
            "com.miui.mishare.connectivity:miLyraShareTransfer",
            Some(&peer_soft_ap),
        )
        .unwrap();
        assert_eq!(
            P2pPolicy::client_role_pair_types_in_reply(&reply),
            [ROLE_PAIR_STA_SOFT_AP]
        );
    }
}
