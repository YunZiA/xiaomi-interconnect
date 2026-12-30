//! Wi-Fi Direct 介质声明、升级策略与 NetBus 协商帧。平台只提供接入能力与网络信息。

use super::{
    builtin_compatibility_rules, evaluate_compatibility_rules, finalize_observed_go_channel,
    plan_concurrent_channel, ChannelConcurrency, ChannelPlanRejectReason,
    CompatibilityHistoryStore, EffectiveCompatibilityPolicy, NetworkProtectionGuard,
    ProtectionVerdict, TransferRateCoordinator, WifiChannelPlan,
};
use crate::domain::peer::{PeerIdentity, ShortDeviceId};
use crate::driver_api::wifi_p2p::{
    CapabilityState, NetworkAnomaly, NoWifiP2pDriver, P2pAction, P2pHostedGroup, P2pJoinGuard,
    WifiBand, WifiConcurrencyCapabilities, WifiConnectionState, WifiDirectMode, WifiInterfaceInfo,
    WifiP2pDriver,
};
use crate::driver_api::StopToken;
use std::collections::HashMap;
use std::net::SocketAddr;
use crate::util::lock_policy::{CacheMutex, LatchMutex};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, info};

mod guards;
mod outbound;

pub use guards::SharedPeerLinkGuard;
pub(crate) use guards::{P2pHandshakeGuard, P2pProtectionWatchdog};
use guards::{record_unstable_inner, TrackedP2pJoinGuard};
use outbound::OutboundScope;

/// 小米 `ConnectMediumType.WIFI_P2P`：手机据此把 MiShare 升级到 Wi-Fi Direct。
pub const P2P_MEDIUM_TYPE: u32 = 32;
pub use crate::driver_api::wifi_p2p::{ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP};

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

