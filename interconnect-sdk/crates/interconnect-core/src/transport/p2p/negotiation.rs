//! Wi-Fi Direct 介质声明、升级策略与 NetBus 协商帧。平台只提供接入能力与网络信息。

use crate::driver_api::wifi_p2p::{NoWifiP2pDriver, P2pJoinGuard, WifiInterfaceInfo, WifiP2pDriver};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tracing::{debug, info};

/// 小米 `ConnectMediumType.WIFI_P2P`：手机据此把 MiShare 升级到 Wi-Fi Direct。
pub const P2P_MEDIUM_TYPE: u32 = 32;

/// 连接介质优先级：`MISHARE_P2P=auto|always|never`（默认 `auto`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum P2pPreference {
    /// 能加入 Wi-Fi Direct 组就接受手机的升级请求（默认）。
    Auto,
    /// 有可用后端时即使对端在局域网内也声明并接受 Wi-Fi Direct 升级。
    Always,
    /// 不声明或接受 P2P；若手机仍按缓存发起升级，回落时仍可能等待约 9–15 秒。
    Never,
}

impl P2pPreference {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            v if v.eq_ignore_ascii_case("always") => P2pPreference::Always,
            v if v.eq_ignore_ascii_case("never") => P2pPreference::Never,
            _ => P2pPreference::Auto,
        }
    }
}

/// 实例持有的 P2P 能力及协商策略，不访问应用环境或原生平台 API。
pub struct P2pPolicy {
    driver: Arc<dyn WifiP2pDriver>,
    host: Option<Arc<dyn crate::host_api::HostAdapter>>,
    preference: P2pPreference,
    observed_lan: Mutex<Option<Instant>>,
    created: Instant,
    last_advertised: Mutex<Option<bool>>,
    active_associations: Arc<AtomicUsize>,
    handshaking: Arc<AtomicUsize>,
}

/// 标记当前正在执行 P2P 入组或控制/数据端口握手，用于暂缓后台并发 WLAN 抢连。
pub(crate) struct P2pHandshakeGuard(Arc<AtomicUsize>);

impl Drop for P2pHandshakeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 包装原生入组守卫，准确维护本实例当前活跃的临时 P2P 关联计数。
struct TrackedP2pJoinGuard {
    inner: Option<Box<dyn P2pJoinGuard>>,
    active: Arc<AtomicUsize>,
}

impl P2pJoinGuard for TrackedP2pJoinGuard {}

