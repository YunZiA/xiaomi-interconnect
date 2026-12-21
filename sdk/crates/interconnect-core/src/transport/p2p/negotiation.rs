//! Wi-Fi Direct 介质声明、升级策略与 NetBus 协商帧。平台只提供接入能力与网络信息。

use crate::driver_api::wifi_p2p::{NoWifiP2pDriver, WifiInterfaceInfo, WifiP2pDriver};
use std::sync::{Arc, Mutex};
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
    preference: P2pPreference,
    observed_lan: Mutex<Option<Instant>>,
    created: Instant,
    last_advertised: Mutex<Option<bool>>,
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
            preference,
            observed_lan: Mutex::new(None),
            created: Instant::now(),
            last_advertised: Mutex::new(None),
        }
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

    /// 组装对端可见的 `medium_types`：只有本平台具备接入后端、偏好允许且策略判定应升级时才置位
    /// `WIFI_P2P`（32）。否则手机不会因本次声明而询问；如果手机仍按缓存发起升级，实际回落延迟
    /// 取决于它收到的帧（实测约 9–15 秒）。
    pub fn advertised_medium_types(&self, base: u32) -> u32 {
        let base = base & !P2P_MEDIUM_TYPE;
        if self.p2p_advertise_medium() {
            base | P2P_MEDIUM_TYPE
        } else {
            base
        }
    }

    /// 设备在线码里要上报的介质列表：与 `advertised_medium_types` 同源，
    /// 只有真能加入 P2P 组时才包含 `WIFI_P2P`（32），避免“介质没声明却上报在线”。
    pub fn advertised_online_media(&self) -> Vec<u32> {
        let mut media = vec![256, 128, 16384, 2];
        if self.p2p_advertise_medium() {
            media.push(P2P_MEDIUM_TYPE);
        }
        media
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

/// 该地址是否构成“对端已在局域网内”的证据：私有 IPv4、且不是 P2P 直连网段
/// `192.168.49.0/24`（手机当 GO 时的固定子网）。
pub fn addr_is_lan(addr: std::net::SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let octets = ip.octets();
            let is_p2p_subnet = octets[0] == 192 && octets[1] == 168 && octets[2] == 49;
            ip.is_private() && !is_p2p_subnet && !ip.is_link_local()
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
                "Ignoring Wi-Fi Direct upgrade request; phone will transfer over the WLAN path"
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
