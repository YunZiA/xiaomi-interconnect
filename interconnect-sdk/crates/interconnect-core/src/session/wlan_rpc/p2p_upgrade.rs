//! 已认证 WLAN 子路由的入站 Wi-Fi Direct 升级判定与同网回退。
//!
//! 按 `docs/xiaomi_continuity_wire_invariants.md §11` 核对完整线路名、介质和两端网络。
//! 试探线路与已验证线路共用同网判定，未启用试探的电脑模式仍按平台能力升级 P2P。

use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    driver_api::{
        wifi_p2p::{P2pHostConfig, P2pHostedGroup},
        StopToken,
    },
    host_api::HostAdapter,
    service_contract::{LanFallbackProbeStatus, WlanChannelProfile},
    session::{p2p::LocalP2pGoGuard, wlan_auth::AuthenticatedWlan},
    transport::{
        local_medium::{local_interfaces, LocalInterface},
        p2p::{
            is_wifi_p2p_go_ip, session_peer_on_local_lan, P2pPolicy, P2pPreference,
            P2P_MEDIUM_TYPE,
        },
    },
    wire::{
        ble_constants::netbus_medium,
        kcp::XiaomiKcpListener,
        netbus_frame::{
            response_inner_frame, LogiConnInnerFrame, LogiConnRequestFrame, LogiConnResponseFrame,
            LogiConnServerQueryFrame, LogiConnUpgradeFrame, WifiP2pConfig,
        },
        sync_frame::TrustedDeviceInfoFrame,
    },
};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{mpsc, Arc},
    thread::JoinHandle,
    time::Duration,
};

/// 后台准备本地 Autonomous GO 组与 KCP 监听端口的最大等待时长；超时无缝回退客户端模式。
pub(super) const LOCAL_P2P_GO_PREP_TIMEOUT: Duration = Duration::from_millis(2500);
/// 携带建组参数的应答发出后，为确认或换钥保留的窗口。超时只交接监听，不重发升级帧。
pub(super) const LOCAL_P2P_GO_ACK_GRACE: Duration = Duration::from_millis(400);

const LAN_MEDIA: u32 = netbus_medium::WIFI_LAN
    | netbus_medium::WIFI_LAN_ALT1
    | netbus_medium::WIFI_LAN_ALT2
    | netbus_medium::ETHERNET;

/// 已在已认证 WLAN 子路由完成 `ServerQuery` / `ServerAvailable` 协商、待交给 SDK P2P 升级工作者的任务。
pub(crate) struct WlanP2pUpgrade {
    pub peer_on_lan: bool,
    pub p2p_required_on_lan: bool,
    pub service_name: String,
    pub wire_service: String,
    pub local_id: u8,
    pub peer_id: u8,
    pub logi_conn_id: u32,
    pub keys: DirectionalD2dKeys,
    pub request: LogiConnRequestFrame,
    pub config: WifiP2pConfig,
    pub role_pair_type: i32,
}

/// 已在本地建立 Autonomous GO 并向手机下发 `ServerAvailable`、待交给 SDK P2P 服务端工作者的任务。
pub(crate) struct WlanP2pServerUpgrade {
    pub service_name: String,
    pub wire_service: String,
    pub local_id: u8,
    pub peer_id: u8,
    pub logi_conn_id: u32,
    pub keys: DirectionalD2dKeys,
    pub request: LogiConnRequestFrame,
    pub local_addr: Ipv4Addr,
    pub listener: XiaomiKcpListener,
    pub go_guard: LocalP2pGoGuard,
}

/// 后台 Autonomous GO 建组线程完成后传回 `WlanRpcSession` 的就绪结果。
pub(super) struct PreparedLocalP2pGo {
    pub server_available: LogiConnUpgradeFrame,
    pub listener: XiaomiKcpListener,
    pub local_addr: Ipv4Addr,
    pub release_tx: mpsc::Sender<()>,
}