impl Drop for TrackedP2pJoinGuard {
    fn drop(&mut self) {
        drop(self.inner.take());
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Default for P2pPolicy {
    fn default() -> Self {
        Self::new(Arc::new(NoWifiP2pDriver), P2pPreference::Auto)
    }
}

impl P2pPolicy {
    pub fn new(driver: Arc<dyn WifiP2pDriver>, preference: P2pPreference) -> Self {
        Self {
            driver,
            host: None,
            preference,
            observed_lan: Mutex::new(None),
            created: Instant::now(),
            last_advertised: Mutex::new(None),
            active_associations: Arc::new(AtomicUsize::new(0)),
            handshaking: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 当前实例是否正持有临时 Wi-Fi Direct 入组关联（用于阻止临时 GO 地址写入持久化局域网缓存）。
    pub fn has_active_p2p_association(&self) -> bool {
        self.active_associations.load(Ordering::Acquire) > 0
    }

    /// 当前实例是否正处于 P2P 入组或控制/端口握手窗口（数据通道建立后即释放，允许常规业务复用链路）。
    pub fn is_p2p_handshaking(&self) -> bool {
        self.handshaking.load(Ordering::Acquire) > 0
    }

    pub(crate) fn track_association(&self, guard: Box<dyn P2pJoinGuard>) -> Box<dyn P2pJoinGuard> {
        self.active_associations.fetch_add(1, Ordering::AcqRel);
        Box::new(TrackedP2pJoinGuard {
            inner: Some(guard),
            active: Arc::clone(&self.active_associations),
        })
    }

    pub(crate) fn begin_p2p_handshake(&self) -> P2pHandshakeGuard {
        self.handshaking.fetch_add(1, Ordering::AcqRel);
        P2pHandshakeGuard(Arc::clone(&self.handshaking))
    }

    pub(crate) fn with_host(mut self, host: Arc<dyn crate::host_api::HostAdapter>) -> Self {
        self.host = Some(host);
        self
    }

    /// 只检查当前宿主业务策略，平台能力仍由介质协商判定。
    pub fn service_upgrade_allowed(&self, service: &str, peer_on_lan: bool) -> bool {
        self.host.as_ref().is_none_or(|host| host.allow_p2p_upgrade(service, peer_on_lan))
    }

    pub(super) fn authorize_join(&self, service: &str, active: &dyn Fn() -> bool) -> bool {
        self.host.as_ref().is_none_or(|host| host.authorize_p2p_join(service, active))
    }

    pub fn p2p_preference(&self) -> P2pPreference {
        self.preference
    }

    pub fn p2p_supported(&self) -> bool {
        self.driver.capabilities().join_legacy_ap
    }

    pub fn driver(&self) -> &dyn WifiP2pDriver {
        self.driver.as_ref()
    }

    pub fn local_wifi_info(&self) -> WifiInterfaceInfo {
        self.driver.local_wifi_info().unwrap_or_default()
    }
    /// 是否应当在设备信息里声明 Wi-Fi P2P 介质（`network_infos` 里的 medium 32）。
    ///
    /// 规则：
    /// - `never`：从不声明。
    /// - `always` / `auto`：只要本机具备可用的 P2P 接入后端（`p2p_supported()`）就声明。
    ///   设备级能力（`PhysicalDeviceInfo.wifi_capabilities` 与 `network_infos`）在物理 KCP
    ///   握手阶段即被手机端 `libmicontinuity.so` 缓存；手机端 `com.miui.mishare.connectivity`
    ///   （`J1/q.java`）在向电脑（`device_type = 4`，`pcmanager:miLyraShareTransfer`）发送文件时
    ///   固定调用 `p2pConnect()`（`connectMediumType = 32`）且无 WLAN 回退分支。若物理握手时因
    ///   同处局域网而剥离 P2P 能力位，手机侧 `ServerClientSelectorP2P::ExecuteByLocal` 会直接以
    ///   `status = 36018`（`p2p nego wifi capability not supported`）拒绝建链并显示「PC正忙」。
    ///   因此设备级能力必须如实反映平台 P2P 后端可用性，同网是否升级由各逻辑路由按服务类型决定。
    pub fn p2p_advertise_medium(&self) -> bool {
        self.p2p_advertise_medium_for(None)
    }

    /// 与 `p2p_advertise_medium` 相同，保留 `peer_on_lan` 参数以兼容现有调用点与日志诊断。
    pub fn p2p_advertise_medium_for(&self, peer_on_lan: Option<bool>) -> bool {
        let advertised = match self.p2p_preference() {
            P2pPreference::Never => false,
            P2pPreference::Always | P2pPreference::Auto => self.p2p_supported(),
        };
        let changed = match self.last_advertised.lock() {
            Ok(mut last) => last.replace(advertised) != Some(advertised),
            Err(_) => false,
        };
        if changed {
            debug!(
                advertised,
                preference = ?self.p2p_preference(),
                peer_on_lan = ?peer_on_lan,
                lan_peer = self.lan_peer_visible(),
                lan_wifi = ?self.local_wifi_info().state,
                "Wi-Fi Direct medium advertisement changed"
            );
        }
        advertised
    }

    /// 本机在 `PhysicalDeviceInfo.wifi_capabilities` 里声明的能力位。
    ///
    /// P2P 那四位（`0x0060_0C00`）跟随 `p2p_advertise_medium_for`：当平台具备可用 P2P 后端且
    /// 未显式禁用时合并为原生完整值 `0x0078_BCEF`，确保手机发起 `pcmanager:miLyraShareTransfer`
    /// 时通过 `ServerClientSelectorP2P::ExecuteByLocal` 校验。
    pub fn wifi_capabilities(&self, peer_on_lan: Option<bool>) -> u32 {
        let base = crate::wire::netbus_frame::WIFI_CAPABILITIES_BASE;
        if self.p2p_advertise_medium_for(peer_on_lan) {
            base | crate::wire::netbus_frame::WIFI_CAPABILITIES_P2P_BITS
        } else {
            base
        }
    }

    /// 记录“对端在本机局域网内”的证据（mDNS、BLE 下发的同网段端点、已认证 KCP 路由）。
    pub fn note_lan_peer_visible(&self) {
        *self.observed_lan.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// 最近 2 分钟内是否确认过某台小米设备与本机在同一局域网。
    ///
    /// 实例启动的 30 秒宽限只影响诊断；设备级能力仍由接入后端决定。
    pub fn lan_peer_visible(&self) -> bool {
        let last = *self.observed_lan.lock().unwrap_or_else(|e| e.into_inner());
        last.map_or_else(
            || self.created.elapsed() < Duration::from_secs(30),
            |at| at.elapsed() < Duration::from_secs(120),
        )
    }

    /// 是否应当向手机提供/接受通用业务（如剪贴板同步）的 Wi-Fi Direct 升级。
    ///
    /// `peer_on_lan` 表示本次会话已证实在同一局域网内（见 [`addr_is_lan`]）。
    /// 对于剪贴板等支持 WLAN 回退的通道，`Auto` 模式下同网保持 WLAN 以避免无意义切网；
    /// 对于 `pcmanager:miLyraShareTransfer` 等手机端强制要求 P2P 的互传通道，应使用
    /// `p2p_upgrade_allowed_for_service`。
    pub fn p2p_upgrade_allowed(&self, peer_on_lan: bool) -> bool {
        self.p2p_upgrade_allowed_for_service(false, peer_on_lan)
    }

    /// 依据通道声明的策略判定是否允许 Wi-Fi Direct 升级。
    ///
    /// 手机端 `com.miui.mishare.connectivity`（`J1/q.java`）对电脑模式（`device_type = 4`，
    /// `pcmanager:miLyraShareTransfer`）只发起 `p2pConnect()`（`connectMediumType = 32`），
    /// 且 `onChannelCreateFailed` 中仅对 `com.miui.mishare.connectivity` 包名开放 `wlanConnect()`
    /// 回退；若 PC 侧拒绝或忽略互传通道的 `ServerQuery`，手机会直接报错「PC正忙」。因此当
    /// `requires_p2p_on_lan` 为真且本平台具备 P2P 能力时，即使对端已在局域网内也必须接受 P2P 升级。
    pub fn p2p_upgrade_allowed_for_service(
        &self,
        requires_p2p_on_lan: bool,
        peer_on_lan: bool,
    ) -> bool {
        if !self.p2p_supported() {
            return false;
        }
        match self.p2p_preference() {
            P2pPreference::Never => false,
            P2pPreference::Always => true,
            P2pPreference::Auto => requires_p2p_on_lan || !peer_on_lan,
        }
    }
}

/// 该地址是否属于手机 Wi-Fi Direct Group Owner 的固定临时子网（`192.168.49.0/24`）。
pub fn is_wifi_p2p_go_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 192 && octets[1] == 168 && octets[2] == 49
        }
        std::net::IpAddr::V6(_) => false,
    }
}

/// 该端点是否指向手机 Wi-Fi Direct Group Owner 的固定临时子网（`192.168.49.0/24`）。
pub fn is_wifi_p2p_go_addr(addr: std::net::SocketAddr) -> bool {
    is_wifi_p2p_go_ip(addr.ip())
}

/// 判断候选 IPv4 端点是否处于当前本机任一活动物理网卡的直连子网内。
/// 回环地址（`127.0.0.0/8`）及未提供网卡快照的模拟测试环境（`interfaces.is_empty()`）默认放行。
pub fn is_on_active_local_subnet(
    endpoint: std::net::SocketAddr,
    interfaces: &[crate::host_api::LocalInterfaceInfo],
) -> bool {
    let std::net::IpAddr::V4(ip) = endpoint.ip() else {
        return false;
    };
    if ip.is_loopback() {
        return true;
    }
    if interfaces.is_empty() {
        return !ip.is_unspecified() && !ip.is_link_local();
    }
    !ip.is_unspecified()
        && !ip.is_link_local()
        && interfaces.iter().any(|iface| {
            iface.running
                && !iface.point_to_point
                && !iface.netmask.is_unspecified()
                && iface.address != ip
                && (u32::from(iface.address) & u32::from(iface.netmask))
                    == (u32::from(ip) & u32::from(iface.netmask))
        })
}

/// 该地址是否构成“对端已在局域网内”的证据：私有 IPv4、且不是 P2P 直连网段
/// `192.168.49.0/24`（手机当 GO 时的固定子网）。
pub fn addr_is_lan(addr: std::net::SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            ip.is_private()
                && !is_wifi_p2p_go_ip(std::net::IpAddr::V4(ip))
                && !ip.is_link_local()
        }
        std::net::IpAddr::V6(_) => false,
    }
}