/// 实例持有的 P2P 能力、协商策略、兼容性历史缓存、速率协调与共享物理租约。
#[derive(Clone)]
pub struct P2pPolicy {
    driver: Arc<dyn WifiP2pDriver>,
    host: Option<Arc<dyn crate::host_api::HostAdapter>>,
    preference: P2pPreference,
    /// 仅出站协商副本持有任务范围，原策略和其他业务不继承本次选择。
    outbound: OutboundScope,
    observed_lan: Arc<CacheMutex<Option<Instant>>>,
    created: Instant,
    last_advertised: Arc<LatchMutex<Option<bool>>>,
    active_associations: Arc<AtomicUsize>,
    active_action: Arc<LatchMutex<Option<P2pAction>>>,
    handshaking: Arc<AtomicUsize>,
    history: Arc<CacheMutex<CompatibilityHistoryStore>>,
    last_channel_plan: Arc<CacheMutex<Option<WifiChannelPlan>>>,
    primary_interruptions: Arc<AtomicU64>,
    rate_coordinator: Arc<TransferRateCoordinator>,
    shared_peer_leases: Arc<LatchMutex<HashMap<ShortDeviceId, (SocketAddr, usize)>>>,
    active_session_stops: Arc<LatchMutex<Vec<StopToken>>>,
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
            outbound: OutboundScope::Automatic,
            observed_lan: Arc::new(CacheMutex::new(None, "P2P 局域网对端可见时间缓存")),
            created: Instant::now(),
            last_advertised: Arc::new(LatchMutex::new(None)),
            active_associations: Arc::new(AtomicUsize::new(0)),
            active_action: Arc::new(LatchMutex::new(None)),
            handshaking: Arc::new(AtomicUsize::new(0)),
            history: Arc::new(CacheMutex::new(
                CompatibilityHistoryStore::default(),
                "Wi-Fi 并发兼容性历史缓存",
            )),
            last_channel_plan: Arc::new(CacheMutex::new(None, "Wi-Fi 并发信道规划缓存")),
            primary_interruptions: Arc::new(AtomicU64::new(0)),
            rate_coordinator: Arc::new(TransferRateCoordinator::default()),
            shared_peer_leases: Arc::new(LatchMutex::new(HashMap::new())),
            active_session_stops: Arc::new(LatchMutex::new(Vec::new())),
        }
    }

    /// 当前实例是否正持有临时 Wi-Fi Direct 入组关联（用于阻止临时 GO 地址写入持久化局域网缓存）。
    pub fn has_active_p2p_association(&self) -> bool {
        self.active_associations.load(Ordering::Acquire) > 0
    }

    /// 返回当前活跃 P2P 关联对应的物理动作类别（用于诊断界面精确展示 `sta_go`/`sta_gc`/`legacy_switch`）。
    pub fn active_p2p_action(&self) -> Option<P2pAction> {
        if !self.has_active_p2p_association() {
            return None;
        }
        self.active_action.with(|slot| *slot)
    }

    /// 当前实例是否正处于 P2P 入组或控制/端口握手窗口（数据通道建立后即释放，允许常规业务复用链路）。
    pub fn is_p2p_handshaking(&self) -> bool {
        self.handshaking.load(Ordering::Acquire) > 0
    }

    pub(crate) fn track_association_for_action(
        &self,
        action: P2pAction,
        guard: Box<dyn P2pJoinGuard>,
    ) -> Box<dyn P2pJoinGuard> {
        self.active_associations.fetch_add(1, Ordering::AcqRel);
        self.active_action.with(|slot| *slot = Some(action));
        Box::new(TrackedP2pJoinGuard::new(
            guard,
            Arc::clone(&self.active_associations),
            Arc::clone(&self.active_action),
            Arc::clone(&self.rate_coordinator),
        ))
    }

    pub(crate) fn begin_p2p_handshake(&self) -> P2pHandshakeGuard {
        self.handshaking.fetch_add(1, Ordering::AcqRel);
        P2pHandshakeGuard::new(Arc::clone(&self.handshaking))
    }

    pub fn with_host(mut self, host: Arc<dyn crate::host_api::HostAdapter>) -> Self {
        let records = host.load_wifi_compatibility_records();
        *self.history.lock() = CompatibilityHistoryStore::new(records);
        self.rate_coordinator
            .set_settings(host.network_advanced_settings());
        self.host = Some(host);
        self
    }

    /// 只检查当前宿主业务策略，平台能力仍由介质协商判定。
    pub fn service_upgrade_allowed(&self, service: &str, peer_on_lan: bool) -> bool {
        self.service_upgrade_allowed_for_wire(service, peer_on_lan, false)
    }

    /// 按完整 WLAN 线路检查宿主策略。同网必需 P2P 的线路不会把局域网证据传给
    /// “同网优先 WLAN”的宿主策略，避免线路契约被全局网络偏好覆盖。
    pub fn service_upgrade_allowed_for_wire(
        &self,
        service: &str,
        peer_on_lan: bool,
        p2p_required_on_lan: bool,
    ) -> bool {
        if let OutboundScope::Explicit { service: target, identity_revision } = self.outbound {
            return service == target && self.host.as_ref().is_some_and(|host| {
                host.wifi_direct_mode() != WifiDirectMode::LanOnly
                    && host.allow_explicit_direct_send(service, identity_revision)
            });
        }
        let host_peer_on_lan = if p2p_required_on_lan {
            false
        } else {
            peer_on_lan || self.has_lan_alternative()
        };
        self.host
            .as_ref()
            .is_none_or(|host| host.allow_p2p_upgrade(service, host_peer_on_lan))
    }

    /// 返回当前生效的直连模式；未装配宿主时保守按 `AllowSwitch`（兼容纯驱动离线单测）。
    pub fn effective_wifi_direct_mode(&self) -> WifiDirectMode {
        self.host
            .as_ref()
            .map_or(WifiDirectMode::AllowSwitch, |host| host.wifi_direct_mode())
    }

    /// 返回当前生效的高级网络调节设置。
    pub fn effective_network_advanced_settings(
        &self,
    ) -> crate::driver_api::wifi_p2p::NetworkAdvancedSettings {
        self.host
            .as_ref()
            .map_or_else(Default::default, |host| host.network_advanced_settings())
    }

    pub(super) fn service_action_allowed_with_impact_for_wire(
        &self,
        service: &str,
        peer_on_lan: bool,
        action: P2pAction,
        switches_primary_wifi: bool,
        p2p_required_on_lan: bool,
    ) -> bool {
        if action == P2pAction::JoinConcurrentGc
            && !self.requires_p2p_data()
            && self.driver.concurrent_join_requires_prompt()
        {
            return false;
        }
        if self.outbound.is_explicit() {
            // 仅加入手机临时组可切网。声明为并发的驱动动作仍须保持主网。
            return self.service_upgrade_allowed_for_wire(service, peer_on_lan, p2p_required_on_lan) && match action {
                P2pAction::JoinLegacySwitchSta => self.driver.capabilities().join_legacy_ap,
                P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc => !switches_primary_wifi,
            };
        }
        if self.has_lan_alternative()
            && !p2p_required_on_lan
            && (switches_primary_wifi || action == P2pAction::JoinLegacySwitchSta)
        {
            return false;
        }
        let host_peer_on_lan = if p2p_required_on_lan {
            false
        } else {
            peer_on_lan || self.has_lan_alternative()
        };
        match self.host.as_ref() {
            None => true,
            Some(host) => {
                host.wifi_direct_mode().permits_action(switches_primary_wifi)
                    && host.allow_p2p_action_with_impact(
                        service,
                        host_peer_on_lan,
                        action,
                        switches_primary_wifi,
                    )
            }
        }
    }

    pub(super) fn service_action_allowed(
        &self,
        service: &str,
        peer_on_lan: bool,
        action: P2pAction,
    ) -> bool {
        self.service_action_allowed_for_wire(service, peer_on_lan, action, false)
    }

    pub(super) fn service_action_allowed_for_wire(
        &self,
        service: &str,
        peer_on_lan: bool,
        action: P2pAction,
        p2p_required_on_lan: bool,
    ) -> bool {
        let switches_primary_wifi = self.switches_primary_wifi_for(action);
        self.service_action_allowed_with_impact_for_wire(
            service,
            peer_on_lan,
            action,
            switches_primary_wifi,
            p2p_required_on_lan,
        )
    }

    pub(super) fn authorize_action_with_impact(
        &self,
        service: &str,
        action: P2pAction,
        switches_primary_wifi: bool,
        active: &dyn Fn() -> bool,
    ) -> bool {
        self.authorize_action_with_impact_for_wire(
            service,
            action,
            switches_primary_wifi,
            active,
            false,
        )
    }

    pub(super) fn authorize_action_with_impact_for_wire(
        &self,
        service: &str,
        action: P2pAction,
        switches_primary_wifi: bool,
        active: &dyn Fn() -> bool,
        p2p_required_on_lan: bool,
    ) -> bool {
        if self.outbound.is_explicit() {
            // 选择设备时已确认本次切网，提交前仍需检查撤销和任务存活状态。
            return active()
                && self.service_action_allowed_with_impact_for_wire(
                    service,
                    false,
                    action,
                    switches_primary_wifi,
                    p2p_required_on_lan,
                );
        }
        if self.has_lan_alternative()
            && !self.service_action_allowed_with_impact_for_wire(
                service,
                true,
                action,
                switches_primary_wifi,
                p2p_required_on_lan,
            )
        {
            return false;
        }
        match self.host.as_ref() {
            None => true,
            Some(host) => {
                host.wifi_direct_mode().permits_action(switches_primary_wifi)
                    && host.authorize_p2p_action_with_impact(
                        service,
                        action,
                        switches_primary_wifi,
                        active,
                    )
            }
        }
    }

    /// 在驱动建组/入组返回 `Err` 时提取结构化 `P2pPrimaryNetworkError` 或复核主网保护守卫，
    /// 确保驱动内部自清理后仍能准确累计主网中断计数并触发 `Unstable` 熔断。
    pub fn record_driver_error_anomaly(
        &self,
        action: P2pAction,
        err: &anyhow::Error,
        guard: Option<&mut NetworkProtectionGuard>,
    ) -> Option<NetworkAnomaly> {
        let structured = err
            .downcast_ref::<crate::driver_api::wifi_p2p::P2pPrimaryNetworkError>()
            .map(|e| e.anomaly)
            .filter(|anomaly| anomaly.marks_adapter_unstable());
        let anomaly = structured.or_else(|| {
            guard.and_then(|g| match self.poll_network_protection(g) {
                ProtectionVerdict::AbortAndRecover {
                    anomaly,
                    mark_unstable: true,
                    ..
                } => Some(anomaly),
                _ => None,
            })
        });
        if let Some(anomaly) = anomaly {
            self.record_concurrent_session_unstable(action, anomaly);
        }
        anomaly
    }

    fn current_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default()
    }

    fn current_band(&self) -> Option<WifiBand> {
        let freq = self.local_wifi_info().frequency_mhz;
        WifiBand::from_frequency_mhz(freq)
    }

    fn compatibility_policy_for(
        &self,
        caps: &WifiConcurrencyCapabilities,
    ) -> EffectiveCompatibilityPolicy {
        evaluate_compatibility_rules(caps, builtin_compatibility_rules())
    }

    /// 返回融合驱动探测、本机兼容性历史记录与静态修正规则后的生效并发能力画像。
    pub fn effective_concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        let band = self.current_band();
        let raw = self.driver.concurrency_capabilities();
        let effective = self
            .history
            .lock()
            .effective_capabilities(&raw, band, Self::current_unix_ms());
        self.apply_compatibility_rules(effective)
    }

    /// 周期诊断使用同一份被动快照计算频段与并发能力，避免为补全频段再次触发主动查询。
    pub fn wifi_diagnostics(&self) -> (WifiInterfaceInfo, WifiConcurrencyCapabilities) {
        let wifi = self.driver.passive_wifi_info().unwrap_or_default();
        let band = WifiBand::from_frequency_mhz(wifi.frequency_mhz);
        let raw = self.driver.concurrency_capabilities();
        let caps = self
            .history
            .lock()
            .diagnostic_capabilities(&raw, band, Self::current_unix_ms());
        (wifi, self.apply_compatibility_rules(caps))
    }

    fn apply_compatibility_rules(
        &self,
        mut effective: WifiConcurrencyCapabilities,
    ) -> WifiConcurrencyCapabilities {
        let compat = self.compatibility_policy_for(&effective);
        if compat.disable_concurrent_go {
            effective.sta_go = CapabilityState::Unsupported;
        }
        if compat.disable_concurrent_gc {
            effective.sta_gc = CapabilityState::Unsupported;
        }
        if compat.disable_mcc {
            effective.multi_channel = CapabilityState::Unsupported;
        }
        self.rate_coordinator
            .set_compatibility_airtime_cap(compat.max_airtime_ratio_pct);
        effective
    }

    /// 按具体 P2P 物理动作判断是否会打断当前主 Wi-Fi 连接。
    pub fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        let effective = self.effective_concurrency_capabilities();
        match action {
            P2pAction::HostAutonomousGo => {
                if !effective.sta_go.is_usable_for_concurrent() {
                    return true;
                }
                self.driver.switches_primary_wifi_for(action)
            }
            P2pAction::JoinConcurrentGc => {
                if !effective.sta_gc.is_usable_for_concurrent() {
                    return true;
                }
                self.driver.switches_primary_wifi_for(action)
            }
            P2pAction::JoinLegacySwitchSta => self.driver.switches_primary_wifi_for(action),
        }
    }

    /// 关联提交前（授权期、扫描探测期及写 profile 前）实时判断入组动作是否会切走用户主 Wi-Fi。
    /// 强制走 `driver.live_wifi_association()` 绕过短期缓存：只要网卡当前非 `Disconnected`
    /// 且并非已连在 `target_ssid` 上，一律判定为会切主网（`true`）。
    pub(super) fn live_switches_primary_wifi_before_associate(
        &self,
        action: P2pAction,
        target_ssid: &str,
    ) -> bool {
        match action {
            P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc => {
                self.switches_primary_wifi_for(action)
            }
            P2pAction::JoinLegacySwitchSta => match self.driver.live_wifi_association() {
                None => true,
                Some(assoc) => match assoc.state {
                    WifiConnectionState::Disconnected => false,
                    WifiConnectionState::Unknown => true,
                    WifiConnectionState::Connected => {
                        let target = target_ssid.trim();
                        !(!target.is_empty() && assoc.connected_ssid.as_deref() == Some(target))
                    }
                },
            },
        }
    }

    /// 关联提交后（等待 DHCP 及入组返回后二次复核）实时判断本次连接是否侵占了用户主 Wi-Fi。
    /// - 若提交关联前主 Wi-Fi 已处于连接态（`had_primary_wifi_before_associate == true`），保持 `true`；
    /// - 若提交关联前已确认网卡空闲，则仅当观测到网卡当前关联到了非 `target_ssid` 的其他网络时才返回 `true`，
    ///   连上本次目标 `target_ssid`（或无 SSID 回传的极简驱动）不会误触发自我撤销。
    pub(super) fn live_switches_primary_wifi_after_associate(
        &self,
        action: P2pAction,
        target_ssid: &str,
        had_primary_wifi_before_associate: bool,
    ) -> bool {
        match action {
            P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc => {
                self.switches_primary_wifi_for(action)
            }
            P2pAction::JoinLegacySwitchSta => {
                if had_primary_wifi_before_associate {
                    return true;
                }
                match self.driver.live_wifi_association() {
                    None => true,
                    Some(assoc) => match assoc.state {
                        WifiConnectionState::Disconnected => false,
                        WifiConnectionState::Unknown => true,
                        WifiConnectionState::Connected => {
                            let target = target_ssid.trim();
                            !target.is_empty()
                                && assoc
                                    .connected_ssid
                                    .as_deref()
                                    .is_some_and(|ssid| !ssid.is_empty() && ssid != target)
                        }
                    },
                }
            }
        }
    }

    /// 判断当前是否允许以不切主网的本机 Autonomous GO 方式承接该业务。
    pub fn allow_host_autonomous_go(&self, service: &str, peer_on_lan: bool) -> bool {
        self.allow_host_autonomous_go_for_wire(service, peer_on_lan, false)
    }

    /// 按完整 WLAN 线路判断本机 Autonomous GO 建组能力。
    pub fn allow_host_autonomous_go_for_wire(
        &self,
        service: &str,
        peer_on_lan: bool,
        p2p_required_on_lan: bool,
    ) -> bool {
        if self.p2p_preference() == P2pPreference::Never {
            return false;
        }
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.wifi_direct_mode() == WifiDirectMode::LanOnly)
        {
            return false;
        }
        if !self.driver.capabilities().host_autonomous_go {
            return false;
        }
        if !self
            .effective_concurrency_capabilities()
            .sta_go
            .is_usable_for_concurrent()
        {
            return false;
        }
        self.service_action_allowed_for_wire(service, peer_on_lan, P2pAction::HostAutonomousGo, p2p_required_on_lan)
    }

    /// 结合生效并发能力选择当前首选的客户端入组动作（优先独立并发 GC，其次物理切网 STA）。
    pub fn preferred_client_join_action(&self) -> Option<P2pAction> {
        self.preferred_client_join_action_for_wire(false)
    }

    /// 按完整 WLAN 线路选择客户端入组动作。同网必需 P2P 时允许在没有局域网回退需求的情况下
    /// 选择会切换主网的传统入组动作，最终仍受宿主的直连模式和授权门控。
    pub fn preferred_client_join_action_for_wire(&self, p2p_required_on_lan: bool) -> Option<P2pAction> {
        if self
            .effective_concurrency_capabilities()
            .sta_gc
            .is_usable_for_concurrent()
            && (self.requires_p2p_data() || !self.driver.concurrent_join_requires_prompt())
        {
            Some(P2pAction::JoinConcurrentGc)
        } else if (p2p_required_on_lan || !self.has_lan_alternative())
            && self.driver.capabilities().join_legacy_ap
        {
            Some(P2pAction::JoinLegacySwitchSta)
        } else {
            None
        }
    }

    /// 按已经协商出的角色选择客户端入组动作。
    ///
    /// 角色 4 表示手机提供 SoftAP，Linux 驱动必须通过传统 STA 入组并使用 DHCP
    /// 获取本机地址，因此不能把它改写成独立并发 GC。角色 0 仅用于兼容未携带
    /// 角色字段的旧帧，按传统 role 1 处理。
    pub fn preferred_client_join_action_for_role(
        &self,
        role_pair_type: i32,
        p2p_required_on_lan: bool,
    ) -> Option<P2pAction> {
        let role_pair_type = (role_pair_type != 0)
            .then_some(role_pair_type)
            .unwrap_or(ROLE_PAIR_GC_GO);
        if !self.driver.supports_role_pair_type(role_pair_type) {
            return None;
        }
        if role_pair_type == ROLE_PAIR_STA_SOFT_AP {
            self.driver
                .capabilities()
                .join_legacy_ap
                .then_some(P2pAction::JoinLegacySwitchSta)
        } else {
            self.preferred_client_join_action_for_wire(p2p_required_on_lan)
        }
    }

    /// 判断是否允许向手机回发 `can_be_client = true` 或执行客户端入组；
    /// 用于在回发 `ServerQuery` 应答前封死未授权切网导致的 15 秒协议黑洞。
    pub fn allow_client_join_for_service(&self, service: &str, peer_on_lan: bool) -> bool {
        self.allow_client_join_for_service_for_wire(service, peer_on_lan, false)
    }

    /// 按完整 WLAN 线路判断是否允许回发客户端角色并执行入组。
    pub fn allow_client_join_for_service_for_wire(
        &self,
        service: &str,
        peer_on_lan: bool,
        p2p_required_on_lan: bool,
    ) -> bool {
        if self.p2p_preference() == P2pPreference::Never {
            return false;
        }
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.wifi_direct_mode() == WifiDirectMode::LanOnly)
        {
            return false;
        }
        let Some(action) = self.preferred_client_join_action_for_wire(p2p_required_on_lan) else {
            return false;
        };
        self.service_action_allowed_for_wire(service, peer_on_lan, action, p2p_required_on_lan)
    }

    /// 按已协商角色判断是否允许以客户端入组。
    pub fn allow_client_join_for_service_with_role(
        &self,
        service: &str,
        peer_on_lan: bool,
        role_pair_type: i32,
    ) -> bool {
        self.allow_client_join_for_service_with_role_for_wire(
            service,
            peer_on_lan,
            role_pair_type,
            false,
        )
    }

    /// 按完整 WLAN 线路与已协商角色判断是否允许执行客户端入组。
    pub fn allow_client_join_for_service_with_role_for_wire(
        &self,
        service: &str,
        peer_on_lan: bool,
        role_pair_type: i32,
        p2p_required_on_lan: bool,
    ) -> bool {
        if self.p2p_preference() == P2pPreference::Never {
            return false;
        }
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.wifi_direct_mode() == WifiDirectMode::LanOnly)
        {
            return false;
        }
        let Some(action) =
            self.preferred_client_join_action_for_role(role_pair_type, p2p_required_on_lan)
        else {
            return false;
        };
        self.service_action_allowed_for_wire(service, peer_on_lan, action, p2p_required_on_lan)
    }

    /// 返回命中的兼容性规则覆盖的虚拟接口就绪超时预算；无覆盖时返回 `None`。
    pub fn effective_readiness_timeout(&self) -> Option<Duration> {
        let caps = self.effective_concurrency_capabilities();
        self.compatibility_policy_for(&caps).readiness_timeout
    }

    /// 为本地 Autonomous GO 建组规划优先同信道（SCC）的期望频率。
    pub fn plan_go_channel(
        &self,
        peer_freq_mhz: Option<u32>,
    ) -> Result<WifiChannelPlan, ChannelPlanRejectReason> {
        let caps = self.effective_concurrency_capabilities();
        let compat = self.compatibility_policy_for(&caps);
        let primary_freq = self
            .driver
            .snapshot_primary_network()
            .and_then(|snap| snap.frequency_mhz)
            .or_else(|| {
                let f = self.local_wifi_info().frequency_mhz;
                (f >= 2400).then_some(f)
            });
        plan_concurrent_channel(primary_freq, peer_freq_mhz, &caps, &compat)
    }

    /// 建组完成后回填系统实测 GO 频率、更新诊断快照并按需通知速率协调器（MCC 降速保护）。
    pub fn finalize_go_channel(&self, plan: &mut WifiChannelPlan, actual_freq_mhz: Option<u32>) {
        let caps = self.effective_concurrency_capabilities();
        finalize_observed_go_channel(plan, actual_freq_mhz, &caps);
        self.rate_coordinator
            .set_mcc_time_sliced(plan.concurrency == ChannelConcurrency::TimeSlicedMultiChannel);
        *self.last_channel_plan.lock() = Some(plan.clone());
    }

    /// 返回最近一次并发建组的信道规划与实测快照。
    pub fn last_channel_plan(&self) -> Option<WifiChannelPlan> {
        self.last_channel_plan.lock().clone()
    }

    /// 采集建组前主网络基线快照并构造主网络保护守卫。
    pub fn begin_network_protection(&self) -> NetworkProtectionGuard {
        let baseline = self.driver.snapshot_primary_network();
        NetworkProtectionGuard::new(baseline)
    }

    /// 按具体 P2P 动作构造主网络保护守卫：
    /// - 无损并发动作（`HostAutonomousGo` / `JoinConcurrentGc`）采集当前主网基线快照，全程监控断网与路由抢占；
    /// - 经用户显式授权的物理切网动作（`JoinLegacySwitchSta`）不设原网保持基线（避免将合法切入手机 GO 误判为意外断网），
    ///   但仍监控 `LanOnly` 许可撤销与空口拥塞降速。
    pub fn begin_network_protection_for(&self, action: P2pAction) -> NetworkProtectionGuard {
        match action {
            P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc => {
                self.begin_network_protection()
            }
            P2pAction::JoinLegacySwitchSta => NetworkProtectionGuard::new(None),
        }
    }

    /// 为单次活跃 P2P 建组/升级/数据会话派生独立子 `StopToken` 并纳入活跃表；
    /// 若当前宿主模式已处于 `LanOnly`，立即标记该子令牌停止。
    pub fn register_active_p2p_session(&self, parent: &StopToken) -> StopToken {
        let child = parent.child();
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.wifi_direct_mode() == WifiDirectMode::LanOnly)
        {
            child.signal_stop();
            return child;
        }
        self.active_session_stops.with(|list| {
            list.retain(|token| !token.is_stopped());
            list.push(child.clone());
        });
        child
    }

    /// 立即撤销本实例登记的全部活跃 P2P 会话子令牌（例如用户中途切换至 `LanOnly` 或关闭跨设备流转），
    /// 不影响宿主主引擎的局域网/蓝牙运行代次。
    pub fn revoke_active_p2p_sessions(&self) {
        let tokens = self.active_session_stops.with(std::mem::take);
        for token in tokens {
            token.signal_stop();
        }
    }

    /// 为长生命周期出站 `P2pDataChannel` 启动轻量后台主网巡检看门狗。
    pub(crate) fn spawn_protection_watchdog(
        &self,
        guard: NetworkProtectionGuard,
        action: P2pAction,
        session_stop: StopToken,
        interval: Duration,
    ) -> P2pProtectionWatchdog {
        P2pProtectionWatchdog::spawn(
            Arc::clone(&self.driver),
            self.host.clone(),
            Arc::clone(&self.history),
            Arc::clone(&self.primary_interruptions),
            Arc::clone(&self.rate_coordinator),
            guard,
            action,
            session_stop,
            interval,
        )
    }

    /// 在并发直连运行期复核当前主网络快照，联动速率退让与许可撤销检查。
    pub fn poll_network_protection(
        &self,
        guard: &mut NetworkProtectionGuard,
    ) -> ProtectionVerdict {
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.wifi_direct_mode() == WifiDirectMode::LanOnly)
        {
            guard.revoke_permission();
        }
        let current = self.driver.snapshot_primary_network();
        let verdict = guard.evaluate(current.as_ref(), Instant::now());
        if let ProtectionVerdict::ThrottleTransfer { factor_pct } = verdict {
            self.rate_coordinator
                .notify_primary_quality_degraded(factor_pct);
        }
        verdict
    }

    /// 返回本实例累计观测到的主网络意外中断次数。
    pub fn primary_interruption_count(&self) -> u64 {
        self.primary_interruptions.load(Ordering::Relaxed)
    }

    /// 记录已认证对端完成并发直连业务且主网零中断，晋升为 `Verified` 并通知宿主持久化。
    pub fn record_concurrent_session_verified(&self, action: P2pAction) {
        let caps = self.driver.concurrency_capabilities();
        if caps.adapter_fingerprint.is_empty() {
            return;
        }
        let band = self.current_band();
        let now_ms = Self::current_unix_ms();
        let records = {
            let mut store = self.history.lock();
            store.record_verified(&caps, action, band, now_ms);
            store.records()
        };
        if let Some(host) = &self.host {
            host.save_wifi_compatibility_records(&records);
        }
    }

    /// 记录无手机参与的本地虚拟 GO 自检通过（仅记为 `LocalGoVerified`，不直接晋升 `Verified`）。
    pub fn record_local_go_self_test_verified(&self) {
        let caps = self.driver.concurrency_capabilities();
        if caps.adapter_fingerprint.is_empty() {
            return;
        }
        let band = self.current_band();
        let now_ms = Self::current_unix_ms();
        let records = {
            let mut store = self.history.lock();
            store.record_local_go_self_test_verified(&caps, band, now_ms);
            store.records()
        };
        if let Some(host) = &self.host {
            host.save_wifi_compatibility_records(&records);
        }
    }

    /// 记录并发直连触发主网异常并进入 `Unstable` 短期熔断，同时通知宿主持久化。
    pub fn record_concurrent_session_unstable(&self, action: P2pAction, anomaly: NetworkAnomaly) {
        record_unstable_inner(
            self.driver.as_ref(),
            self.host.as_deref(),
            &self.history,
            &self.primary_interruptions,
            action,
            anomaly,
        );
    }

    /// 返回共享的闭环速率与投屏优先调度器句柄。
    pub fn rate_coordinator(&self) -> &Arc<TransferRateCoordinator> {
        &self.rate_coordinator
    }

    /// 为已认证对端取得物理直连共享引用计数租约（防止互传结束误断同对端正在进行的投屏）。
    pub fn acquire_peer_link_lease(
        &self,
        peer: ShortDeviceId,
        endpoint: SocketAddr,
    ) -> SharedPeerLinkGuard {
        self.shared_peer_leases.with(|map| {
            map.entry(peer)
                .and_modify(|(addr, count)| {
                    *addr = endpoint;
                    *count = count.saturating_add(1);
                })
                .or_insert((endpoint, 1));
        });
        SharedPeerLinkGuard::new(peer, Arc::clone(&self.shared_peer_leases))
    }

    /// 查询指定已认证对端当前活跃的共享物理直连端点。
    pub fn active_shared_peer_endpoint(&self, peer: &ShortDeviceId) -> Option<SocketAddr> {
        self.shared_peer_leases.with(|map| {
            map.get(peer)
                .filter(|(_, count)| *count > 0)
                .map(|(addr, _)| *addr)
        })
    }

    /// 判断给定对端或端点当前是否仍存在活跃的共享物理直连租约。
    pub fn has_shared_peer_lease(
        &self,
        peer: Option<&PeerIdentity>,
        endpoint: SocketAddr,
    ) -> bool {
        self.has_other_shared_peer_lease(peer, endpoint, 0)
    }

    /// 判断除本会话自身持有的 `excluded_own_leases` 个租约外，是否仍有其他业务共享该物理直连。
    pub fn has_other_shared_peer_lease(
        &self,
        peer: Option<&PeerIdentity>,
        endpoint: SocketAddr,
        excluded_own_leases: usize,
    ) -> bool {
        self.shared_peer_leases.with(|map| {
            if let Some(identity) = peer {
                if map
                    .get(&identity.short_id)
                    .is_some_and(|(_, count)| *count > excluded_own_leases)
                {
                    return true;
                }
            }
            let total_ip_leases: usize = map
                .values()
                .filter(|(addr, _)| addr.ip() == endpoint.ip())
                .map(|(_, count)| *count)
                .sum();
            total_ip_leases > excluded_own_leases
        })
    }

    pub fn p2p_preference(&self) -> P2pPreference {
        if self.host.as_ref().is_some_and(|host| host.wlan_only_identity()) {
            P2pPreference::Never
        } else {
            self.preference
        }
    }

    pub fn p2p_supported(&self) -> bool {
        let caps = self.driver.capabilities();
        caps.join_legacy_ap || caps.host_autonomous_go
            || self.driver.concurrency_capabilities().sta_gc.is_usable_for_concurrent()
    }

    /// 平台是否支持在独立虚拟网卡上建立不切主网的 Autonomous GO。
    pub fn autonomous_go_supported(&self) -> bool {
        self.driver.capabilities().host_autonomous_go
    }

    /// 当前驱动执行 P2P 升级是否会中断主 Wi-Fi 连接。
    pub fn switches_primary_wifi(&self) -> bool {
        self.driver.switches_primary_wifi()
    }

    pub fn driver(&self) -> &dyn WifiP2pDriver {
        self.driver.as_ref()
    }

    /// 直连协商和自检需要的网卡信息，可能触发位置权限。周期采样使用 [`Self::wifi_diagnostics`]。
    pub fn local_wifi_info(&self) -> WifiInterfaceInfo {
        self.driver.local_wifi_info().unwrap_or_default()
    }

    /// 返回本机驱动明确支持的客户端角色，顺序保持协议优先级的稳定顺序。
    pub fn supported_client_role_pair_types(&self) -> Vec<i32> {
        [ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP]
            .into_iter()
            .filter(|role| self.driver.supports_role_pair_type(*role))
            .collect()
    }

    /// 返回手机查询与本机能力的角色交集，并按角色类型去重保留最高优先级。
    fn client_role_pair_intersection(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    ) -> Vec<(i32, u32)> {
        client_role_pair_intersection(query, &self.supported_client_role_pair_types())
    }

    /// 从角色交集中移除当前线路无法执行的角色，保证应答声明与实际入组动作一致。
    fn client_role_pair_intersection_for_wire(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        p2p_required_on_lan: bool,
    ) -> Vec<(i32, u32)> {
        self.client_role_pair_intersection(query)
            .into_iter()
            .filter(|(role_pair_type, _)| {
                self.preferred_client_join_action_for_role(*role_pair_type, p2p_required_on_lan)
                    .is_some_and(|action| {
                        self.effective_wifi_direct_mode()
                            .permits_action(self.switches_primary_wifi_for(action))
                    })
            })
            .collect()
    }

    /// 判断本机是否至少有一个可回发给对端的客户端角色。
    pub fn client_role_pair_available(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    ) -> bool {
        !self.client_role_pair_intersection(query).is_empty()
    }

    /// 从本机回发的客户端 `ServerQuery` 中提取已经协商出的角色集合。
    pub fn client_role_pair_types_in_reply(
        reply: &crate::wire::netbus_frame::LogiConnUpgradeFrame,
    ) -> Vec<i32> {
        let Some(query) = reply.server_query.as_ref() else {
            return Vec::new();
        };
        let Some(role_pair) = query.p2p_role_pair.as_ref() else {
            return query.can_be_client_enabled().then_some(ROLE_PAIR_GC_GO).into_iter().collect();
        };
        role_pair
            .role_pairs
            .iter()
            .filter(|role| {
                role.can_be_client
                    && matches!(
                        role.role_pair_type,
                        ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP
                    )
            })
            .map(|role| role.role_pair_type)
            .fold(Vec::new(), |mut roles, role| {
                if !roles.contains(&role) {
                    roles.push(role);
                }
                roles
            })
    }

    /// 校验 `ServerAvailable` 携带的角色，并返回最终选择的角色类型。
    /// 未携带角色组合时只兼容旧版默认的 GC:GO 角色。
    pub fn selected_server_role_pair_type(
        available: &crate::wire::netbus_frame::LogiConnServerAvailableFrame,
    ) -> anyhow::Result<i32> {
        let role = match available.p2p_role_pair.as_ref() {
            None => ROLE_PAIR_GC_GO,
            Some(pair) => pair
                .role_pair_info
                .as_ref()
                .map(|role| role.role_pair_type)
                .ok_or_else(|| anyhow::anyhow!("P2P ServerAvailable 缺少角色组合信息"))?,
        };
        anyhow::ensure!(
            matches!(role, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP),
            "P2P ServerAvailable 携带未知角色"
        );
        Ok(role)
    }

    /// 提取 `ServerAvailable` 中的入组配置与已协商角色；兼容仅在外层 `kcp_config` 填写端点的服务端帧。
    pub fn extract_server_offer(
        available: &crate::wire::netbus_frame::LogiConnServerAvailableFrame,
    ) -> anyhow::Result<(crate::wire::netbus_frame::WifiP2pConfig, i32)> {
        let role_pair_type = Self::selected_server_role_pair_type(available)?;
        let server_config = available
            .server_config
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("缺少 P2P 服务端网络配置"))?;
        let mut config = server_config
            .wifi_p2p_config
            .clone()
            .ok_or_else(|| anyhow::anyhow!("缺少 Wi-Fi Direct 入组配置"))?;
        if config.kcp_server.is_none() {
            config.kcp_server = server_config.kcp_config.clone();
        }
        Ok((config, role_pair_type))
    }

    /// 判断本机建立 Autonomous GO 时，手机是否声明了兼容的客户端角色。
    /// 旧设备未携带角色组合时按协议兼容默认的 role 1，显式携带空组合则拒绝。
    pub fn local_go_role_pair_available(
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    ) -> bool {
        let Some(pair) = query.and_then(|query| query.p2p_role_pair.as_ref()) else {
            return true;
        };
        pair.role_pairs
            .iter()
            .any(|role| role.role_pair_type == ROLE_PAIR_GC_GO && role.can_be_client)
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
        let changed = self
            .last_advertised
            .with(|last| last.replace(advertised) != Some(advertised));
        if changed {
            debug!(
                advertised,
                preference = ?self.p2p_preference(),
                peer_on_lan = ?peer_on_lan,
                lan_peer = self.lan_peer_visible(),
                lan_wifi = ?self.driver.passive_wifi_info().unwrap_or_default().state,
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
        *self.observed_lan.lock() = Some(Instant::now());
    }

    /// 最近 2 分钟内是否确认过某台小米设备与本机在同一局域网。
    ///
    /// 实例启动的 30 秒宽限只影响诊断；设备级能力仍由接入后端决定。
    pub fn lan_peer_visible(&self) -> bool {
        let last = *self.observed_lan.lock();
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

fn client_role_pair_intersection(
    query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    supported: &[i32],
) -> Vec<(i32, u32)> {
    let Some(peer) = query.and_then(|query| query.p2p_role_pair.as_ref()) else {
        return supported
            .iter()
            .copied()
            .find(|role| *role == ROLE_PAIR_GC_GO)
            .map(|role| (role, 0))
            .into_iter()
            .collect();
    };
    let mut roles: Vec<(i32, u32)> = Vec::new();
    for role in &peer.role_pairs {
        if !role.can_be_server || !supported.contains(&role.role_pair_type) {
            continue;
        }
        if let Some((_, priority)) = roles
            .iter_mut()
            .find(|(role_type, _)| *role_type == role.role_pair_type)
        {
            *priority = (*priority).max(role.priority);
        } else {
            roles.push((role.role_pair_type, role.priority));
        }
    }
    roles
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

/// 该地址是否属于 RFC 6598 运营商级 NAT 共享内网段（`100.64.0.0/10`）。
pub fn is_rfc6598_cgnat(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

/// 该 IPv4 地址是否为可用于局域网互联的单播地址：排除未指定、回环、链路本地（`169.254.0.0/16`）、
/// 组播、广播以及手机 Wi-Fi Direct GO 固定临时网段（`192.168.49.0/24`）。
pub fn is_usable_lan_unicast_ipv4(ip: std::net::Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !is_wifi_p2p_go_ip(std::net::IpAddr::V4(ip))
}

/// 无本机网卡快照时的局域网 IPv4 候选判定：排除保留/P2P GO 网段后接纳 RFC 1918 私网与 RFC 6598 CGNAT。
pub fn ipv4_is_lan_candidate(ip: std::net::Ipv4Addr) -> bool {
    is_usable_lan_unicast_ipv4(ip) && (ip.is_private() || is_rfc6598_cgnat(ip))
}

/// 该地址是否构成“对端已在局域网内”的证据：接纳 RFC 1918 与 RFC 6598（`100.64.0.0/10`），
/// 排除 P2P 直连网段 `192.168.49.0/24`、链路本地及非 IPv4 地址。
pub fn addr_is_lan(addr: std::net::SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => ipv4_is_lan_candidate(ip),
        std::net::IpAddr::V6(_) => false,
    }
}

/// 结合本机网卡快照判定端点是否处于局域网内：
/// 1. 排除未指定、回环、链路本地、组播、广播及 `192.168.49.0/24` P2P GO 临时网段；
/// 2. 命中本机任一活动非点对点物理网卡的同二层子网（支持校园网/企业网公网 IPv4 同子网直连），
///    或属于 RFC 1918 / RFC 6598 内网段（兼容有线/无线跨 VLAN 三层内网直通）。
pub fn endpoint_on_local_lan(
    endpoint: std::net::SocketAddr,
    interfaces: &[crate::host_api::LocalInterfaceInfo],
) -> bool {
    let std::net::IpAddr::V4(ip) = endpoint.ip() else {
        return false;
    };
    if !is_usable_lan_unicast_ipv4(ip) {
        return false;
    }
    let on_same_subnet = interfaces.iter().any(|iface| {
        let mask = u32::from(iface.netmask);
        iface.running
            && !iface.point_to_point
            && mask != 0
            && mask.leading_ones() == mask.count_ones()
            && !is_wifi_p2p_go_ip(std::net::IpAddr::V4(iface.address))
            && (u32::from(iface.address) & mask) == (u32::from(ip) & mask)
    });
    on_same_subnet || ipv4_is_lan_candidate(ip)
}

/// 用当前 KCP 会话的对端地址判断对端是否已在局域网内（无网卡快照回退入口）。
pub fn session_peer_on_lan(session: &crate::wire::kcp::XiaomiKcpSession) -> bool {
    session.peer_addr().ok().is_some_and(addr_is_lan)
}

/// 结合本机网卡快照判断当前 KCP 会话对端是否处于本机局域网内。
pub fn session_peer_on_local_lan(
    session: &crate::wire::kcp::XiaomiKcpSession,
    interfaces: &[crate::host_api::LocalInterfaceInfo],
) -> bool {
    session
        .peer_addr()
        .ok()
        .is_some_and(|addr| endpoint_on_local_lan(addr, interfaces))
}

/// 应答手机的 `ServerQuery`。平台能加入 Wi-Fi Direct 时返回带客户端能力的应答；
/// 不能加入时返回 `None`，调用方必须拒绝或丢弃当前 P2P 路由，不能发送普通成功应答。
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
    /// 由于返回帧恒声明 `can_be_client = true`，因此同步要求当前硬件与直连模式允许客户端入组。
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
        let client_join_permitted = !self
            .client_role_pair_intersection_for_wire(query, requires_p2p_on_lan)
            .is_empty();
        if self.p2p_upgrade_allowed_for_service(requires_p2p_on_lan, peer_on_lan)
            && client_join_permitted
        {
            let reply = self.build_p2p_upgrade_reply_for_query_for_wire(
                query,
                local_ip,
                requires_p2p_on_lan,
            );
            (!Self::client_role_pair_types_in_reply(&reply).is_empty()).then_some(reply)
        } else {
            info!(
                requires_p2p_on_lan,
                peer_on_lan,
                client_join_permitted,
                supported = self.p2p_supported(),
                preference = ?self.p2p_preference(),
                "Wi-Fi Direct 客户端入组升级未获准，后续线路由对端重新协商"
            );
            None
        }
    }

    /// 按具体业务服务名应答对端 `ServerQuery`：同时校验服务升级策略与 `allow_client_join_for_service`，
    /// 严禁在仅允许本地 GO 建组或禁止切网客户端入组时向手机回发 `can_be_client = true`。
    pub fn p2p_query_response_for_named_service(
        &self,
        service: &str,
        requires_p2p_on_lan: bool,
        needed: bool,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        local_ip: &str,
        peer_on_lan: bool,
    ) -> Option<crate::wire::netbus_frame::LogiConnUpgradeFrame> {
        if !needed
            || !self.service_upgrade_allowed_for_wire(service, peer_on_lan, requires_p2p_on_lan)
            || !self.allow_client_join_for_service_for_wire(
                service,
                peer_on_lan,
                requires_p2p_on_lan,
            )
        {
            return None;
        }
        // 本次直连已通过具名服务和动作授权，不能再按无服务名的全局偏好拒绝客户端角色。
        if !self.outbound.is_explicit()
            && !self.p2p_upgrade_allowed_for_service(requires_p2p_on_lan, peer_on_lan)
        {
            return None;
        }
        let reply = self.build_p2p_upgrade_reply_for_service(
            service,
            requires_p2p_on_lan,
            query,
            local_ip,
            peer_on_lan,
        );
        (!Self::client_role_pair_types_in_reply(&reply).is_empty()).then_some(reply)
    }

    /// 为手机发起的 `WIFI_P2P (32)` 连接生成 `ServerQuery` 应答（`frame_type = 2`）。
    /// 仅声明客户端能力，让手机的 `MediumUpgradeData::SelectServer` 选择手机作为
    /// Wi-Fi Direct GO；随后手机通过 `ServerAvailable` 下发入组配置。
    pub fn build_p2p_upgrade_reply_for_query(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        _local_ip: &str,
    ) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        self.build_p2p_upgrade_reply_for_query_for_wire(query, _local_ip, false)
    }

    /// 按线路策略生成客户端应答，只声明最终能够执行的角色组合。
    pub fn build_p2p_upgrade_reply_for_query_for_wire(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        _local_ip: &str,
        p2p_required_on_lan: bool,
    ) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        let info = self.local_wifi_info();
        p2p_client_upgrade_reply_with_roles(
            query,
            _local_ip,
            &info.mac_addr,
            info.frequency_mhz,
            self.wifi_capabilities(Some(false)),
            &self.client_role_pair_intersection_for_wire(query, p2p_required_on_lan),
        )
    }

    /// 按具名线路和网络影响过滤客户端角色，避免普通互传在同网时误声明 role 4。
    pub fn build_p2p_upgrade_reply_for_service(
        &self,
        service: &str,
        p2p_required_on_lan: bool,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        _local_ip: &str,
        peer_on_lan: bool,
    ) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        let roles = self
            .client_role_pair_intersection(query)
            .into_iter()
            .filter(|(role_pair_type, _)| {
                self.preferred_client_join_action_for_role(*role_pair_type, p2p_required_on_lan)
                    .is_some_and(|action| {
                        self.service_action_allowed_for_wire(
                            service,
                            peer_on_lan,
                            action,
                            p2p_required_on_lan,
                        )
                    })
            })
            .collect::<Vec<_>>();
        let info = self.local_wifi_info();
        p2p_client_upgrade_reply_with_roles(
            query,
            _local_ip,
            &info.mac_addr,
            info.frequency_mhz,
            self.wifi_capabilities(Some(false)),
            &roles,
        )
    }
}

