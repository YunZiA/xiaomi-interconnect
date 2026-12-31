//! 同一运行代次内的 WLAN 拨号节流。网络重配后优先使用刚发现的端点，不能用旧缓存抢占它。

use interconnect_core::sdk::host_adapter::LocalInterfaceInfo;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

pub(super) fn is_local_wlan_endpoint(
    endpoint: SocketAddr,
    bound: Option<SocketAddr>,
    interfaces: &[LocalInterfaceInfo],
) -> bool {
    bound.is_some_and(|bound| bound.port() == endpoint.port())
        && (endpoint.ip().is_loopback()
            || matches!(endpoint.ip(), IpAddr::V4(v4) if interfaces.iter().any(|iface| iface.address == v4)))
}

#[derive(Default)]
pub(super) struct RecentAttempts(HashMap<String, (SocketAddr, Instant)>);

impl RecentAttempts {
    pub(super) fn expire(&mut self, now: Instant) {
        self.0.retain(|_, (_, at)| now.duration_since(*at) < Duration::from_secs(30));
    }

    pub(super) fn next_expiry(&self) -> Option<Instant> {
        self.0
            .values()
            .map(|(_, at)| *at + Duration::from_secs(30))
            .min()
    }

    /// 缓存缺少新鲜度保证，只有近期完全没有尝试的设备才能用缓存拨号。
    pub(super) fn recent(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// 每轮先清除过期记录。新地址或端口不沿用旧地址的长等待，但仍限制频繁变化的广播。
    pub(super) fn begin(&mut self, id: &str, endpoint: SocketAddr, now: Instant) -> bool {
        if let Some((previous, at)) = self.0.get(id) {
            if *previous == endpoint || now.duration_since(*at) < Duration::from_secs(1) {
                return false;
            }
        }
        self.0.insert(id.to_owned(), (endpoint, now));
        true
    }
}

#[derive(Default)]
pub(super) struct ReceiverAttempts(Vec<IdentityAttempts>);

struct IdentityAttempts {
    engine: std::sync::Weak<interconnect_core::sdk::InterconnectEngine>,
    attempts: RecentAttempts,
}

impl crate::runtime::Runtime {
    /// 主身份和局域网接收端分别建立同账号会话。只使用本轮发现的移动端地址，
    /// 不将主身份的持久化路由、认证别名或蓝牙记录复制到接收端。
    pub(super) fn connect_lan_receiver(&self, state: &mut ReceiverAttempts) {
        let mut engines = self.identities.active_engines();
        engines.extend(self.lan_receiver.engine());
        let mut previous = std::mem::take(&mut state.0);
        for engine in engines {
            let owner = std::sync::Arc::downgrade(&engine);
            let mut attempts = previous.iter().position(|s| s.engine.ptr_eq(&owner))
                .map(|index| previous.swap_remove(index).attempts)
                .unwrap_or_default();
            self.connect_identity_peers(&engine, &mut attempts);
            state.0.push(IdentityAttempts { engine: owner, attempts });
        }
    }

    fn connect_identity_peers(&self, engine: &interconnect_core::sdk::InterconnectEngine, attempts: &mut RecentAttempts) {
        use interconnect_core::sdk::host_adapter::HostAdapter;
        let snapshot = engine.snapshot();
        if !snapshot.wlan_connect_ready || self.p2p_policy.is_p2p_handshaking() { return; }
        let Some(account) = self.sdk_host.snapshot().account else { return };
        let now = Instant::now();
        attempts.expire(now);
        let interfaces = std::cell::LazyCell::new(|| self.sdk_host.local_interfaces());
        for device in &snapshot.peers {
            if !device.device_kind().is_xiaomi_mobile()
                || !device.matches_account_hash(account.account_hash)
                || snapshot.message_center_peers.iter().any(|p| p.peer.matches(&device.device_id))
            {
                continue;
            }
            let Some(endpoint) = device.kcp_socket_addresses().into_iter().find(|addr| {
                addr.is_ipv4() && crate::continuity::transport::p2p::is_on_active_local_subnet(*addr, &interfaces)
            }) else { continue };
            if attempts.begin(&device.device_id, endpoint, now) {
                if let Err(error) = engine.connect_discovered_peer(&device.device_id) {
                    tracing::debug!(code = error.code().as_str(), "局域网接收端等待移动设备重连");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_endpoint_changes_retry_early_but_stale_cache_cannot_replace_them() {
        let id = "fixture";
        let a = "192.0.2.1:4242".parse().unwrap();
        let b = "192.0.2.1:4243".parse().unwrap();
        let c = "192.0.2.2:4243".parse().unwrap();
        let mut attempts = RecentAttempts::default();
        let start = Instant::now();
        assert!(attempts.begin(id, a, start));
        assert!(!attempts.begin(id, b, start));
        assert!(!attempts.begin(id, a, start + Duration::from_secs(1)));
        assert!(attempts.begin(id, b, start + Duration::from_secs(1)));
        assert!(attempts.begin(id, c, start + Duration::from_secs(2)));
        attempts.expire(start + Duration::from_secs(31));
        assert!(attempts.recent(id));
        attempts.expire(start + Duration::from_secs(32));
        assert!(!attempts.recent(id));
        assert!(attempts.begin(id, c, start + Duration::from_secs(32)));
    }
}
