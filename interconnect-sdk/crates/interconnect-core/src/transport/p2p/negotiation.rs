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
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, info};

mod outbound;
use outbound::OutboundScope;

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

/// 实例持有的 P2P 能力、协商策略、兼容性历史缓存、速率协调与共享物理租约。
#[derive(Clone)]
pub struct P2pPolicy {
    driver: Arc<dyn WifiP2pDriver>,
    host: Option<Arc<dyn crate::host_api::HostAdapter>>,
    preference: P2pPreference,
    /// 仅出站协商副本持有任务范围，原策略和其他业务不继承本次选择。
    outbound: OutboundScope,
    observed_lan: Arc<Mutex<Option<Instant>>>,
    created: Instant,
    last_advertised: Arc<Mutex<Option<bool>>>,
    active_associations: Arc<AtomicUsize>,
    active_action: Arc<Mutex<Option<P2pAction>>>,
    handshaking: Arc<AtomicUsize>,
    history: Arc<Mutex<CompatibilityHistoryStore>>,
    last_channel_plan: Arc<Mutex<Option<WifiChannelPlan>>>,
    primary_interruptions: Arc<AtomicU64>,
    rate_coordinator: Arc<TransferRateCoordinator>,
    shared_peer_leases: Arc<Mutex<HashMap<ShortDeviceId, (SocketAddr, usize)>>>,
    active_session_stops: Arc<Mutex<Vec<StopToken>>>,
}

