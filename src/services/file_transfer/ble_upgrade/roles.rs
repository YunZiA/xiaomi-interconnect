//! 已获收件许可的 MacBook 出站互传使用独立的角色列表，避免改变投屏与同网策略。

use interconnect_core::sdk::{
    protocol::netbus_frame::{
        LogiConnP2pRolePairInfo, LogiConnServerQueryFrame, LogiConnUpgradeFrame,
    },
    P2pPolicy,
};

// Mac 4.0.5 micontinuity_sdk 的角色名称表将 4 映射为 sta:soft-ap。
// 手机可仅提供此项。Mac 通过 CoreWLAN 作为普通客户端接入，不宣称有建组能力。
const STA_SOFT_AP: i32 = 4;

pub(super) fn query(
    policy: &P2pPolicy,
    service_name: &str,
    peer: Option<&LogiConnServerQueryFrame>,
) -> anyhow::Result<LogiConnUpgradeFrame> {
    let mut frame = match peer {
        None => policy
            .build_p2p_upgrade_query_frame_for_service(service_name, false)
            .ok_or_else(|| anyhow::anyhow!("当前策略不允许发起 Wi-Fi 直连协商"))?,
        Some(query) => {
            anyhow::ensure!(
                policy.allow_client_join_for_service(service_name, false),
                "当前策略不允许作为客户端切换 Wi-Fi 入组"
            );
            policy.build_p2p_upgrade_reply_for_query(Some(query), "")
        }
    };
    if cfg!(target_os = "macos") && policy.allow_client_join_for_service(service_name, false) {
        add_station_role(&mut frame, peer);
    }
    Ok(frame)
}

fn add_station_role(frame: &mut LogiConnUpgradeFrame, peer: Option<&LogiConnServerQueryFrame>) {
    let Some(roles) = frame.server_query.as_mut().and_then(|q| q.p2p_role_pair.as_mut()) else {
        return;
    };
    let priority = match peer {
        None => 50,
        Some(query) => {
            let Some(role) = query.p2p_role_pair.as_ref().and_then(|list| {
                list.role_pairs.iter().find(|r| r.role_pair_type == STA_SOFT_AP && r.can_be_server)
            }) else {
                return;
            };
            role.priority
        }
    };
    roles.role_pairs.push(LogiConnP2pRolePairInfo {
        role_pair_type: STA_SOFT_AP,
        priority,
        can_be_client: true,
        ..Default::default()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_never_offers_to_host_or_extends_legacy_peer() {
        let policy = P2pPolicy::default();
        let mut initial = policy.build_p2p_upgrade_query_frame();
        add_station_role(&mut initial, None);
        let mut peer = initial.server_query.unwrap();
        let roles = &mut peer.p2p_role_pair.as_mut().unwrap().role_pairs;
        assert_eq!(roles.iter().map(|r| r.role_pair_type).collect::<Vec<_>>(), [1, 4]);
        assert!(roles.iter().all(|r| r.can_be_client && !r.can_be_server));
        let reply = |peer: &LogiConnServerQueryFrame| {
            let mut frame = policy.build_p2p_upgrade_reply_for_query(Some(peer), "");
            add_station_role(&mut frame, Some(peer));
            frame.server_query.unwrap().p2p_role_pair.map(|r| r.role_pairs)
        };
        roles.remove(0);
        roles[0].priority = 77;
        assert!(reply(&peer).unwrap().is_empty());
        peer.p2p_role_pair.as_mut().unwrap().role_pairs[0].can_be_server = true;
        let selected = reply(&peer).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].priority, 77);
        assert!(!selected[0].can_be_server);
        peer.p2p_role_pair = None;
        assert!(reply(&peer).is_none());
    }
}
