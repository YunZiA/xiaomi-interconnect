//! 出站 ServerQuery 的角色声明。顶层能力与逐项角色必须来自同一次线路裁决。

use super::{
    P2pAction, P2pPolicy, P2pPreference, WifiDirectMode, ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP,
};
use crate::transport::p2p::ConnectionPath;
use crate::wire::netbus_frame::{
    ConnectMediumClientConfig, LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame,
    LogiConnServerQueryFrame, LogiConnUpgradeFrame,
};

#[derive(Default)]
struct OutboundRoles {
    gc_client: bool,
    soft_ap_client: bool,
    host_go: bool,
}

impl OutboundRoles {
    fn can_be_client(&self) -> bool {
        self.gc_client || self.soft_ap_client
    }

    fn pairs(&self) -> Vec<LogiConnP2pRolePairInfo> {
        // 驱动的 supports_role_pair_type 仅描述入组能力，不能据此删掉独立的 GO 建组角色。
        [
            (ROLE_PAIR_GC_GO, self.gc_client, self.host_go),
            (ROLE_PAIR_STA_SOFT_AP, self.soft_ap_client, false),
        ]
        .into_iter()
        .filter(|(_, client, server)| *client || *server)
        .map(
            |(role_pair_type, can_be_client, can_be_server)| LogiConnP2pRolePairInfo {
                role_pair_type,
                priority: 100,
                can_be_client,
                can_be_server,
                client_network_card_type: 0,
                client_link_trans_mode: 1,
                server_network_card_type: 0,
                server_link_trans_mode: 1,
            },
        )
        .collect()
    }
}

impl P2pPolicy {
    fn outbound_roles(&self, service: &str, peer_on_lan: bool) -> OutboundRoles {
        let peer_on_lan = peer_on_lan || self.has_lan_alternative();
        if !self.p2p_upgrade_allowed_for_service(self.requires_p2p_data(), peer_on_lan) {
            return OutboundRoles::default();
        }
        let paths = self.select_outbound_paths_for_service(
            service,
            false,
            peer_on_lan,
            false,
            false,
            false,
        );
        if paths.is_empty() {
            return OutboundRoles::default();
        }
        let host_go = paths.contains(&ConnectionPath::ConcurrentStaGoScc);
        // 角色 1 可以走并发 GC，角色 4 只能走传统 STA。自动模式下有本机 GO 时不主动要求切网。
        let allow_client = |role| match self.preferred_client_join_action_for_role(role, false) {
            Some(P2pAction::JoinConcurrentGc) => paths.contains(&ConnectionPath::ConcurrentStaGc),
            Some(P2pAction::JoinLegacySwitchSta) => {
                paths.contains(&ConnectionPath::LegacySwitchToPhoneGo)
                    && (!host_go
                        || self.outbound.is_explicit()
                        || !self.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta))
            }
            _ => false,
        };
        OutboundRoles {
            gc_client: allow_client(ROLE_PAIR_GC_GO),
            soft_ap_client: allow_client(ROLE_PAIR_STA_SOFT_AP),
            host_go,
        }
    }

    /// 返回指定服务可以实际声明的客户端、服务端能力，顺序与 ServerQuery 的角色检查一致。
    pub fn allowed_outbound_p2p_roles(&self, service: &str, peer_on_lan: bool) -> (bool, bool) {
        let roles = self.outbound_roles(service, peer_on_lan);
        (roles.can_be_client(), roles.host_go)
    }

    /// 按指定服务实际获准的 P2P 角色构造 ServerQuery，无可用角色时返回 `None`。
    pub fn build_p2p_upgrade_query_frame_for_service(
        &self,
        service: &str,
        peer_on_lan: bool,
    ) -> Option<LogiConnUpgradeFrame> {
        let roles = self.outbound_roles(service, peer_on_lan);
        (roles.can_be_client() || roles.host_go).then(|| self.query_frame_with_roles(roles))
    }

    /// 无服务上下文的兼容入口只声明全局策略允许的客户端角色，不借用单次直连授权。
    pub fn build_p2p_upgrade_query_frame(&self) -> LogiConnUpgradeFrame {
        let mode = self.effective_wifi_direct_mode();
        let allow_client = |role| {
            if self.p2p_preference() == P2pPreference::Never || mode == WifiDirectMode::LanOnly {
                return false;
            }
            // 允许切网且无 WLAN 备选时，只需驱动能力，避免为判定网络影响重复探测信道。
            if mode == WifiDirectMode::AllowSwitch && !self.has_lan_alternative() {
                return self.driver.supports_role_pair_type(role);
            }
            self.preferred_client_join_action_for_role(role, false)
                .is_some_and(|action| {
                    (!self.has_lan_alternative() || action == P2pAction::JoinConcurrentGc)
                        && !self.switches_primary_wifi_for(action)
                })
        };
        self.query_frame_with_roles(OutboundRoles {
            gc_client: allow_client(ROLE_PAIR_GC_GO),
            soft_ap_client: allow_client(ROLE_PAIR_STA_SOFT_AP),
            host_go: false,
        })
    }

    fn query_frame_with_roles(&self, roles: OutboundRoles) -> LogiConnUpgradeFrame {
        let info = self.local_wifi_info();
        LogiConnUpgradeFrame {
            frame_type: 2, // ServerQuery 角色查询
            server_available: None,
            server_query: Some(LogiConnServerQueryFrame {
                client_config: Some(ConnectMediumClientConfig {
                    medium_type: 32,
                    frequency: info.frequency_mhz,
                    band_or_cap: self.wifi_capabilities(Some(false)),
                    mac_addr: info.mac_addr,
                    wlan_info: String::new(),
                }),
                can_be_server: roles.host_go,
                can_be_client: Some(roles.can_be_client()),
                role_select_type: 1,
                p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                    medium_type: 32,
                    sub_medium_type: 32,
                    role_pairs: roles.pairs(),
                }),
            }),
            client_introduction: None,
            client_introduction_ack: None,
        }
    }
}