/// 绑定在长生命周期出站 `P2pDataChannel` 上的后台主网保护巡检守卫。
///
/// 在大文件持续发送/接收期间定期比对主网络快照并复核 `LanOnly` 许可；
/// 一旦触发 `AbortAndRecover`，立即登记 `Unstable`（若适用）并通过会话子 `StopToken` 中断数据流。
/// `Drop` 时断开通道立即唤醒巡检线程退出，零阻塞等待。
pub(crate) struct P2pProtectionWatchdog {
    shutdown_tx: Option<std::sync::mpsc::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for P2pProtectionWatchdog {
    fn drop(&mut self) {
        drop(self.shutdown_tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn record_unstable_inner(
    driver: &dyn WifiP2pDriver,
    host: Option<&dyn crate::host_api::HostAdapter>,
    history: &Mutex<CompatibilityHistoryStore>,
    primary_interruptions: &AtomicU64,
    action: P2pAction,
    anomaly: NetworkAnomaly,
) {
    let primary_interrupted = matches!(
        anomaly,
        NetworkAnomaly::PrimaryWifiDisconnected
            | NetworkAnomaly::DefaultRouteHijacked
            | NetworkAnomaly::PrimaryIpv4Lost
    );
    if primary_interrupted {
        primary_interruptions.fetch_add(1, Ordering::Relaxed);
    }
    if !anomaly.marks_adapter_unstable() {
        return;
    }
    let caps = driver.concurrency_capabilities();
    if caps.adapter_fingerprint.is_empty() {
        return;
    }
    let band = driver
        .local_wifi_info()
        .and_then(|info| WifiBand::from_frequency_mhz(info.frequency_mhz))
        .or_else(|| {
            driver
                .snapshot_primary_network()
                .and_then(|snap| snap.frequency_mhz)
                .and_then(WifiBand::from_frequency_mhz)
        });
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let records = {
        let mut store = history.lock().unwrap_or_else(|e| e.into_inner());
        store.record_unstable(&caps, action, band, primary_interrupted, now_ms);
        store.records()
    };
    if let Some(host) = host {
        host.save_wifi_compatibility_records(&records);
    }
}

/// 同对端互传与投屏共享物理直连的引用计数租约守卫；全部业务释放后自动回收记录。
pub struct SharedPeerLinkGuard {
    peer: ShortDeviceId,
    leases: Arc<Mutex<HashMap<ShortDeviceId, (SocketAddr, usize)>>>,
}

impl Drop for SharedPeerLinkGuard {
    fn drop(&mut self) {
        let mut map = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, count)) = map.get_mut(&self.peer) {
            if *count <= 1 {
                map.remove(&self.peer);
            } else {
                *count -= 1;
            }
        }
    }
}

/// 标记当前正在执行 P2P 入组或控制/数据端口握手，用于暂缓后台并发 WLAN 抢连。
pub(crate) struct P2pHandshakeGuard(Arc<AtomicUsize>);

impl Drop for P2pHandshakeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 包装原生入组守卫，准确维护本实例当前活跃的临时 P2P 关联计数、动作状态及 MCC 限速复位。
struct TrackedP2pJoinGuard {
    inner: Option<Box<dyn P2pJoinGuard>>,
    active: Arc<AtomicUsize>,
    active_action: Arc<Mutex<Option<P2pAction>>>,
    rate_coordinator: Arc<TransferRateCoordinator>,
}

impl P2pJoinGuard for TrackedP2pJoinGuard {}

impl Drop for TrackedP2pJoinGuard {
    fn drop(&mut self) {
        drop(self.inner.take());
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            *self.active_action.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.rate_coordinator.reset_p2p_session_state();
        }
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
            outbound: OutboundScope::Automatic,
            observed_lan: Arc::new(Mutex::new(None)),
            created: Instant::now(),
            last_advertised: Arc::new(Mutex::new(None)),
            active_associations: Arc::new(AtomicUsize::new(0)),
            active_action: Arc::new(Mutex::new(None)),
            handshaking: Arc::new(AtomicUsize::new(0)),
            history: Arc::new(Mutex::new(CompatibilityHistoryStore::default())),
            last_channel_plan: Arc::new(Mutex::new(None)),
            primary_interruptions: Arc::new(AtomicU64::new(0)),
            rate_coordinator: Arc::new(TransferRateCoordinator::default()),
            shared_peer_leases: Arc::new(Mutex::new(HashMap::new())),
            active_session_stops: Arc::new(Mutex::new(Vec::new())),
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
        *self.active_action.lock().unwrap_or_else(|e| e.into_inner())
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
        *self.active_action.lock().unwrap_or_else(|e| e.into_inner()) = Some(action);
        Box::new(TrackedP2pJoinGuard {
            inner: Some(guard),
            active: Arc::clone(&self.active_associations),
            active_action: Arc::clone(&self.active_action),
            rate_coordinator: Arc::clone(&self.rate_coordinator),
        })
    }

    pub(crate) fn begin_p2p_handshake(&self) -> P2pHandshakeGuard {
        self.handshaking.fetch_add(1, Ordering::AcqRel);
        P2pHandshakeGuard(Arc::clone(&self.handshaking))
    }

    pub fn with_host(mut self, host: Arc<dyn crate::host_api::HostAdapter>) -> Self {
        let records = host.load_wifi_compatibility_records();
        *self.history.lock().unwrap_or_else(|e| e.into_inner()) =
            CompatibilityHistoryStore::new(records);
        self.rate_coordinator
            .set_settings(host.network_advanced_settings());
        self.host = Some(host);
        self
    }

    /// 只检查当前宿主业务策略，平台能力仍由介质协商判定。
    pub fn service_upgrade_allowed(&self, service: &str, peer_on_lan: bool) -> bool {
        if let OutboundScope::Explicit { service: target, identity_revision } = self.outbound {
            return service == target && self.host.as_ref().is_some_and(|host| {
                host.wifi_direct_mode() != WifiDirectMode::LanOnly
                    && host.allow_explicit_direct_send(service, identity_revision)
            });
        }
        self.host
            .as_ref()
            .is_none_or(|host| host.allow_p2p_upgrade(service, peer_on_lan || self.has_lan_alternative()))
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

    pub(super) fn service_action_allowed_with_impact(
        &self,
        service: &str,
        peer_on_lan: bool,
        action: P2pAction,
        switches_primary_wifi: bool,
    ) -> bool {
        if action == P2pAction::JoinConcurrentGc
            && !self.requires_p2p_data()
            && self.driver.concurrent_join_requires_prompt()
        {
            return false;
        }
        if self.outbound.is_explicit() {
            // 仅加入手机临时组可切网。声明为并发的驱动动作仍须保持主网。
            return self.service_upgrade_allowed(service, peer_on_lan) && match action {
                P2pAction::JoinLegacySwitchSta => self.driver.capabilities().join_legacy_ap,
                P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc => !switches_primary_wifi,
            };
        }
        if self.has_lan_alternative() && (switches_primary_wifi || action == P2pAction::JoinLegacySwitchSta) {
            return false;
        }
        match self.host.as_ref() {
            None => true,
            Some(host) => {
                host.wifi_direct_mode().permits_action(switches_primary_wifi)
                    && host.allow_p2p_action_with_impact(
                        service,
                        peer_on_lan || self.has_lan_alternative(),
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
        let switches_primary_wifi = self.switches_primary_wifi_for(action);
        self.service_action_allowed_with_impact(service, peer_on_lan, action, switches_primary_wifi)
    }

    pub(super) fn authorize_action_with_impact(
        &self,
        service: &str,
        action: P2pAction,
        switches_primary_wifi: bool,
        active: &dyn Fn() -> bool,
    ) -> bool {
        if self.outbound.is_explicit() {
            // 选择设备时已确认本次切网，提交前仍需检查撤销和任务存活状态。
            return active() && self.service_action_allowed_with_impact(service, false, action, switches_primary_wifi);
        }
        if self.has_lan_alternative()
            && !self.service_action_allowed_with_impact(service, true, action, switches_primary_wifi)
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
        let raw = self.driver.concurrency_capabilities();
        let band = self.current_band();
        let now_ms = Self::current_unix_ms();
        let mut effective = self
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective_capabilities(&raw, band, now_ms);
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
        self.service_action_allowed(service, peer_on_lan, P2pAction::HostAutonomousGo)
    }

    /// 结合生效并发能力选择当前首选的客户端入组动作（优先独立并发 GC，其次物理切网 STA）。
    pub fn preferred_client_join_action(&self) -> Option<P2pAction> {
        if self
            .effective_concurrency_capabilities()
            .sta_gc
            .is_usable_for_concurrent()
            && (self.requires_p2p_data() || !self.driver.concurrent_join_requires_prompt())
        {
            Some(P2pAction::JoinConcurrentGc)
        } else if !self.has_lan_alternative() && self.driver.capabilities().join_legacy_ap {
            Some(P2pAction::JoinLegacySwitchSta)
        } else {
            None
        }
    }

    /// 判断是否允许向手机回发 `can_be_client = true` 或执行客户端入组；
    /// 用于在回发 `ServerQuery` 应答前封死未授权切网导致的 15 秒协议黑洞。
    pub fn allow_client_join_for_service(&self, service: &str, peer_on_lan: bool) -> bool {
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
        let Some(action) = self.preferred_client_join_action() else {
            return false;
        };
        self.service_action_allowed(service, peer_on_lan, action)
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
        *self
            .last_channel_plan
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(plan.clone());
    }

    /// 返回最近一次并发建组的信道规划与实测快照。
    pub fn last_channel_plan(&self) -> Option<WifiChannelPlan> {
        self.last_channel_plan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
        let mut list = self
            .active_session_stops
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        list.retain(|token| !token.is_stopped());
        list.push(child.clone());
        child
    }

    /// 立即撤销本实例登记的全部活跃 P2P 会话子令牌（例如用户中途切换至 `LanOnly` 或关闭跨设备流转），
    /// 不影响宿主主引擎的局域网/蓝牙运行代次。
    pub fn revoke_active_p2p_sessions(&self) {
        let tokens: Vec<StopToken> = {
            let mut list = self
                .active_session_stops
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *list)
        };
        for token in tokens {
            token.signal_stop();
        }
    }

    /// 为长生命周期出站 `P2pDataChannel` 启动轻量后台主网巡检看门狗。
    pub(crate) fn spawn_protection_watchdog(
        &self,
        mut guard: NetworkProtectionGuard,
        action: P2pAction,
        session_stop: StopToken,
        interval: Duration,
    ) -> P2pProtectionWatchdog {
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
        let driver = Arc::clone(&self.driver);
        let host = self.host.clone();
        let history = Arc::clone(&self.history);
        let primary_interruptions = Arc::clone(&self.primary_interruptions);
        let rate_coordinator = Arc::clone(&self.rate_coordinator);
        let worker = std::thread::Builder::new()
            .name("xiaomi-p2p-watchdog".into())
            .spawn(move || {
                let mut user_switched_logged = false;
                loop {
                    match shutdown_rx.recv_timeout(interval) {
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if session_stop.is_stopped() {
                                break;
                            }
                            if host
                                .as_ref()
                                .is_some_and(|h| h.wifi_direct_mode() == WifiDirectMode::LanOnly)
                            {
                                guard.revoke_permission();
                            }
                            let current = driver.snapshot_primary_network();
                            match guard.evaluate(current.as_ref(), Instant::now()) {
                                ProtectionVerdict::Healthy => {}
                                ProtectionVerdict::ThrottleTransfer { factor_pct } => {
                                    rate_coordinator.notify_primary_quality_degraded(factor_pct);
                                }
                                ProtectionVerdict::RespectUserWifiSwitch { .. } => {
                                    if !user_switched_logged {
                                        user_switched_logged = true;
                                        info!("后台主网巡检观测到用户手动切换 Wi-Fi，尊重用户换网并不抢回旧网");
                                    }
                                }
                                ProtectionVerdict::AbortAndRecover {
                                    anomaly,
                                    mark_unstable,
                                    ..
                                } => {
                                    tracing::warn!(
                                        ?action,
                                        ?anomaly,
                                        mark_unstable,
                                        "后台主网保护巡检触发止损，立即中止活跃 P2P 数据会话"
                                    );
                                    if mark_unstable {
                                        record_unstable_inner(
                                            driver.as_ref(),
                                            host.as_deref(),
                                            &history,
                                            &primary_interruptions,
                                            action,
                                            anomaly,
                                        );
                                    }
                                    session_stop.signal_stop();
                                    break;
                                }
                            }
                        }
                    }
                }
            })
            .ok();
        P2pProtectionWatchdog {
            shutdown_tx: Some(shutdown_tx),
            worker,
        }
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
            let mut store = self.history.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut store = self.history.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut map = self
            .shared_peer_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(peer)
            .and_modify(|(addr, count)| {
                *addr = endpoint;
                *count = count.saturating_add(1);
            })
            .or_insert((endpoint, 1));
        SharedPeerLinkGuard {
            peer,
            leases: Arc::clone(&self.shared_peer_leases),
        }
    }

    /// 查询指定已认证对端当前活跃的共享物理直连端点。
    pub fn active_shared_peer_endpoint(&self, peer: &ShortDeviceId) -> Option<SocketAddr> {
        self.shared_peer_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .filter(|(_, count)| *count > 0)
            .map(|(addr, _)| *addr)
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
        let map = self
            .shared_peer_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
    }

    pub fn p2p_preference(&self) -> P2pPreference {
        self.preference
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
        let client_join_permitted = self
            .preferred_client_join_action()
            .is_some_and(|action| {
                self.effective_wifi_direct_mode()
                    .permits_action(self.switches_primary_wifi_for(action))
            });
        if self.p2p_upgrade_allowed_for_service(requires_p2p_on_lan, peer_on_lan)
            && client_join_permitted
        {
            Some(self.build_p2p_upgrade_reply_for_query(query, local_ip))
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
            || !self.service_upgrade_allowed(service, peer_on_lan)
            || !self.allow_client_join_for_service(service, peer_on_lan)
        {
            return None;
        }
        // 本次直连已通过具名服务和动作授权，不能再按无服务名的全局偏好拒绝客户端角色。
        if self.outbound.is_explicit() {
            return Some(self.build_p2p_upgrade_reply_for_query(query, local_ip));
        }
        self.p2p_query_response_for_service(
            requires_p2p_on_lan,
            true,
            query,
            local_ip,
            peer_on_lan,
        )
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
        let band_type = if hosted.channel_or_freq >= 5000
            || (32..=177).contains(&hosted.channel_or_freq)
        {
            2
        } else if hosted.channel_or_freq >= 2400 || (1..=14).contains(&hosted.channel_or_freq) {
            1
        } else {
            0
        };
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
                        channel: hosted.channel_or_freq,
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
    ) -> super::InboundProtocolVerdict {
        let mode = self.effective_wifi_direct_mode();
        let mut advanced = self.effective_network_advanced_settings();
        if self.p2p_preference() == P2pPreference::Always {
            advanced.prefer_lan_when_concurrent = false;
        }
        let can_host_concurrent_go = self.allow_host_autonomous_go(canonical_service, peer_on_lan);
        let can_join_concurrent_gc = self.p2p_preference() != P2pPreference::Never
            && self
                .effective_concurrency_capabilities()
                .sta_gc
                .is_usable_for_concurrent()
            && self.service_action_allowed(
                canonical_service,
                peer_on_lan,
                P2pAction::JoinConcurrentGc,
            );
        let can_legacy_client_join = self.p2p_preference() != P2pPreference::Never
            && self.driver.capabilities().join_legacy_ap
            && self.service_action_allowed(
                canonical_service,
                peer_on_lan,
                P2pAction::JoinLegacySwitchSta,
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
                can_be_client,
                can_be_server: Some(can_be_server),
                role_select_type: 1,
                p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                    medium_type: 32,
                    sub_medium_type: 32,
                    role_pairs: vec![LogiConnP2pRolePairInfo {
                        role_pair_type: 1,
                        priority: 100,
                        can_be_client,
                        can_be_server,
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
                host_autonomous_go: false,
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

    /// 确认 RFC 1918 私网、RFC 6598 CGNAT 与同子网直连被视为局域网，而 P2P、外网、链路本地与 IPv6 不计入。
    #[test]
    fn lan_addresses_are_recognised() {
        use crate::host_api::LocalInterfaceInfo;

        assert!(addr_is_lan(addr("192.168.2.131:44523")));
        assert!(addr_is_lan(addr("10.1.2.3:1234")));
        assert!(addr_is_lan(addr("100.64.0.1:44523")));
        assert!(addr_is_lan(addr("100.127.255.254:44523")));
        assert!(!addr_is_lan(addr("100.63.255.254:44523")));
        assert!(!addr_is_lan(addr("100.128.0.1:44523")));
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

        let campus_ifaces = [
            LocalInterfaceInfo {
                name: "eth0".into(),
                address: "198.51.100.10".parse().unwrap(),
                netmask: "255.255.255.0".parse().unwrap(),
                running: true,
                point_to_point: false,
            },
            LocalInterfaceInfo {
                name: "wlan0".into(),
                address: "10.1.10.5".parse().unwrap(),
                netmask: "255.255.255.0".parse().unwrap(),
                running: true,
                point_to_point: false,
            },
        ];
        // 校园网公网段同子网直连 -> 局域网；非同子网公网 -> 非局域网。
        assert!(endpoint_on_local_lan(addr("198.51.100.20:52117"), &campus_ifaces));
        assert!(!endpoint_on_local_lan(addr("8.8.8.8:52117"), &campus_ifaces));
        // 企业/校园网有线与无线跨 VLAN 内网（RFC1918 / CGNAT）仍视为局域网，避免误触发 P2P 切网。
        assert!(endpoint_on_local_lan(addr("10.2.20.9:52117"), &campus_ifaces));
        assert!(endpoint_on_local_lan(addr("100.64.10.20:52117"), &campus_ifaces));
        // 手机 P2P GO 网段即使网卡列表包含 192.168.49.x 也绝不判为常规局域网。
        let joined_p2p = [LocalInterfaceInfo {
            name: "wlan0".into(),
            address: "192.168.49.2".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            running: true,
            point_to_point: false,
        }];
        assert!(!endpoint_on_local_lan(addr("192.168.49.1:52117"), &joined_p2p));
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
        let assoc = policy.track_association_for_action(
            P2pAction::JoinLegacySwitchSta,
            Box::new(DummyGuard),
        );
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

    #[test]
    fn lan_peer_visible_expires_and_renews_on_note_lan_peer_visible() {
        let mut policy = P2pPolicy::default();
        // 启动宽限期（30s）过期且未收到局域网观测时，lan_peer_visible 应为 false。
        if let Some(past_grace) = Instant::now().checked_sub(Duration::from_secs(31)) {
            policy.created = past_grace;
            assert!(!policy.lan_peer_visible());
        }
        // 超过 120s 的历史观测应过期，调用 note_lan_peer_visible 后应立即续期。
        if let Some(expired_obs) = Instant::now().checked_sub(Duration::from_secs(121)) {
            *policy.observed_lan.lock().unwrap() = Some(expired_obs);
            assert!(!policy.lan_peer_visible());
            policy.note_lan_peer_visible();
            assert!(policy.lan_peer_visible());
            let renewed = policy.observed_lan.lock().unwrap().unwrap();
            assert!(renewed > expired_obs);
        }
    }

    #[test]
    fn policy_persists_history_via_host_and_tracks_shared_peer_leases() {
        use crate::driver_api::wifi_p2p::{
            AdapterCompatibilityRecord, AdapterVerificationLevel, NetworkInterfaceId,
            PrimaryNetworkSnapshot, WifiBusType, WifiVendor,
        };

        struct HistoryHost {
            mode: Mutex<WifiDirectMode>,
            saved: Mutex<Vec<AdapterCompatibilityRecord>>,
        }

        impl crate::host_api::HostAdapter for HistoryHost {
            fn snapshot(&self) -> crate::host_api::HostSnapshot {
                unreachable!()
            }
            fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
                unreachable!()
            }
            fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
                Default::default()
            }
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                *self.mode.lock().unwrap()
            }
            fn load_wifi_compatibility_records(&self) -> Vec<AdapterCompatibilityRecord> {
                self.saved.lock().unwrap().clone()
            }
            fn save_wifi_compatibility_records(&self, records: &[AdapterCompatibilityRecord]) {
                *self.saved.lock().unwrap() = records.to_vec();
            }
        }

        struct VirtualGoDriver;
        impl WifiP2pDriver for VirtualGoDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    vendor: WifiVendor::Intel,
                    bus_type: WifiBusType::Pcie,
                    driver_version: Some("23.50.0.1".into()),
                    os_version: Some("Windows 11".into()),
                    adapter_fingerprint: "fixture-fp-intel".into(),
                    sta_go: CapabilityState::Advertised,
                    sta_gc: CapabilityState::Unsupported,
                    same_channel: CapabilityState::Advertised,
                    multi_channel: CapabilityState::Unsupported,
                    bands: vec![WifiBand::Band5Ghz],
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Connected,
                    frequency_mhz: 5745,
                    interface: Some(NetworkInterfaceId("wlan0".into())),
                    ..Default::default()
                })
            }
            fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
                Some(PrimaryNetworkSnapshot {
                    connected: true,
                    interface: NetworkInterfaceId("wlan0".into()),
                    network_fingerprint: [0x33; 32],
                    local_addresses: vec!["192.0.2.10".parse().unwrap()],
                    default_route: None,
                    frequency_mhz: Some(5745),
                    connectivity: crate::driver_api::wifi_p2p::ConnectivityState::Online,
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
        }

        let host = Arc::new(HistoryHost {
            mode: Mutex::new(WifiDirectMode::ConcurrentOnly),
            saved: Mutex::new(Vec::new()),
        });
        let policy = P2pPolicy::new(Arc::new(VirtualGoDriver), P2pPreference::Auto)
            .with_host(host.clone());

        assert!(policy.allow_host_autonomous_go("pcmanager:miLyraShareTransfer", true));
        assert_eq!(
            policy.preferred_client_join_action(),
            Some(P2pAction::JoinLegacySwitchSta)
        );

        // 信道规划与实测回填：绝不伪填期望频率。
        let mut plan = policy.plan_go_channel(Some(2437)).unwrap();
        assert_eq!(plan.preferred_frequency_mhz, Some(5745));
        assert_eq!(plan.actual_go_frequency_mhz, None);
        policy.finalize_go_channel(&mut plan, Some(5745));
        assert_eq!(plan.concurrency, ChannelConcurrency::SameChannel);
        assert_eq!(policy.last_channel_plan().unwrap().actual_go_frequency_mhz, Some(5745));

        // 本地自检仅记 LocalGoVerified，不直接晋升为 Verified。
        policy.record_local_go_self_test_verified();
        assert_eq!(
            host.saved.lock().unwrap()[0].verification_level,
            AdapterVerificationLevel::LocalGoVerified
        );
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_go,
            CapabilityState::Advertised
        );

        // 真实业务闭环后晋升为 Verified。
        policy.record_concurrent_session_verified(P2pAction::HostAutonomousGo);
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_go,
            CapabilityState::Verified
        );

        // 主网断开触发 Unstable 熔断并累计主网中断计数。
        policy.record_concurrent_session_unstable(
            P2pAction::HostAutonomousGo,
            NetworkAnomaly::PrimaryWifiDisconnected,
        );
        assert_eq!(policy.primary_interruption_count(), 1);
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_go,
            CapabilityState::Unstable
        );
        assert!(!policy.allow_host_autonomous_go("pcmanager:miLyraShareTransfer", true));

        // LanOnly 强制拒绝一切 P2P。
        *host.mode.lock().unwrap() = WifiDirectMode::LanOnly;
        assert!(!policy.allow_client_join_for_service("pcmanager:miLyraShareTransfer", false));

        // 同对端共享物理直连引用计数租约。
        let peer_id = ShortDeviceId::from_bytes([1, 2, 3, 4]);
        let endpoint = addr("192.0.2.88:52117");
        let g1 = policy.acquire_peer_link_lease(peer_id, endpoint);
        let g2 = policy.acquire_peer_link_lease(peer_id, endpoint);
        assert_eq!(policy.active_shared_peer_endpoint(&peer_id), Some(endpoint));
        assert!(policy.has_shared_peer_lease(None, endpoint));
        drop(g1);
        // 第一个业务（如互传）结束，投屏租约仍在 -> 物理链路保持活跃。
        assert_eq!(policy.active_shared_peer_endpoint(&peer_id), Some(endpoint));
        drop(g2);
        assert_eq!(policy.active_shared_peer_endpoint(&peer_id), None);
        assert!(!policy.has_shared_peer_lease(None, endpoint));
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

    #[test]
    fn outbound_query_frame_declares_server_only_when_only_go_is_permitted_and_resets_mcc_on_drop() {
        use super::{P2pPolicy, P2pPreference};
        use crate::domain::peer::ShortDeviceId;
        use crate::driver_api::{
            wifi_p2p::{
                CapabilityState, NetworkInterfaceId, P2pAction, P2pAssociation, P2pCapabilities,
                P2pHostConfig, P2pHostedGroup, P2pJoinConfig, P2pJoinGuard, PrimaryNetworkSnapshot,
                WifiBusType, WifiConcurrencyCapabilities, WifiConnectionState, WifiInterfaceInfo,
                WifiP2pDriver, WifiVendor,
            },
            StopToken,
        };
        use std::net::SocketAddr;
        use std::sync::Arc;

        struct DummyGuard;
        impl P2pJoinGuard for DummyGuard {}

        struct GoOnlyWindowsLikeDriver;
        impl WifiP2pDriver for GoOnlyWindowsLikeDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    vendor: WifiVendor::Intel,
                    bus_type: WifiBusType::Pcie,
                    driver_version: Some("23.50.0.1".into()),
                    os_version: Some("Windows 11".into()),
                    adapter_fingerprint: "fixture-win-go-only".into(),
                    sta_go: CapabilityState::Advertised,
                    sta_gc: CapabilityState::Unsupported,
                    same_channel: CapabilityState::Advertised,
                    multi_channel: CapabilityState::Advertised,
                    max_concurrent_channels: Some(2),
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Connected,
                    frequency_mhz: 5745,
                    ..Default::default()
                })
            }
            fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
                Some(PrimaryNetworkSnapshot {
                    connected: true,
                    interface: NetworkInterfaceId("wlan0".into()),
                    network_fingerprint: [0x11; 32],
                    local_addresses: vec!["192.0.2.10".parse().unwrap()],
                    default_route: None,
                    frequency_mhz: Some(5745),
                    connectivity: crate::driver_api::wifi_p2p::ConnectivityState::Online,
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn host_group(
                &self,
                _: &P2pHostConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pHostedGroup> {
                Ok(P2pHostedGroup {
                    ssid: "DIRECT-fixture".into(),
                    passphrase: "fixture-pass".into(),
                    local_addr: "192.0.2.1".parse().unwrap(),
                    interface: NetworkInterfaceId("p2p-go0".into()),
                    channel_or_freq: 2412,
                    mac_addr: "02:00:00:00:00:01".into(),
                    guard: Box::new(DummyGuard),
                })
            }
        }

        struct ConcurrentHost;
        impl crate::host_api::HostAdapter for ConcurrentHost {
            fn snapshot(&self) -> crate::host_api::HostSnapshot {
                unreachable!()
            }
            fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
                unreachable!()
            }
            fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
                Default::default()
            }
        }

