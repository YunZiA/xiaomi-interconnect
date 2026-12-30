//! 出站任务专用的直连策略。与原实例共享驱动、熔断、保护和租约，不改变全局偏好。

use super::{NetworkProtectionGuard, P2pPolicy, P2pPreference, WifiDirectMode};
use crate::transport::p2p::ConnectionPath;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OutboundScope {
    Automatic,
    /// 已认证 WLAN 可作为备选，只允许独立接口并发。
    ConcurrentBeforeLan,
    /// 仅对当前身份提交的指定服务允许临时入组，禁止其他介质接管数据流。
    Explicit { service: &'static str, identity_revision: u64 },
}

impl OutboundScope {
    pub(super) fn is_explicit(self) -> bool {
        matches!(self, Self::Explicit { .. })
    }
}

impl P2pPolicy {
    /// 创建用户已明确允许切网的出站任务副本。身份代次取自任务提交时的宿主快照。
    /// 宿主未授权、直连禁用或已有其他直连占用时拒绝，不借用其他任务的许可。
    pub fn for_explicit_direct_send(&self, service: &'static str, identity_revision: u64) -> Option<Self> {
        if self.outbound != OutboundScope::Automatic || self.p2p_preference() == P2pPreference::Never
            || self.has_active_p2p_association() || self.is_p2p_handshaking()
        {
            return None;
        }
        let mut attempt = self.clone();
        attempt.outbound = OutboundScope::Explicit { service, identity_revision };
        attempt.service_upgrade_allowed(service, false).then_some(attempt)
    }

    /// 该次协商只能用蓝牙交换控制帧，文件正文必须经直连发送。
    pub fn requires_p2p_data(&self) -> bool {
        self.outbound != OutboundScope::Automatic
    }

    /// 已认证的 WLAN 控制连接可另开文件流，但尚无可复用的业务流。
    /// 仅当并发路径排在该 WLAN 前且能监测主网时返回本次协商专用策略。
    pub fn concurrent_before_lan(&self, service: &str) -> Option<Self> {
        if self.outbound != OutboundScope::Automatic || self.p2p_preference() == P2pPreference::Never
            || self.effective_wifi_direct_mode() == WifiDirectMode::LanOnly
            || self.effective_network_advanced_settings().prefer_lan_when_concurrent
            || self.has_active_p2p_association() || self.is_p2p_handshaking()
        {
            return None;
        }
        let mut attempt = self.clone();
        attempt.outbound = OutboundScope::ConcurrentBeforeLan;
        let paths = attempt.select_outbound_paths_for_service(service, false, true, true, false, false);
        if !matches!(paths.first(), Some(
            ConnectionPath::ConcurrentStaGoScc | ConnectionPath::ConcurrentStaGc | ConnectionPath::ConcurrentMultiChannel
        )) {
            return None;
        }
        attempt.require_lan_baseline(&attempt.begin_network_protection()).ok()?;
        Some(attempt)
    }

    /// 本次出站协商是否还保留着 WLAN 选择。此时蓝牙仅用于协商，不能自动接管文件流。
    pub fn has_lan_alternative(&self) -> bool {
        self.outbound == OutboundScope::ConcurrentBeforeLan
    }

    /// 协商和实际驱动操作之间可能隔着手机确认，提交前必须仍能取得保护基线。
    pub(crate) fn require_lan_baseline(&self, guard: &NetworkProtectionGuard) -> anyhow::Result<()> {
        if self.has_lan_alternative() && !guard.baseline().is_some_and(|network| network.connected) {
            anyhow::bail!(crate::errors::SdkError::new(
                crate::errors::SdkErrorCode::ServiceUnavailable,
                "无法监测当前主 Wi-Fi，跳过同网并发直连",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{wifi_p2p::*, StopToken};
    use crate::host_api::{HostAdapter, HostSnapshot, LocalInterfaceInfo, LocalNetworkIdentity};
    use crate::wire::netbus_frame::WifiP2pConfig;
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    const SERVICE: &str = "com.miui.mishare.connectivity:miShareBasic";

    struct Host {
        mode: WifiDirectMode,
        prefer_lan: bool,
    }

    impl HostAdapter for Host {
        fn snapshot(&self) -> HostSnapshot { unreachable!() }
        fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor { unreachable!() }
        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> { Vec::new() }
        fn local_network_identity(&self) -> LocalNetworkIdentity { Default::default() }
        fn wifi_direct_mode(&self) -> WifiDirectMode { self.mode }
        fn network_advanced_settings(&self) -> NetworkAdvancedSettings {
            NetworkAdvancedSettings { prefer_lan_when_concurrent: self.prefer_lan, ..Default::default() }
        }
        fn allow_p2p_upgrade(&self, service: &str, peer_on_lan: bool) -> bool {
            peer_on_lan && service == SERVICE
        }
        fn allow_explicit_direct_send(&self, service: &str, revision: u64) -> bool {
            service == SERVICE && revision == 7
        }
    }

    #[derive(Default)]
    struct Driver {
        go: CapabilityState,
        gc: CapabilityState,
        no_client_roles: bool,
        prompt: bool,
        unsafe_action: AtomicBool,
        lost_snapshot: AtomicBool,
    }

    impl WifiP2pDriver for Driver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities { join_legacy_ap: true, discover_group: true, host_autonomous_go: true }
        }
        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                sta_go: self.go, sta_gc: self.gc, same_channel: self.go, ..Default::default()
            }
        }
        fn concurrent_join_requires_prompt(&self) -> bool { self.prompt }
        fn supports_role_pair_type(&self, role: i32) -> bool {
            !self.no_client_roles && matches!(role, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP)
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo { state: WifiConnectionState::Connected, frequency_mhz: 5180, ..Default::default() })
        }
        fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
            action == P2pAction::JoinLegacySwitchSta || self.unsafe_action.load(Ordering::Acquire)
        }
        fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
            (!self.lost_snapshot.load(Ordering::Acquire)).then(|| PrimaryNetworkSnapshot {
                connected: true, interface: NetworkInterfaceId("fixture-wifi".into()),
                network_fingerprint: [1; 32], local_addresses: vec![], default_route: None,
                frequency_mhz: Some(5180), connectivity: ConnectivityState::Online,
            })
        }
        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
            panic!("已有 WLAN 的尝试不能调用物理入组驱动")
        }
        fn host_group(&self, _: &P2pHostConfig, _: StopToken) -> anyhow::Result<P2pHostedGroup> {
            panic!("主网基线丢失后不能开始建组")
        }
    }

    fn policy(driver: Arc<Driver>, mode: WifiDirectMode, prefer_lan: bool, preference: P2pPreference) -> P2pPolicy {
        P2pPolicy::new(driver, preference).with_host(Arc::new(Host { mode, prefer_lan }))
    }

    #[test]
    fn explicit_same_lan_can_join_the_phone_without_granting_any_other_route() {
        let driver = Arc::new(Driver::default());
        let base = policy(driver.clone(), WifiDirectMode::ConcurrentOnly, true, P2pPreference::Auto);
        let direct = base.for_explicit_direct_send(SERVICE, 7).unwrap();
        assert!(direct.requires_p2p_data() && !direct.has_lan_alternative());
        assert_eq!(direct.select_outbound_paths_for_service(SERVICE, true, true, true, true, false),
            [ConnectionPath::LegacySwitchToPhoneGo]);
        assert_eq!(direct.allowed_outbound_p2p_roles(SERVICE, true), (true, false));
        assert!(direct.p2p_query_response_for_service(true, true, None, "", true).is_none());
        let reply = direct.p2p_query_response_for_named_service(SERVICE, true, true, None, "", true)
            .unwrap().server_query.unwrap();
        assert!(reply.can_be_client_enabled() && !reply.can_be_server);
        for other in ["fixture:cast", "fixture:miShareBasic", "pcmanager:miLyraShareTransfer"] {
            assert_eq!(direct.allowed_outbound_p2p_roles(other, false), (false, false));
            assert!(direct.p2p_query_response_for_named_service(other, true, true, None, "", false).is_none());
            assert!(direct.join_for_service(other, false, &WifiP2pConfig::default(), &StopToken::default(), || Ok(())).is_err());
        }
        assert!(base.for_explicit_direct_send(SERVICE, 8).is_none());
        assert!(direct.for_explicit_direct_send(SERVICE, 7).is_none());
        assert!(direct.concurrent_before_lan(SERVICE).is_none());
        assert!(!base.requires_p2p_data());
        assert!(!base.allow_client_join_for_service(SERVICE, true));
        assert_eq!(base.select_outbound_paths_for_service(SERVICE, false, true, true, false, false),
            [ConnectionPath::SameSubnetLan]);
        for (mode, preference) in [(WifiDirectMode::LanOnly, P2pPreference::Always),
            (WifiDirectMode::AllowSwitch, P2pPreference::Never)] {
            assert!(policy(driver.clone(), mode, true, preference).for_explicit_direct_send(SERVICE, 7).is_none());
        }
        let handshake = base.begin_p2p_handshake();
        assert!(base.for_explicit_direct_send(SERVICE, 7).is_none());
        drop(handshake);
        let token = direct.register_active_p2p_session(&StopToken::default());
        base.revoke_active_p2p_sessions();
        assert!(direct.join_for_service(SERVICE, false, &WifiP2pConfig::default(), &token, || Ok(())).is_err());
    }

    #[test]
    fn explicit_offer_keeps_safe_host_and_client_roles_and_rejects_disruptive_concurrency() {
        let driver = Arc::new(Driver { go: CapabilityState::Verified, ..Default::default() });
        let base = policy(driver.clone(), WifiDirectMode::ConcurrentOnly, true, P2pPreference::Auto);
        let direct = base.for_explicit_direct_send(SERVICE, 7).unwrap();
        let frame = direct.build_p2p_upgrade_query_frame_for_service(SERVICE, true).unwrap();
        let roles = frame.server_query.unwrap();
        assert!(roles.can_be_client_enabled() && roles.can_be_server);
        assert_eq!(direct.select_outbound_paths_for_service(SERVICE, false, true, true, true, false),
            [ConnectionPath::ConcurrentStaGoScc, ConnectionPath::LegacySwitchToPhoneGo]);
        driver.unsafe_action.store(true, Ordering::Release);
        assert_eq!(direct.allowed_outbound_p2p_roles(SERVICE, true), (true, false));
        assert!(!direct.authorize_action_with_impact(SERVICE, P2pAction::JoinLegacySwitchSta, true, &|| false));
        assert!(!direct.authorize_action_with_impact(SERVICE, P2pAction::JoinConcurrentGc, true, &|| true));
    }

    #[test]
    fn same_lan_auto_offers_only_safe_roles_and_preserves_the_original_policy() {
        use CapabilityState::*;
        for (go, gc, client, server) in [
            (Advertised, Unknown, false, true), (Unknown, Verified, true, false),
            (Verified, Advertised, true, true), (Unstable, Verified, true, false),
        ] {
            let driver = Arc::new(Driver { go, gc, ..Default::default() });
            let base = policy(driver, WifiDirectMode::ConcurrentOnly, false, P2pPreference::Auto);
            let attempt = base.concurrent_before_lan(SERVICE).unwrap();
            let query = attempt.build_p2p_upgrade_query_frame_for_service(SERVICE, true).unwrap().server_query.unwrap();
            assert_eq!((query.can_be_client_enabled(), query.can_be_server), (client, server));
            assert!(!attempt.allow_client_join_for_service("fixture:other", false));
            assert!(!base.p2p_upgrade_allowed(true));
            assert!(!base.has_lan_alternative());
        }
    }

    #[test]
    fn unavailable_client_roles_never_hide_a_host_or_produce_an_empty_offer() {
        for go in [CapabilityState::Verified, CapabilityState::Unsupported] {
            let driver = Arc::new(Driver {
                go,
                gc: CapabilityState::Verified,
                no_client_roles: true,
                ..Default::default()
            });
            let base = policy(driver, WifiDirectMode::ConcurrentOnly, false, P2pPreference::Auto);
            let attempt = base.concurrent_before_lan(SERVICE).unwrap();
            let host = go == CapabilityState::Verified;
            assert_eq!(attempt.allowed_outbound_p2p_roles(SERVICE, true), (false, host));
            let frame = attempt.build_p2p_upgrade_query_frame_for_service(SERVICE, true);
            assert_eq!(frame.is_some(), host);
            if let Some(frame) = frame {
                let query = frame.server_query.unwrap();
                assert!(query.can_be_server && !query.can_be_client_enabled());
                let roles = query.p2p_role_pair.unwrap().role_pairs;
                assert_eq!(roles.len(), 1);
                assert_eq!(roles[0].role_pair_type, ROLE_PAIR_GC_GO);
                assert!(roles[0].can_be_server && !roles[0].can_be_client);
            }
        }
    }

    #[test]
    fn same_lan_requery_preserves_non_disruptive_client_roles() {
        let driver = Arc::new(Driver { gc: CapabilityState::Verified, ..Default::default() });
        let base = policy(driver, WifiDirectMode::AllowSwitch, false, P2pPreference::Auto);
        let attempt = base.concurrent_before_lan(SERVICE).unwrap();
        let offer = attempt.build_p2p_upgrade_query_frame_for_service(SERVICE, true).unwrap();
        assert_eq!(P2pPolicy::client_role_pair_types_in_reply(&offer), [ROLE_PAIR_GC_GO]);
        let mut peer = base.build_p2p_upgrade_query_frame().server_query.unwrap();
        peer.can_be_server = true;
        let pairs = &mut peer.p2p_role_pair.as_mut().unwrap().role_pairs;
        assert_eq!(pairs.len(), 2);
        for role in pairs {
            role.can_be_server = true;
        }
        for required in [false, true] {
            let reply = attempt
                .p2p_query_response_for_named_service(SERVICE, required, true, Some(&peer), "", true)
                .unwrap();
            assert_eq!(P2pPolicy::client_role_pair_types_in_reply(&reply), [ROLE_PAIR_GC_GO]);
        }
    }

    #[test]
    fn system_prompt_cannot_be_requested_by_an_inbound_or_background_offer() {
        let driver = Arc::new(Driver { gc: CapabilityState::Advertised, prompt: true, ..Default::default() });
        let base = policy(driver, WifiDirectMode::ConcurrentOnly, false, P2pPreference::Auto);
        assert!(!base.allow_client_join_for_service(SERVICE, true));
        let attempt = base.concurrent_before_lan(SERVICE).unwrap();
        assert_eq!(attempt.allowed_outbound_p2p_roles(SERVICE, true), (true, false));
        assert!(!base.allow_client_join_for_service(SERVICE, true));
        assert!(!attempt.allow_client_join_for_service("fixture:other", true));
    }

    #[test]
    fn missing_capability_or_permission_keeps_wlan_even_if_legacy_join_exists() {
        use CapabilityState::*;
        for go in [Unknown, Unsupported, Unstable] {
            let driver = Arc::new(Driver { go, ..Default::default() });
            assert!(policy(driver, WifiDirectMode::AllowSwitch, false, P2pPreference::Always)
                .concurrent_before_lan(SERVICE).is_none());
        }
        let driver = Arc::new(Driver { go: Advertised, ..Default::default() });
        for (mode, prefer, preference) in [
            (WifiDirectMode::LanOnly, false, P2pPreference::Always),
            (WifiDirectMode::ConcurrentOnly, true, P2pPreference::Always),
            (WifiDirectMode::ConcurrentOnly, false, P2pPreference::Never),
        ] {
            assert!(policy(driver.clone(), mode, prefer, preference).concurrent_before_lan(SERVICE).is_none());
        }
        let base = policy(driver.clone(), WifiDirectMode::AllowSwitch, false, P2pPreference::Auto);
        let attempt = base.concurrent_before_lan(SERVICE).unwrap();
        assert!(!attempt.allow_client_join_for_service(SERVICE, false));
        assert!(attempt.join_for_service(SERVICE, false, &WifiP2pConfig::default(), &StopToken::default(), || Ok(())).is_err());
        driver.unsafe_action.store(true, Ordering::Release);
        assert!(base.concurrent_before_lan(SERVICE).is_none());
        assert!(!attempt.allow_host_autonomous_go(SERVICE, false));
        driver.unsafe_action.store(false, Ordering::Release);
        driver.lost_snapshot.store(true, Ordering::Release);
        assert!(base.concurrent_before_lan(SERVICE).is_none());
        assert!(attempt.host_for_service(SERVICE, false, &P2pHostConfig::default(), &StopToken::default()).is_err());
    }
}