/// 用当前 KCP 会话的对端地址判断对端是否已在局域网内。
pub fn session_peer_on_lan(session: &crate::wire::kcp::XiaomiKcpSession) -> bool {
    session.peer_addr().ok().is_some_and(addr_is_lan)
}

/// 应答手机的 `ServerQuery`。平台能加入 Wi-Fi Direct 时返回带客户端能力的应答；
/// 不能加入时返回 `None`——调用方此时**不要回任何 upgrade 帧**。
impl P2pPolicy {
    pub fn p2p_query_response(
        &self,
        needed: bool,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        local_ip: &str,
        peer_on_lan: bool,
    ) -> Option<crate::wire::netbus_frame::LogiConnUpgradeFrame> {
        self.p2p_query_response_for_service(false, needed, query, local_ip, peer_on_lan)
    }

    /// 按业务服务类型应答手机的 `ServerQuery`（互传服务见 `p2p_upgrade_allowed_for_service`）。
    pub fn p2p_query_response_for_service(
        &self,
        requires_p2p_on_lan: bool,
        needed: bool,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        local_ip: &str,
        peer_on_lan: bool,
    ) -> Option<crate::wire::netbus_frame::LogiConnUpgradeFrame> {
        if !needed {
            return None;
        }
        if self.p2p_upgrade_allowed_for_service(requires_p2p_on_lan, peer_on_lan) {
            Some(self.build_p2p_upgrade_reply_for_query(query, local_ip))
        } else {
            info!(
                requires_p2p_on_lan,
                peer_on_lan,
                supported = self.p2p_supported(),
                preference = ?self.p2p_preference(),
                "Wi-Fi Direct 升级未获准，后续线路由对端重新协商"
            );
            None
        }
    }