/// 入站 P2P 升级判定结果。
pub(super) enum InboundP2pDecision {
    /// 不执行 P2P 升级，继续走普通 WLAN 逻辑通道。
    None,
    /// 在后台准备本地 Autonomous GO，成功后在 `Response(0)` 中携带 `ServerAvailable`，失败则回落客户端模式。
    PrepareLocalGo {
        peer_on_lan: bool,
        server_query: Option<LogiConnServerQueryFrame>,
    },
    /// 立即以客户端能力应答 `ServerQuery`，等待对端担当 GO 并下发 `ServerAvailable`。
    ClientReply(LogiConnUpgradeFrame),
}

/// 仅接受纯 `ServerAvailable` 升级帧，拒绝夹带其它控制语义的异常帧。
pub(super) fn is_p2p_server_available(upgrade: &Option<LogiConnUpgradeFrame>) -> bool {
    match upgrade {
        Some(frame) => {
            frame.server_available.is_some()
                && frame.server_query.is_none()
                && frame.client_introduction.is_none()
                && frame.client_introduction_ack.is_none()
        }
        None => false,
    }
}

/// 物理网卡掩码证实双方同网后，返回拒绝状态与对应的建连应答。拒绝只作用于本次子路由。
pub(super) fn try_lan_fallback_response(
    wire_service: &str,
    profile: &WlanChannelProfile,
    request: &LogiConnRequestFrame,
    local_info: &TrustedDeviceInfoFrame,
    auth: &mut AuthenticatedWlan,
    p2p: Option<&P2pPolicy>,
    host: Option<&dyn HostAdapter>,
) -> Option<(u32, LogiConnInnerFrame)> {
    if request.request_conn_type != P2P_MEDIUM_TYPE {
        return None;
    }
    let preference = p2p.map_or(P2pPreference::Auto, P2pPolicy::p2p_preference);
    let (target_service, status) = fallback_target(profile, wire_service, preference)?;
    let local = auth.transport().local_addr().ok()?.ip();
    let peer = auth.transport().peer_addr().ok()?.ip();
    #[cfg(test)]
    let (local, peer) = auth.test_lan_ips.unwrap_or((local, peer));
    let host = host?;
    let interfaces = local_interfaces(host.local_interfaces());
    let frame = lan_fallback_response(
        (target_service, status),
        wire_service,
        request.request_conn_type,
        local_info,
        local,
        peer,
        &interfaces,
        preference,
    )?;
    Some((status as u32, frame))
}

fn fallback_target<'a>(
    profile: &'a WlanChannelProfile,
    wire_service: &str,
    preference: P2pPreference,
) -> Option<(&'a str, LanFallbackProbeStatus)> {
    // SyncInfo 的完整线路名区分同一规范服务下的不同包，不能用注册表归一化后的别名。
    profile
        .lan_fallback_wire_service
        .as_deref()
        .filter(|name| *name == wire_service)
        .map(|name| (name, LanFallbackProbeStatus::ChannelNotSupported))
        .or_else(|| {
            profile
                .lan_fallback_probe_wire_service
                .as_deref()
                .filter(|name| *name == wire_service && preference == P2pPreference::Auto)
                .map(|name| (name, profile.lan_fallback_probe_status))
        })
}

#[allow(clippy::too_many_arguments)]
fn lan_fallback_response(
    (target_service, status): (&str, LanFallbackProbeStatus),
    wire_service: &str,
    requested_medium: u32,
    device: &TrustedDeviceInfoFrame,
    local: IpAddr,
    peer: IpAddr,
    interfaces: &[LocalInterface],
    preference: P2pPreference,
) -> Option<LogiConnInnerFrame> {
    if wire_service != target_service
        || requested_medium != P2P_MEDIUM_TYPE
        || !(1..=u16::MAX as u32).contains(&device.kcp_port)
        || preference == P2pPreference::Always
    {
        return None;
    }
    let (IpAddr::V4(local), IpAddr::V4(peer), Ok(advertised)) =
        (local, peer, device.ip.parse::<Ipv4Addr>())
    else {
        return None;
    };
    // 同时核对控制连接地址与通告 KCP 地址；双网卡场景下它们可能属于不同的物理 LAN 接口。
    if !interfaces
        .iter()
        .any(|iface| covers_peer(iface, local, peer))
        || !interfaces
            .iter()
            .any(|iface| covers_peer(iface, advertised, peer))
    {
        return None;
    }
    Some(response_inner_frame(LogiConnResponseFrame {
        status: status as u32,
        private_data: Vec::new(),
        field3_enabled: false,
        tunnel_capacity: None,
        description: String::new(),
    }))
}