        let policy = P2pPolicy::new(Arc::new(GoOnlyWindowsLikeDriver), P2pPreference::Auto)
            .with_host(Arc::new(ConcurrentHost));
        let service = "com.miui.mishare.connectivity:miShareBasic";
        assert_eq!(policy.allowed_outbound_p2p_roles(service, false), (false, true));
        let query = policy
            .build_p2p_upgrade_query_frame_for_service(service, false)
            .expect("仅支持 GO 建组时应构造 server-only 查询帧")
            .server_query
            .unwrap();
        assert!(!query.can_be_client);
        assert_eq!(query.can_be_server, Some(true));
        let role = &query.p2p_role_pair.unwrap().role_pairs[0];
        assert!(!role.can_be_client);
        assert!(role.can_be_server);

        // MCC 建组触发限速后，释放 GO 守卫必须立即复位 MCC 限速，避免泄漏给后续局域网互传。
        let hosted = policy
            .host_for_service(service, false, &P2pHostConfig::default(), &StopToken::default())
            .unwrap();
        let mut plan = policy.plan_go_channel(None).unwrap();
        policy.finalize_go_channel(&mut plan, Some(2412));
        assert!(policy.rate_coordinator().is_mcc_time_sliced());
        assert_eq!(policy.active_p2p_action(), Some(P2pAction::HostAutonomousGo));
        drop(hosted);
        assert!(!policy.rate_coordinator().is_mcc_time_sliced());
        assert_eq!(policy.active_p2p_action(), None);

        // 共享租约排除自身测试：仅持有 1 个自身租约时，has_other_shared_peer_lease(..., 1) 为 false。
        let peer_id = ShortDeviceId::from_bytes([9, 8, 7, 6]);
        let ep: SocketAddr = "192.0.2.55:52117".parse().unwrap();
        let g1 = policy.acquire_peer_link_lease(peer_id, ep);
        assert!(policy.has_shared_peer_lease(None, ep));
        assert!(!policy.has_other_shared_peer_lease(None, ep, 1));
        let g2 = policy.acquire_peer_link_lease(peer_id, ep);
        assert!(policy.has_other_shared_peer_lease(None, ep, 1));
        drop(g2);
        assert!(!policy.has_other_shared_peer_lease(None, ep, 1));
        drop(g1);
    }
}