    /// 为手机发起的 `WIFI_P2P (32)` 连接生成 `ServerQuery` 应答（`frame_type = 2`）。
    /// 仅声明客户端能力，让手机的 `MediumUpgradeData::SelectServer` 选择手机作为
    /// Wi-Fi Direct GO；随后手机通过 `ServerAvailable` 下发入组配置。
    pub fn build_p2p_upgrade_reply_for_query(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        _local_ip: &str,
    ) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        let info = self.local_wifi_info();
        p2p_client_upgrade_reply(
            query,
            _local_ip,
            &info.mac_addr,
            info.frequency_mhz,
            self.wifi_capabilities(Some(false)),
        )
    }
}

fn p2p_client_upgrade_reply(
    query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    _local_ip: &str,
    wifi_mac: &str,
    local_freq: u32,
    local_capabilities: u32,
) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
    use crate::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame,
        LogiConnServerQueryFrame, LogiConnUpgradeFrame,
    };
    let peer_freq = query
        .and_then(|q| q.client_config.as_ref())
        .map(|c| c.frequency)
        .filter(|&f| f >= 2400)
        .unwrap_or(local_freq);
    let role_select_type = query.map(|q| q.role_select_type).unwrap_or(0);
    // mi_connect_service 6.0.456.10 的 P2pRolePairInfo::ToString 与
    // ConnMediumsProtocol::ConvertToPb 确认字段 5..8 是网卡类型和链路传输模式。
    // 当前后端仅能加入手机的 GO，使用单网卡 GC:GO 配置（0/1），不声明建组能力。
    let p2p_role_pair = query.and_then(|q| q.p2p_role_pair.as_ref()).map(|peer| {
        LogiConnQueryP2pRolePairFrame {
            medium_type: 32,
            sub_medium_type: 32,
            role_pairs: peer
                .role_pairs
                .iter()
                .filter(|role| role.role_pair_type == 1 && role.can_be_server)
                .map(|role| LogiConnP2pRolePairInfo {
                    role_pair_type: 1, // 原生 gc:go 角色组合
                    priority: role.priority,
                    can_be_client: true,
                    can_be_server: false,
                    client_network_card_type: 0,
                    client_link_trans_mode: 1,
                    server_network_card_type: 0,
                    server_link_trans_mode: 1,
                })
                .collect(),
        }
    });

    LogiConnUpgradeFrame {
        frame_type: 2, // ServerQuery 应答，携带客户端能力与角色偏好
        server_available: None,
        server_query: Some(LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: peer_freq,
                band_or_cap: local_capabilities,
                mac_addr: wifi_mac.to_owned(),
                // tag 5 是原生 WLAN 配置数据；没有平台数据时留空，不能填入 IPv4 地址。
                wlan_info: String::new(),
            }),
            can_be_client: true,
            can_be_server: Some(false),
            role_select_type,
            p2p_role_pair,
        }),
        client_introduction: None,
        client_introduction_ack: None,
    }
}

