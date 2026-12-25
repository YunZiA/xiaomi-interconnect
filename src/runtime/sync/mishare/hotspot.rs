//! 自动或手动连接手机热点时，系统关联可能先于 DHCP、发现和同账号认证完成。
//! 互传只等已选设备的新 WLAN 路由，不发起切网，也不拨原网缓存地址。

use crate::runtime::Runtime;
use crate::services::hotspot::HotspotWifiState;
use anyhow::{ensure, Result};
use interconnect_core::{
    driver_api::network::LocalInterfaceInfo,
    sdk::{MediumKind, MessageCenterPeer, ShortDeviceId},
};
use std::time::{Duration, Instant};

fn ready_on_interface(
    entry: &MessageCenterPeer,
    expected: ShortDeviceId,
    did: Option<&str>,
    interfaces: &[LocalInterfaceInfo],
) -> bool {
    if entry.medium != MediumKind::Wlan
        || entry.peer.short_id != expected
        || did.is_some_and(|id| id != entry.peer.cert_did)
    {
        return false;
    }
    let Some(std::net::SocketAddr::V4(endpoint)) = entry.peer.endpoint else {
        return false;
    };
    let ip = *endpoint.ip();
    interfaces.iter().any(|iface| {
        iface.running && !iface.point_to_point && !iface.netmask.is_unspecified()
            && iface.address != ip
            && (iface.address & iface.netmask) == (ip & iface.netmask)
    })
}

impl Runtime {
    /// 只在出站工作线程上等待。热点操作变更或传输撤销即返回，不把文件交给后续连接。
    pub(super) fn wait_for_hotspot_peer(
        &self,
        target: &str,
        token: u64,
        did: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<ShortDeviceId> {
        let deadline = Instant::now() + Duration::from_secs(25);
        let pin = did.and_then(ShortDeviceId::from_cert_did);
        let session = || self.plugin_host.hotspot.wifi_session(target);
        loop {
            ensure!(!cancelled(), "互传认证等待已取消");
            let current = session();
            ensure!(current.is_some_and(|(id, _)| id == token), "手机热点连接已变更，请重新发送");
            if current == Some((token, HotspotWifiState::Connected)) {
                if let Some(peer) = pin.or_else(|| self.resolve_sdk_peer(target)) {
                    let interfaces = crate::platform::net_interfaces::ipv4_interfaces()?;
                    if self.engine.snapshot().message_center_peers.iter()
                        .any(|entry| ready_on_interface(entry, peer, did, &interfaces))
                    {
                        ensure!(!cancelled() && session() == current, "手机热点连接已变更，请重新发送");
                        return Ok(peer);
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "等待手机热点上的同账号连接超时，请检查热点后重试");
            std::thread::sleep(remaining.min(Duration::from_millis(150)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::PeerIdentity;

    #[test]
    fn hotspot_requires_the_bound_peer_on_a_live_local_wlan() {
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"), "fixture-phone", Some("192.0.2.1:1234".parse().unwrap()),
        ).unwrap();
        let expected = peer.short_id;
        let mut route = MessageCenterPeer { peer, medium: MediumKind::Wlan };
        let mut iface = LocalInterfaceInfo {
            name: "fixture".into(), address: "192.0.2.6".parse().unwrap(),
            netmask: "255.255.255.248".parse().unwrap(), running: true, point_to_point: false,
        };
        let ready = |route: &MessageCenterPeer, iface: &LocalInterfaceInfo| {
            ready_on_interface(route, expected, Some("fixture-phone"), std::slice::from_ref(iface))
        };
        assert!(!ready_on_interface(&route, expected, None, &[]));
        assert!(ready(&route, &iface));
        assert!(!ready_on_interface(&route, expected, Some("fixture-other"), std::slice::from_ref(&iface)));
        let other = PeerIdentity::from_authenticated(Some("F1F2F3F5"), "fixture-other", None).unwrap();
        assert!(!ready_on_interface(&route, other.short_id, None, std::slice::from_ref(&iface)));
        iface.running = false;
        assert!(!ready(&route, &iface));
        iface.running = true;
        iface.point_to_point = true;
        assert!(!ready(&route, &iface));
        iface.point_to_point = false;
        route.medium = MediumKind::Ble;
        assert!(!ready(&route, &iface));
        route.medium = MediumKind::Wlan;
        route.peer.endpoint = Some("192.0.2.9:1234".parse().unwrap());
        assert!(!ready(&route, &iface));
    }
}