fn p2p_client_upgrade_reply_with_roles(
    query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    _local_ip: &str,
    wifi_mac: &str,
    local_freq: u32,
    local_capabilities: u32,
    role_pairs: &[(i32, u32)],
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
    // 角色只由手机查询与本机驱动能力的交集产生，不按 IP 或服务名猜测角色。
    let p2p_role_pair = query.and_then(|q| q.p2p_role_pair.as_ref()).map(|_| {
        LogiConnQueryP2pRolePairFrame {
            medium_type: 32,
            sub_medium_type: 32,
            role_pairs: role_pairs
                .iter()
                .map(|(role_pair_type, priority)| LogiConnP2pRolePairInfo {
                    role_pair_type: *role_pair_type,
                    priority: *priority,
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
    let can_be_client = !role_pairs.is_empty();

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
            can_be_server: false,
            can_be_client: Some(can_be_client),
            role_select_type,
            p2p_role_pair,
        }),
        client_introduction: None,
        client_introduction_ack: None,
    }
}

/// 驱动可以提供信道号或 MHz 中心频率。线路仅填 2.4/5 GHz 信道号，未知时不猜测频段。
fn hosted_channel(value: u32) -> (u32, u32) {
    match value {
        1..=14 => (value, 1),
        32..=177 => (value, 2),
        2412..=2472 if (value - 2407) % 5 == 0 => ((value - 2407) / 5, 1),
        2484 => (14, 1),
        5160..=5885 if value % 5 == 0 => ((value - 5000) / 5, 2),
        _ => (0, 0),
    }
}

impl P2pPolicy {
    /// 为已建立本地 Autonomous GO 的场景构造 `ServerAvailable` 升级帧（`frame_type = 1`）。
    ///
    /// 按线协议不变量保留对端 `role_select_type`（不擅自将 `0` 改为 `1`），仅在对方查询携带
    /// `p2p_role_pair` 时匹配 `role_pair_type == 1 && can_be_client` 角色对并回传。
    pub fn build_p2p_server_available_frame(
        &self,
        query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        hosted: &P2pHostedGroup,
        kcp_port: u16,
        local_device_type: u32,
    ) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        use crate::wire::netbus_frame::{
            ConnectMediumServerConfig, KcpConfig, LogiConnAvailableP2pRolePairFrame,
            LogiConnP2pRolePairInfo, LogiConnServerAvailableFrame, LogiConnUpgradeFrame,
            WifiCapabilites, WifiP2pConfig,
        };
        let role_select_type = query.map_or(0, |q| q.role_select_type);
        let p2p_role_pair = query
            .and_then(|q| q.p2p_role_pair.as_ref())
            .and_then(|peer| {
                peer.role_pairs
                    .iter()
                    .filter(|role| role.role_pair_type == 1 && role.can_be_client)
                    .max_by_key(|role| role.priority)
            })
            .map(|role| LogiConnAvailableP2pRolePairFrame {
                medium_type: P2P_MEDIUM_TYPE,
                sub_medium_type: P2P_MEDIUM_TYPE,
                role_pair_info: Some(LogiConnP2pRolePairInfo {
                    role_pair_type: 1,
                    priority: role.priority,
                    can_be_client: false,
                    can_be_server: true,
                    client_network_card_type: 0,
                    client_link_trans_mode: 1,
                    server_network_card_type: 0,
                    server_link_trans_mode: 1,
                }),
            });
        let ip_addr = hosted.local_addr.to_string();
        let port = u32::from(kcp_port);
        let (channel, band_type) = hosted_channel(hosted.channel_or_freq);
        LogiConnUpgradeFrame {
            frame_type: 1,
            server_available: Some(LogiConnServerAvailableFrame {
                server_config: Some(ConnectMediumServerConfig {
                    medium_type: P2P_MEDIUM_TYPE,
                    kcp_config: Some(KcpConfig {
                        ip_addr: ip_addr.clone(),
                        port,
                    }),
                    wifi_p2p_config: Some(WifiP2pConfig {
                        ssid: hosted.ssid.clone(),
                        pwd: hosted.passphrase.clone(),
                        auth_type: 2,
                        band_type,
                        device_type: local_device_type,
                        channel,
                        wifi_capabilities: Some(WifiCapabilites {
                            value: self.wifi_capabilities(Some(false)),
                        }),
                        kcp_server: Some(KcpConfig {
                            ip_addr: ip_addr.clone(),
                            port,
                        }),
                        local_ip: ip_addr,
                        mac_addr: hosted.mac_addr.clone(),
                    }),
                }),
                can_be_server: true,
                private_data: Vec::new(),
                role_select_type,
                p2p_role_pair,
            }),
            server_query: None,
            client_introduction: None,
            client_introduction_ack: None,
        }
    }

    /// 经由单源策略引擎 `strategy::select_outbound_paths` 计算指定服务的出站有序候选路径。
    pub fn select_outbound_paths_for_service(
        &self,
        service: &str,
        has_authenticated_link: bool,
        peer_on_lan: bool,
        lan_allowed_by_protocol: bool,
        ble_supported_by_service: bool,
        personal_hotspot_explicitly_requested: bool,
    ) -> Vec<super::ConnectionPath> {
        let explicit = self.outbound.is_explicit();
        if explicit && !self.service_upgrade_allowed(service, peer_on_lan) {
            return Vec::new();
        }
        let mut caps = self.effective_concurrency_capabilities();
        let compat = self.compatibility_policy_for(&caps);
        let p2p_pref_allows = self.p2p_preference() != P2pPreference::Never;
        if !p2p_pref_allows || !self.allow_host_autonomous_go(service, peer_on_lan) {
            caps.sta_go = CapabilityState::Unsupported;
        }
        let gc_allowed = p2p_pref_allows
            && caps.sta_gc.is_usable_for_concurrent()
            && self.service_action_allowed(service, peer_on_lan, P2pAction::JoinConcurrentGc);
        if !gc_allowed {
            caps.sta_gc = CapabilityState::Unsupported;
        }
        let idle_wifi_non_disruptive_join =
            !self.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta);
        let legacy_switch_available = p2p_pref_allows
            && self.driver.capabilities().join_legacy_ap
            && self.service_action_allowed(service, peer_on_lan, P2pAction::JoinLegacySwitchSta);
        let ctx = super::OutboundRouteContext {
            mode: if explicit { WifiDirectMode::AllowSwitch } else { self.effective_wifi_direct_mode() },
            advanced: self.effective_network_advanced_settings(),
            has_authenticated_link: !explicit && has_authenticated_link,
            peer_on_lan,
            lan_allowed_by_protocol: !explicit && lan_allowed_by_protocol,
            ble_supported_by_service: !explicit && ble_supported_by_service,
            capabilities: caps,
            compatibility: compat,
            legacy_switch_available,
            idle_wifi_non_disruptive_join,
            personal_hotspot_explicitly_requested: !explicit && personal_hotspot_explicitly_requested,
        };
        super::select_outbound_paths(&ctx)
    }

    /// 经由单源策略引擎 `strategy::decide_inbound_protocol_strategy_with_idle_wifi` 执行入站升级裁决。
    pub fn decide_inbound_strategy_for_service(
        &self,
        local_device_type: u32,
        wire_service: &str,
        canonical_service: &str,
        peer_on_lan: bool,
        p2p_required_on_lan: bool,
    ) -> super::InboundProtocolVerdict {
        let mode = self.effective_wifi_direct_mode();
        let mut advanced = self.effective_network_advanced_settings();
        if self.p2p_preference() == P2pPreference::Always {
            advanced.prefer_lan_when_concurrent = false;
        }
        let can_host_concurrent_go = self.allow_host_autonomous_go_for_wire(
            canonical_service,
            peer_on_lan,
            p2p_required_on_lan,
        );
        let can_join_concurrent_gc = self.p2p_preference() != P2pPreference::Never
            && self
                .effective_concurrency_capabilities()
                .sta_gc
                .is_usable_for_concurrent()
            && self.service_action_allowed_for_wire(
                canonical_service,
                peer_on_lan,
                P2pAction::JoinConcurrentGc,
                p2p_required_on_lan,
            );
        let can_legacy_client_join = self.p2p_preference() != P2pPreference::Never
            && self.driver.capabilities().join_legacy_ap
            && self.service_action_allowed_for_wire(
                canonical_service,
                peer_on_lan,
                P2pAction::JoinLegacySwitchSta,
                p2p_required_on_lan,
            );
        let idle_wifi_non_disruptive =
            !self.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta);
        let strategy_service = if wire_service.trim().is_empty() {
            canonical_service
        } else {
            wire_service
        };
        super::decide_inbound_protocol_strategy_with_idle_wifi(
            local_device_type,
            strategy_service,
            peer_on_lan,
            mode,
            advanced,
            can_host_concurrent_go,
            can_join_concurrent_gc,
            can_legacy_client_join,
            idle_wifi_non_disruptive,
        )
    }

    /// 根据单源策略引擎与动作级授权计算本机出站协商允许声明的 `(can_be_client, can_be_server)` 角色。
    ///
    /// 自动模式下本机可无损建组而客户端需要切网时，首轮仅声明服务端。
    /// 用户单独选择直连时可同时声明客户端，兼容只能由手机建组的对端。
    pub fn allowed_outbound_p2p_roles(&self, service: &str, peer_on_lan: bool) -> (bool, bool) {
        let peer_on_lan = peer_on_lan || self.has_lan_alternative();
        if !self.p2p_upgrade_allowed_for_service(self.requires_p2p_data(), peer_on_lan) {
            return (false, false);
        }
        let paths = self.select_outbound_paths_for_service(
            service,
            false,
            peer_on_lan,
            false,
            false,
            false,
        );
        let can_host_go = paths.contains(&super::ConnectionPath::ConcurrentStaGoScc)
            && self.allow_host_autonomous_go(service, peer_on_lan);
        let has_concurrent_gc = paths.contains(&super::ConnectionPath::ConcurrentStaGc);
        let has_legacy_client = paths.contains(&super::ConnectionPath::LegacySwitchToPhoneGo);
        let can_join_client = (has_concurrent_gc || has_legacy_client)
            && self.allow_client_join_for_service(service, peer_on_lan);

        if can_host_go && !can_join_client {
            return (false, true);
        }
        if can_host_go
            && !self.outbound.is_explicit()
            && !has_concurrent_gc
            && self.switches_primary_wifi_for(P2pAction::JoinLegacySwitchSta)
        {
            return (false, true);
        }
        (can_join_client, can_host_go)
    }

    /// 按指定服务实际获准的 P2P 角色构造 `ServerQuery` 升级帧；若客户端与服务端角色均未获准返回 `None`。
    pub fn build_p2p_upgrade_query_frame_for_service(
        &self,
        service: &str,
        peer_on_lan: bool,
    ) -> Option<crate::wire::netbus_frame::LogiConnUpgradeFrame> {
        let (can_be_client, can_be_server) = self.allowed_outbound_p2p_roles(service, peer_on_lan);
        if !can_be_client && !can_be_server {
            return None;
        }
        Some(self.build_p2p_upgrade_query_frame_with_roles(can_be_client, can_be_server))
    }

    pub fn build_p2p_upgrade_query_frame(&self) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
        self.build_p2p_upgrade_query_frame_with_roles(true, false)
    }

    fn build_p2p_upgrade_query_frame_with_roles(
        &self,
        can_be_client: bool,
        can_be_server: bool,
    ) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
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
                can_be_server,
                can_be_client: Some(can_be_client),
                role_select_type: 1,
                p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                    medium_type: 32,
                    sub_medium_type: 32,
                    role_pairs: [
                        (ROLE_PAIR_GC_GO, can_be_client, can_be_server),
                        (ROLE_PAIR_STA_SOFT_AP, can_be_client, false),
                    ]
                    .into_iter()
                    .filter(|(role, client, server)| {
                        (*client || *server) && self.driver.supports_role_pair_type(*role)
                    })
                    .map(|(role_pair_type, can_be_client, can_be_server)| LogiConnP2pRolePairInfo {
                        role_pair_type,
                        priority: 100,
                        can_be_client,
                        can_be_server,
                        client_network_card_type: 0,
                        client_link_trans_mode: 1,
                        server_network_card_type: 0,
                        server_link_trans_mode: 1,
                    })
                    .collect(),
                }),
            }),
            client_introduction: None,
            client_introduction_ack: None,
        }
    }
}

#[cfg(test)]
fn p2p_client_upgrade_reply(
    query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
    local_ip: &str,
    wifi_mac: &str,
    local_freq: u32,
    local_capabilities: u32,
) -> crate::wire::netbus_frame::LogiConnUpgradeFrame {
    p2p_client_upgrade_reply_with_roles(
        query,
        local_ip,
        wifi_mac,
        local_freq,
        local_capabilities,
        &client_role_pair_intersection(
            query,
            &[ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP],
        ),
    )
}

#[cfg(test)]
mod tests;