/// 构造 `ServerQuery` 升级帧，请求手机担当 Wi-Fi Direct GO。
impl P2pPolicy {
    pub fn build_p2p_upgrade_query_frame(&self) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        use crate::wire::netbus_frame::{
            ConnectMediumClientConfig, LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame,
            LogiConnServerQueryFrame, LogiConnUpgradeFrame,
        };
        let info = self.local_wifi_info();
        LogiConnUpgradeFrame {
            frame_type: 2, // ServerQuery (1 = ServerAvailable, 2 = ServerQuery, 3 = ClientIntro, 4 = ClientIntroAck)
            server_available: None,
            server_query: Some(LogiConnServerQueryFrame {
                client_config: Some(ConnectMediumClientConfig {
                    medium_type: 32,
                    frequency: info.frequency_mhz,
                    band_or_cap: self.wifi_capabilities(Some(false)),
                    mac_addr: info.mac_addr,
                    wlan_info: String::new(),
                }),
                can_be_client: true,
                can_be_server: Some(false),
                role_select_type: 1,
                p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                    medium_type: 32,
                    sub_medium_type: 32,
                    role_pairs: vec![LogiConnP2pRolePairInfo {
                        role_pair_type: 1,
                        priority: 100,
                        can_be_client: true,
                        can_be_server: false,
                        client_network_card_type: 0,
                        client_link_trans_mode: 1,
                        server_network_card_type: 0,
                        server_link_trans_mode: 1,
                    }],
                }),
            }),
            client_introduction: None,
            client_introduction_ack: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{
        wifi_p2p::{P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiConnectionState},
        StopToken,
    };
    use std::net::SocketAddr;

    struct MockDriver(WifiConnectionState);

    impl WifiP2pDriver for MockDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: self.0,
                ..Default::default()
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("mock only tests negotiation")
        }
    }

    /// 将测试用地址文本解析为 `SocketAddr`；非法字面量会使测试失败。
    fn addr(value: &str) -> SocketAddr {
        value.parse().expect("socket address")
    }

    /// 确认私网地址被视为局域网地址，而 P2P、外网、链路本地与 IPv6 地址不计入。
    #[test]
    fn lan_addresses_are_recognised() {
        assert!(addr_is_lan(addr("192.168.2.131:44523")));
        assert!(addr_is_lan(addr("10.1.2.3:1234")));
        assert!(!addr_is_lan(addr("192.168.49.1:44523")));
        assert!(!addr_is_lan(addr("8.8.8.8:53")));
        assert!(!addr_is_lan(addr("169.254.10.1:1234")));
        assert!(!addr_is_lan(addr("[fe80::1]:1234")));
        assert!(is_wifi_p2p_go_addr(addr("192.168.49.1:44523")));
        assert!(is_wifi_p2p_go_addr(addr("192.168.49.88:52117")));
        assert!(!is_wifi_p2p_go_addr(addr("192.168.43.1:52117")));
        assert!(!is_wifi_p2p_go_addr(addr("192.168.1.1:52117")));
        assert!(!is_wifi_p2p_go_addr(addr("127.0.0.1:52117")));
        assert!(!is_wifi_p2p_go_addr(addr("192.0.2.1:52117")));
    }

    #[test]
    fn active_local_subnet_filters_stale_off_subnet_and_allows_joined_p2p_or_router() {
        use crate::host_api::LocalInterfaceInfo;
        let home_wifi = [LocalInterfaceInfo {
            name: "wlan0".into(),
            address: "192.168.1.15".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            running: true,
            point_to_point: false,
        }];
        assert!(!is_on_active_local_subnet(addr("192.168.49.1:52117"), &home_wifi));
        assert!(is_on_active_local_subnet(addr("192.168.1.20:52117"), &home_wifi));
        assert!(is_on_active_local_subnet(addr("127.0.0.1:52117"), &home_wifi));

        let joined_p2p = [LocalInterfaceInfo {
            name: "wlan0".into(),
            address: "192.168.49.2".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            running: true,
            point_to_point: false,
        }];
        assert!(is_on_active_local_subnet(addr("192.168.49.1:52117"), &joined_p2p));
        assert!(is_on_active_local_subnet(addr("192.0.2.10:52117"), &[]));
    }

    #[test]
    fn p2p_policy_tracks_handshake_and_association_lifetimes() {
        struct DummyGuard;
        impl P2pJoinGuard for DummyGuard {}

        let policy = P2pPolicy::default();
        assert!(!policy.is_p2p_handshaking());
        assert!(!policy.has_active_p2p_association());

        let hs = policy.begin_p2p_handshake();
        let assoc = policy.track_association(Box::new(DummyGuard));
        assert!(policy.is_p2p_handshaking());
        assert!(policy.has_active_p2p_association());

        drop(hs);
        assert!(!policy.is_p2p_handshaking());
        assert!(policy.has_active_p2p_association());

        drop(assoc);
        assert!(!policy.has_active_p2p_association());
    }

    /// 确认缺少可用 P2P 后端时不会声明或允许 Wi-Fi Direct 升级。
    #[test]
    fn platforms_without_p2p_never_offer_upgrade() {
        let policy = P2pPolicy::default();
        assert!(!policy.p2p_advertise_medium());
        assert!(!policy.p2p_upgrade_allowed(true));
        assert!(!policy.p2p_upgrade_allowed(false));
        // 不能入组时连“拒绝”都不回：手机把任何 upgrade 帧都当成正在接入。
        assert!(policy.p2p_query_response(true, None, "", true).is_none());
        // 能力位里也不能出现 Wi-Fi Direct 标志，否则手机会先问升级。
        assert_eq!(
            policy.wifi_capabilities(None) & crate::wire::netbus_frame::WIFI_CAPABILITIES_P2P_BITS,
            0
        );
    }

    /// 通用业务（如剪贴板）在同网时保持 WLAN，而互传（`pcmanager:miLyraShareTransfer`）
    /// 因手机端 `J1/q.java` 无 WLAN 回退分支，在平台支持 P2P 时必须允许升级且设备信息持续声明 P2P。
    #[test]
    fn auto_keeps_wlan_for_clipboard_but_allows_mishare_p2p_on_lan() {
        for state in [
            WifiConnectionState::Connected,
            WifiConnectionState::Disconnected,
            WifiConnectionState::Unknown,
        ] {
            let policy = P2pPolicy::new(Arc::new(MockDriver(state)), P2pPreference::Auto);
            // 已证实对端同网即不升级；本机 Wi-Fi 状态未知不应改变此规则。
            assert!(!policy.p2p_upgrade_allowed(true));
            assert!(policy.p2p_upgrade_allowed(false));
            assert!(policy.p2p_upgrade_allowed_for_service(true, true));
            assert!(policy.p2p_upgrade_allowed_for_service(true, false));
            policy.note_lan_peer_visible();
            assert!(policy.lan_peer_visible());
            assert!(policy.p2p_advertise_medium());
            assert_eq!(policy.wifi_capabilities(Some(true)), 0x0078_BCEF);
            assert_eq!(policy.local_wifi_info().state, state);
        }
    }

    #[test]
    fn different_instances_keep_preference_and_lan_observation_independent() {
        let first = P2pPolicy::new(
            Arc::new(MockDriver(WifiConnectionState::Unknown)),
            P2pPreference::Always,
        );
        let second = P2pPolicy::new(
            Arc::new(MockDriver(WifiConnectionState::Unknown)),
            P2pPreference::Never,
        );
        first.note_lan_peer_visible();
        assert!(first.observed_lan.lock().unwrap().is_some());
        assert!(second.observed_lan.lock().unwrap().is_none());
        assert!(first.p2p_upgrade_allowed(true));
        assert!(!second.p2p_upgrade_allowed(false));
    }
}