fn covers_peer(iface: &LocalInterface, local: Ipv4Addr, peer: Ipv4Addr) -> bool {
    let mask = u32::from(iface.netmask);
    iface.medium & LAN_MEDIA != 0
        && iface.address == local
        && mask != 0
        && mask.leading_ones() == mask.count_ones()
        && local != peer
        && !is_wifi_p2p_go_ip(IpAddr::V4(local))
        && !is_wifi_p2p_go_ip(IpAddr::V4(peer))
        && !peer.is_loopback()
        && !peer.is_multicast()
        && !peer.is_unspecified()
        && !peer.is_broadcast()
        && (u32::from(local) & mask) == (u32::from(peer) & mask)
}

/// 当服务声明允许 P2P 升级且策略放行时，经由单源策略引擎 `strategy.rs` 决定本地建组或客户端入组。
pub(super) fn decide_inbound_p2p_upgrade(
    profile: &WlanChannelProfile,
    wire_service: &str,
    p2p: Option<&P2pPolicy>,
    host: Option<&dyn HostAdapter>,
    request: &LogiConnRequestFrame,
    upgrade: &Option<LogiConnUpgradeFrame>,
    local_info: &TrustedDeviceInfoFrame,
    auth: &mut AuthenticatedWlan,
) -> InboundP2pDecision {
    use crate::transport::p2p::InboundProtocolVerdict;

    if !profile.allow_p2p_upgrade {
        return InboundP2pDecision::None;
    }
    let Some(p2p) = p2p else {
        return InboundP2pDecision::None;
    };
    let server_query = upgrade.as_ref().and_then(|u| u.server_query.as_ref());
    let needs_p2p = request.request_conn_type == P2P_MEDIUM_TYPE || server_query.is_some();
    if !needs_p2p {
        return InboundP2pDecision::None;
    }
    let interfaces = host.map(HostAdapter::local_interfaces).unwrap_or_default();
    let peer_on_lan = session_peer_on_local_lan(auth.transport(), &interfaces);
    let p2p_required_on_lan = profile.requires_p2p_on_lan(wire_service);
    if !p2p.p2p_upgrade_allowed_for_service(true, peer_on_lan) {
        return InboundP2pDecision::None;
    }
    let policy_peer_on_lan = peer_on_lan && !p2p_required_on_lan;
    match p2p.decide_inbound_strategy_for_service(
        u32::try_from(local_info.device_type).unwrap_or(0),
        wire_service,
        &request.service_name,
        policy_peer_on_lan,
        p2p_required_on_lan,
    ) {
        InboundProtocolVerdict::PrepareLocalGo => {
            if server_query.is_some_and(|q| q.can_be_client_enabled())
                && P2pPolicy::local_go_role_pair_available(server_query)
            {
                InboundP2pDecision::PrepareLocalGo {
                    peer_on_lan,
                    server_query: server_query.cloned(),
                }
            } else if p2p.allow_client_join_for_service_for_wire(
                wire_service,
                policy_peer_on_lan,
                p2p_required_on_lan,
            ) {
                InboundP2pDecision::ClientReply(
                    p2p.build_p2p_upgrade_reply_for_service(
                        wire_service,
                        p2p_required_on_lan,
                        server_query,
                        &local_info.ip,
                        peer_on_lan,
                    ),
                )
            } else {
                InboundP2pDecision::None
            }
        }
        InboundProtocolVerdict::JoinConcurrentGc
        | InboundProtocolVerdict::AllowLegacyClientReply => InboundP2pDecision::ClientReply(
            p2p.build_p2p_upgrade_reply_for_service(
                wire_service,
                p2p_required_on_lan,
                server_query,
                &local_info.ip,
                peer_on_lan,
            ),
        ),
        InboundProtocolVerdict::AcceptWlan
        | InboundProtocolVerdict::FallbackWlan52020
        | InboundProtocolVerdict::FallbackWlan52020WithReverseTakeover
        | InboundProtocolVerdict::RejectGuideLanReceiver
        | InboundProtocolVerdict::RejectPromptSameLan => InboundP2pDecision::None,
    }
}