#[cfg(test)]
mod native_config_tests {
    use super::p2p_client_upgrade_reply;
    use crate::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnQueryP2pRolePairFrame, LogiConnServerQueryFrame,
    };
    use prost::Message;

    fn phone_query() -> LogiConnServerQueryFrame {
        // 以原生解码结构构造 gc:go 查询：优先级 5、双方允许，网卡 0、链路模式 1。
        let roles = hex::decode("082010201a0c080110051801200130014001").unwrap();
        LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: 5805,
                ..Default::default()
            }),
            can_be_client: true,
            can_be_server: Some(true),
            role_select_type: 1,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame::decode(&roles[..]).unwrap()),
        }
    }

    #[test]
    fn p2p_reply_uses_native_card_and_transport_fields() {
        let reply = p2p_client_upgrade_reply(
            Some(&phone_query()),
            "192.0.2.10",
            "02:00:00:00:00:01",
            2437,
            0x0078_BCEF,
        );
        let query = reply.server_query.unwrap();
        assert_eq!(reply.frame_type, 2);
        assert!(query.can_be_client);
        assert_eq!(query.can_be_server, Some(false));
        assert_eq!(query.role_select_type, 1);
        assert_eq!(query.client_config.unwrap().frequency, 5805);
        // 网卡字段 5/7 保持 0，链路模式字段 6/8 为 1，不得混入评分或频率。
        assert_eq!(
            hex::encode(query.p2p_role_pair.unwrap().encode_to_vec()),
            "082010201a0a08011005180130014001",
        );
    }

    #[test]
    fn p2p_reply_omits_unavailable_native_wlan_info() {
        let reply = p2p_client_upgrade_reply(
            Some(&phone_query()),
            "192.0.2.10",
            "02:00:00:00:00:01",
            2437,
            0x0078_BCEF,
        );
        let config = reply.server_query.unwrap().client_config.unwrap();
        assert_eq!(config.mac_addr, "02:00:00:00:00:01");
        assert!(config.wlan_info.is_empty());
        let wire = config.encode_to_vec();
        assert!(!wire
            .windows(b"192.0.2.10".len())
            .any(|part| part == b"192.0.2.10"));
    }

    #[test]
    fn p2p_reply_preserves_legacy_role_selection_without_inventing_pairs() {
        let query = LogiConnServerQueryFrame {
            can_be_client: true,
            can_be_server: Some(true),
            ..Default::default()
        };
        for peer in [None, Some(&query)] {
            let reply = p2p_client_upgrade_reply(peer, "192.0.2.10", "", 2437, 0x0078_BCEF);
            let query = reply.server_query.unwrap();
            assert_eq!(query.role_select_type, 0);
            assert!(query.p2p_role_pair.is_none());
        }
    }

    #[test]
    fn p2p_reply_does_not_offer_unsupported_roles_or_a_go_peer_cannot_host() {
        let mut query = phone_query();
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].role_pair_type = 2;
        let reply = p2p_client_upgrade_reply(Some(&query), "192.0.2.10", "", 2437, 0x0078_BCEF);
        assert!(reply
            .server_query
            .unwrap()
            .p2p_role_pair
            .unwrap()
            .role_pairs
            .is_empty());
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].role_pair_type = 1;
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].can_be_server = false;
        let reply = p2p_client_upgrade_reply(Some(&query), "192.0.2.10", "", 2437, 0x0078_BCEF);
        assert!(reply
            .server_query
            .unwrap()
            .p2p_role_pair
            .unwrap()
            .role_pairs
            .is_empty());
    }
}