/// 在独立后台线程上准备本地 Autonomous GO 组与 KCP 监听端口，避免阻塞 `WlanRpcSession::poll`。
///
/// 建组成功后线程驻留持有 `P2pHostedGroup`（尊重原生 `P2pJoinGuard` 的线程亲和性），
/// 直到调用方释放 `release_tx`（或超时丢弃通道）时同步清理虚拟网卡资源。
pub(super) fn spawn_local_p2p_go_prep(
    p2p: Arc<P2pPolicy>,
    service_name: String,
    peer_on_lan: bool,
    p2p_required_on_lan: bool,
    server_query: Option<LogiConnServerQueryFrame>,
    local_device_type: u32,
    prep_stop: StopToken,
) -> anyhow::Result<(
    mpsc::Receiver<anyhow::Result<PreparedLocalP2pGo>>,
    JoinHandle<()>,
)> {
    anyhow::ensure!(
        P2pPolicy::local_go_role_pair_available(server_query.as_ref()),
        "手机没有声明可加入本机 Autonomous GO 的角色"
    );
    let (tx, rx) = mpsc::channel();
    let prep_stop = p2p.register_active_p2p_session(&prep_stop);
    let peer_freq = server_query
        .as_ref()
        .and_then(|q| q.client_config.as_ref())
        .map(|c| c.frequency)
        .filter(|&f| f >= 2400);
    let holder = std::thread::Builder::new()
        .name("xiaomi-p2p-go-prep".into())
        .spawn(move || {
            let result = (|| -> anyhow::Result<(
                P2pHostedGroup,
                PreparedLocalP2pGo,
                mpsc::Receiver<()>,
            )> {
                let mut plan = p2p
                    .plan_go_channel(peer_freq)
                    .map_err(|reason| anyhow::anyhow!("本地 Autonomous GO 信道规划被拒绝: {reason:?}"))?;
                let config = P2pHostConfig {
                    preferred_frequency_mhz: plan.preferred_frequency_mhz.unwrap_or(0),
                    readiness_timeout: p2p.effective_readiness_timeout(),
                    ..Default::default()
                };
                let hosted = p2p.host_for_service_for_wire(
                    &service_name,
                    peer_on_lan,
                    p2p_required_on_lan,
                    &config,
                    &prep_stop,
                )?;
                // 仅写入系统实测的 GO 工作频率，未观测到时传 None，绝不伪填期望频率。
                let observed_freq =
                    (hosted.channel_or_freq >= 2400).then_some(hosted.channel_or_freq);
                p2p.finalize_go_channel(&mut plan, observed_freq);
                anyhow::ensure!(
                    !hosted.local_addr.is_unspecified()
                        && !hosted.local_addr.is_link_local()
                        && !hosted.local_addr.is_multicast()
                        && !hosted.local_addr.is_broadcast(),
                    "本地 Autonomous GO 虚拟网卡 IPv4 地址无效（APIPA 或不可用）: {}",
                    hosted.local_addr
                );
                let listener =
                    XiaomiKcpListener::bind(SocketAddr::new(IpAddr::V4(hosted.local_addr), 0))?;
                let kcp_port = listener.local_addr()?.port();
                let server_available = p2p.build_p2p_server_available_frame(
                    server_query.as_ref(),
                    &hosted,
                    kcp_port,
                    local_device_type,
                );
                let (release_tx, release_rx) = mpsc::channel();
                let local_addr = hosted.local_addr;
                Ok((
                    hosted,
                    PreparedLocalP2pGo {
                        server_available,
                        listener,
                        local_addr,
                        release_tx,
                    },
                    release_rx,
                ))
            })();
            match result {
                Ok((hosted, prepared, release_rx)) => {
                    if tx.send(Ok(prepared)).is_ok() {
                        let _ = release_rx.recv();
                    }
                    drop(hosted);
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                }
            }
        })?;
    Ok((rx, holder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::netbus_frame::logi_conn_inner_frame;

    const NATIVE_MISHARE: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";
    const NATIVE_TARGET: (&str, LanFallbackProbeStatus) =
        (NATIVE_MISHARE, LanFallbackProbeStatus::ChannelNotSupported);
    const PCMANAGER_MISHARE: &str = "pcmanager:miLyraShareTransfer";

    fn device(ip: &str) -> TrustedDeviceInfoFrame {
        TrustedDeviceInfoFrame {
            ip: ip.into(),
            kcp_port: 52117,
            ..Default::default()
        }
    }

    fn iface(ip: &str, netmask: &str, medium: u32) -> LocalInterface {
        LocalInterface {
            name: "fixture".into(),
            address: ip.parse().unwrap(),
            netmask: netmask.parse().unwrap(),
            medium,
        }
    }

    #[test]
    fn pcmanager_probe_is_opt_in_and_scoped_to_the_exact_lan_route() {
        let mut profile = WlanChannelProfile {
            lan_fallback_wire_service: Some(NATIVE_MISHARE.into()),
            ..Default::default()
        };
        let interfaces = [iface(
            "192.0.2.10",
            "255.255.255.0",
            netbus_medium::WIFI_LAN,
        )];
        let reply = |profile: &WlanChannelProfile, name: &str, medium, advertised, preference| {
            lan_fallback_response(
                fallback_target(profile, name, preference)?,
                name,
                medium,
                &device(advertised),
                "192.0.2.10".parse().unwrap(),
                "192.0.2.20".parse().unwrap(),
                &interfaces,
                preference,
            )
        };
        use P2pPreference::{Always, Auto, Never};
        let local = "192.0.2.10";
        let p2p = P2P_MEDIUM_TYPE;
        assert!(reply(&profile, PCMANAGER_MISHARE, p2p, local, Auto).is_none());
        profile.lan_fallback_probe_wire_service = Some(PCMANAGER_MISHARE.into());
        for (probe, code) in [
            (LanFallbackProbeStatus::ChannelNotSupported, 52020),
            (LanFallbackProbeStatus::P2pInUse, 26009),
            (LanFallbackProbeStatus::P2pCreatedByOther, 15035),
            (LanFallbackProbeStatus::LocalApInUse, 26013),
        ] {
            profile.lan_fallback_probe_status = probe;
            for (name, expected) in [(PCMANAGER_MISHARE, code), (NATIVE_MISHARE, 52020)] {
                let response = reply(&profile, name, p2p, local, Auto).unwrap();
                assert!(response.upgrade.is_none());
                assert!(
                    matches!(response.frame, Some(logi_conn_inner_frame::Frame::Response(r))
                    if r.status == expected && r.private_data.is_empty())
                );
            }
        }
        for name in [
            "miLyraShareTransfer",
            "fixture:miLyraShareTransfer",
            "pcmanager:miShareBasic",
        ] {
            assert!(reply(&profile, name, p2p, local, Auto).is_none());
        }
        for medium in [0, 2, 128, 160] {
            assert!(reply(&profile, PCMANAGER_MISHARE, medium, local, Auto).is_none());
        }
        for preference in [Always, Never] {
            assert!(reply(&profile, PCMANAGER_MISHARE, p2p, local, preference).is_none());
        }
        assert!(reply(&profile, PCMANAGER_MISHARE, p2p, "198.51.100.10", Auto).is_none());
    }

    #[test]
    fn dual_interface_lan_requests_immediate_52020_without_upgrade() {
        let interfaces = [
            iface("192.0.2.10", "255.255.255.0", netbus_medium::ETHERNET),
            iface("192.0.2.30", "255.255.255.0", netbus_medium::WIFI_LAN),
        ];
        let resp = lan_fallback_response(
            NATIVE_TARGET,
            NATIVE_MISHARE,
            P2P_MEDIUM_TYPE,
            &device("192.0.2.30"),
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            &interfaces,
            P2pPreference::Auto,
        )
        .expect("同网原生互传应回复 52020");
        assert!(resp.upgrade.is_none());
        let Some(logi_conn_inner_frame::Frame::Response(frame)) = resp.frame else {
            panic!("应返回 Response 帧");
        };
        assert_eq!(frame.status, 52020);
        assert!(!frame.field3_enabled);
        assert!(frame.private_data.is_empty());
    }

    #[test]
    fn pcmanager_cross_subnet_overlay_always_and_invalid_port_do_not_trigger_52020() {
        let interfaces = [
            iface("192.0.2.10", "255.255.255.0", netbus_medium::ETHERNET),
            iface("198.51.100.10", "255.255.255.0", netbus_medium::WIFI_LAN),
            iface("198.18.2.10", "255.255.255.0", netbus_medium::REMOTE),
        ];

        // 默认配置只对已验证的原生互传服务回退。
        assert!(lan_fallback_response(
            NATIVE_TARGET,
            "pcmanager:miLyraShareTransfer",
            P2P_MEDIUM_TYPE,
            &device("192.0.2.10"),
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            &interfaces,
            P2pPreference::Auto,
        )
        .is_none());

        // 通告地址跨子网时不回退。
        assert!(lan_fallback_response(
            NATIVE_TARGET,
            NATIVE_MISHARE,
            P2P_MEDIUM_TYPE,
            &device("198.51.100.10"),
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            &interfaces,
            P2pPreference::Auto,
        )
        .is_none());

        // 覆盖网络（REMOTE）不构成物理局域网证据。
        assert!(lan_fallback_response(
            NATIVE_TARGET,
            NATIVE_MISHARE,
            P2P_MEDIUM_TYPE,
            &device("198.18.2.10"),
            "198.18.2.10".parse().unwrap(),
            "198.18.2.20".parse().unwrap(),
            &interfaces,
            P2pPreference::Auto,
        )
        .is_none());

        // MISHARE_P2P=always 强制 P2P 时不回退。
        assert!(lan_fallback_response(
            NATIVE_TARGET,
            NATIVE_MISHARE,
            P2P_MEDIUM_TYPE,
            &device("192.0.2.10"),
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            &interfaces,
            P2pPreference::Always,
        )
        .is_none());

        // 无效端口（0 / 超范围）或非连续掩码不回退。
        for port in [0, 65536] {
            let mut bad_dev = device("192.0.2.10");
            bad_dev.kcp_port = port;
            assert!(lan_fallback_response(
                NATIVE_TARGET,
                NATIVE_MISHARE,
                P2P_MEDIUM_TYPE,
                &bad_dev,
                "192.0.2.10".parse().unwrap(),
                "192.0.2.20".parse().unwrap(),
                &interfaces,
                P2pPreference::Auto,
            )
            .is_none());
        }
        let non_contiguous = [iface("192.0.2.10", "255.0.255.0", netbus_medium::ETHERNET)];
        assert!(lan_fallback_response(
            NATIVE_TARGET,
            NATIVE_MISHARE,
            P2P_MEDIUM_TYPE,
            &device("192.0.2.10"),
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            &non_contiguous,
            P2pPreference::Auto,
        )
        .is_none());
    }
}
