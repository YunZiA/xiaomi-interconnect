//! 被动升级的 Wi-Fi Direct 控制连接。入组守卫覆盖所有逻辑路由，路由撤销先于网络恢复。

use super::routes::Routes;
use crate::driver_api::wifi_p2p::P2pAction;
use crate::transport::p2p::{
    self, NetworkProtectionGuard, P2pPolicy, ProtectionVerdict, SharedPeerLinkGuard,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{is_kcp_timeout, ChannelSocketConnection},
    domain::peer::PeerIdentity,
    driver_api::StopToken,
    service_contract::inline::InlineBusinessRegistry,
    util::clock::unix_ms,
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::encode_logical_transport_packet,
        netbus_frame::{
            build_miconnect_physical_keep_alive_response, decode_miconnect_frame, phys_conn_frame,
            upgrade_inner_frame, LogiConnRequestFrame, WifiP2pConfig,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use anyhow::Context;
use std::{
    net::SocketAddr,
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};

/// 已在控制连接对端地址完成端口协商的数据连接。地址匹配本身不授予业务身份。
pub struct P2pSocket {
    pub connection: ChannelSocketConnection,
    pub service_name: String,
    pub peer: Option<PeerIdentity>,
    /// 路由替换或关闭时置为 false，业务读取须同时检查运行代次。
    pub route_alive: Arc<AtomicBool>,
}

/// 应用只决定服务准入、业务数据消费和独立数据流是否仍需要物理链路。
pub trait P2pServices: Send + Sync + 'static {
    fn accepts(&self, service: &str) -> bool;
    fn serve_socket(&self, socket: P2pSocket) -> anyhow::Result<()>;
    /// 主路由仅有物理心跳时，是否延长空闲期限。
    fn renew_on_keepalive(&self, primary: &str) -> bool;
    /// 主业务退出后仍有共享该网络的业务时，继续服务次级路由。
    fn shared_link_active(&self, peer: Option<&PeerIdentity>, endpoint: SocketAddr) -> bool;
}

/// 单个运行代次的被动升级入口。克隆共享停止信号，每次 handoff 单独维护待交接请求。
#[derive(Clone)]
pub struct P2pClient {
    pub(super) policy: Arc<P2pPolicy>,
    pub(super) stop: StopToken,
    pub(super) services: Arc<dyn P2pServices>,
    pub(super) inline: InlineBusinessRegistry,
}

impl P2pClient {
    pub fn new(
        policy: Arc<P2pPolicy>,
        stop: StopToken,
        services: Arc<dyn P2pServices>,
        inline: InlineBusinessRegistry,
    ) -> Self {
        Self {
            policy,
            stop,
            services,
            inline,
        }
    }

    pub fn stop_token(&self) -> &StopToken {
        &self.stop
    }

    pub fn policy(&self) -> &P2pPolicy {
        &self.policy
    }
}

pub(super) struct Upgrade {
    pub client: P2pClient,
    pub config: WifiP2pConfig,
    pub p2p_required_on_lan: bool,
    pub wire_service: String,
    pub local_id: u8,
    pub peer_id: u8,
    pub id: u32,
    pub short_id: String,
    pub name: String,
    pub local_device_type: u32,
    pub uid: String,
    pub credential: Vec<u8>,
    pub keys: DirectionalD2dKeys,
    pub peer: Option<PeerIdentity>,
    pub request: LogiConnRequestFrame,
    pub role_pair_type: i32,
}

/// 由已认证 WLAN 子路由移交的 P2P 升级参数；在引擎追踪的工作线程上同步执行。
pub(crate) struct WlanP2pUpgradeRun {
    pub peer_on_lan: bool,
    pub p2p_required_on_lan: bool,
    pub wire_service: String,
    pub client: P2pClient,
    pub config: WifiP2pConfig,
    pub local_id: u8,
    pub peer_id: u8,
    pub id: u32,
    pub short_id: String,
    pub name: String,
    pub local_device_type: u32,
    pub uid: String,
    pub credential: Vec<u8>,
    pub keys: DirectionalD2dKeys,
    pub peer: PeerIdentity,
    pub request: LogiConnRequestFrame,
    pub role_pair_type: i32,
}

/// 同步执行由已认证 WLAN 会话移交的 Wi-Fi Direct 升级，复用统一 P2P 协议状态机与入组守卫。
pub(crate) fn run_wlan_upgrade(mut run: WlanP2pUpgradeRun) -> anyhow::Result<()> {
    run.client.stop = run.client.policy.register_active_p2p_session(&run.client.stop);
    run.client.stop.check()?;
    let endpoint = server_endpoint(&run.config)?;
    anyhow::ensure!(
        run.client
            .policy
            .p2p_upgrade_allowed_for_service(true, run.peer_on_lan)
            && run
                .client
                .policy
                .allow_client_join_for_service_with_role_for_wire(
                    &run.wire_service,
                    run.peer_on_lan,
                    run.role_pair_type,
                    run.p2p_required_on_lan,
                ),
        "Wi-Fi Direct 客户端升级不可用"
    );
    Upgrade {
        client: run.client,
        config: run.config,
        p2p_required_on_lan: run.p2p_required_on_lan,
        wire_service: run.wire_service,
        local_id: run.local_id,
        peer_id: run.peer_id,
        id: run.id,
        short_id: run.short_id,
        name: run.name,
        local_device_type: run.local_device_type,
        uid: run.uid,
        credential: run.credential,
        keys: run.keys,
        peer: Some(run.peer),
        request: run.request,
        role_pair_type: run.role_pair_type,
    }
    .run(endpoint, run.peer_on_lan)
}

impl Upgrade {
    pub fn spawn(self) -> anyhow::Result<()> {
        self.client.stop.check()?;
        let endpoint = server_endpoint(&self.config)?;
        anyhow::ensure!(
            self.client
                .policy
                .p2p_upgrade_allowed_for_service(self.p2p_required_on_lan, false)
                && self
                    .client
                    .policy
                    .allow_client_join_for_service_with_role_for_wire(
                        &self.wire_service,
                        false,
                        self.role_pair_type,
                        self.p2p_required_on_lan,
                    ),
            "Wi-Fi Direct 客户端升级不可用"
        );
        let id = self.id;
        std::thread::Builder::new()
            .name(format!("xiaomi-p2p-upg-{id}"))
            .spawn(move || {
                if let Err(error) = self.run(endpoint, false) {
                    tracing::warn!(id, %error, "Wi-Fi Direct 升级会话终止");
                }
            })
            .context("启动 Wi-Fi Direct 升级线程")?;
        Ok(())
    }

    fn run(self, endpoint: SocketAddr, peer_on_lan: bool) -> anyhow::Result<()> {
        anyhow::ensure!(self.local_device_type != 0, "直连缺少本机认证设备类型");
        let policy = &self.client.policy;
        let stop = &self.client.stop;
        let action = policy
            .preferred_client_join_action_for_role(
                self.role_pair_type,
                self.p2p_required_on_lan,
            )
            .ok_or_else(|| anyhow::anyhow!("本机没有可执行协商角色 {} 的 Wi-Fi 直连入组动作", self.role_pair_type))?;
        let mut protection = policy.begin_network_protection_for(action);
        let mut user_switched_wifi = false;
        let handshake = policy.begin_p2p_handshake();
        let association = policy.join_for_service_with_role_for_wire(
            &self.wire_service,
            peer_on_lan,
            &self.config,
            self.role_pair_type,
            self.p2p_required_on_lan,
            stop,
            || Ok(()),
        )?;
        let primary_lease = self
            .peer
            .as_ref()
            .map(|peer| policy.acquire_peer_link_lease(peer.short_id, endpoint));
        let mut session = p2p::connect_control_session_from(
            Some(association.local_addr),
            endpoint,
            20,
            Duration::from_millis(250),
            || stop.check(),
        )?;
        let capabilities = policy.wifi_capabilities(Some(false));
        let hash = if self.uid.is_empty() {
            String::new()
        } else {
            hex::encode_upper(crate::identity::profile::account_hash_for_uid(&self.uid))
        };
        session.send_message(&p2p::encode_physical_sync(&p2p::P2pPhysicalInfo {
            device_id: &self.short_id,
            device_name: &self.name,
            device_type: self.local_device_type,
            account_hash: &hash,
            wifi_capabilities: capabilities,
            timestamp_ms: unix_ms(),
        })?)?;
        // 部分已复用的控制连接不再回复物理同步，保留原有的有限等待。
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            check_network_protection(policy, &mut protection, action, &mut user_switched_wifi)?;
            let Some(msg) = receive(&mut session, stop)? else {
                continue;
            };
            let Ok(packet) = decode_trans_packet(&msg) else {
                continue;
            };
            if packet.data_type == TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                anyhow::ensure!(
                    physical(&mut session, packet.payload)?.is_some(),
                    "对端在同步时断开"
                );
                break;
            }
        }
        stop.check()?;
        let intro = policy.client_introduction_for(
            &association,
            &self.short_id,
            self.config.channel,
            capabilities,
        );
        session.send_message(&encode_logical_transport_packet(
            self.local_id,
            0,
            self.id,
            &upgrade_inner_frame(intro),
            Some(&self.keys),
        )?)?;
        drop(handshake);
        let result = self.serve_introduced_protected(
            &mut session,
            endpoint,
            false,
            action,
            &mut protection,
            &mut user_switched_wifi,
            primary_lease,
        );
        if result.is_ok() {
            check_network_protection(policy, &mut protection, action, &mut user_switched_wifi)?;
            if !user_switched_wifi && action == P2pAction::JoinConcurrentGc {
                policy.record_concurrent_session_verified(action);
            }
        }
        result
    }

    #[allow(dead_code)]
    pub(super) fn serve(
        &self,
        session: &mut XiaomiKcpSession,
        endpoint: SocketAddr,
    ) -> anyhow::Result<()> {
        self.serve_introduced(session, endpoint, false)
    }

    /// 运行 P2P 控制连接上的逻辑路由与数据端口协商循环。
    /// `already_introduced` 为 `true` 时（例如本地 Autonomous GO 已完成 `ClientIntroduction` 握手），
    /// 立即尝试打开主路由数据端口，不额外等待 1500ms 宽限。
    #[allow(dead_code)]
    pub(super) fn serve_introduced(
        &self,
        session: &mut XiaomiKcpSession,
        endpoint: SocketAddr,
        already_introduced: bool,
    ) -> anyhow::Result<()> {
        let action = if already_introduced {
            P2pAction::HostAutonomousGo
        } else {
            self.client
                .policy
                .preferred_client_join_action()
                .unwrap_or(P2pAction::JoinLegacySwitchSta)
        };
        let mut protection = self.client.policy.begin_network_protection_for(action);
        let mut user_switched_wifi = false;
        let primary_lease = self
            .peer
            .as_ref()
            .map(|peer| self.client.policy.acquire_peer_link_lease(peer.short_id, endpoint));
        self.serve_introduced_protected(
            session,
            endpoint,
            already_introduced,
            action,
            &mut protection,
            &mut user_switched_wifi,
            primary_lease,
        )
    }

    /// 在主网络保护守卫与同对端共享物理租约约束下运行 P2P 控制会话主循环。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn serve_introduced_protected(
        &self,
        session: &mut XiaomiKcpSession,
        endpoint: SocketAddr,
        already_introduced: bool,
        action: P2pAction,
        protection: &mut NetworkProtectionGuard,
        user_switched_wifi: &mut bool,
        mut primary_lease: Option<SharedPeerLinkGuard>,
    ) -> anyhow::Result<()> {
        const IDLE: Duration = Duration::from_secs(35);
        let started = Instant::now();
        let mut idle = started + IDLE;
        let mut routes = Routes::new(self, endpoint);
        // 引入确认可能与首个业务请求同帧抵达，也可能缺省。未收到时沿用协商的对端地址。
        let mut introduced = already_introduced;
        if already_introduced {
            routes.open_primary(session)?;
        }
        let services = &self.client.services;
        let policy = &self.client.policy;
        let has_shared = |own_held: bool| {
            services.shared_link_active(self.peer.as_ref(), endpoint)
                || policy.has_other_shared_peer_lease(
                    self.peer.as_ref(),
                    endpoint,
                    usize::from(own_held),
                )
        };
        while Instant::now() < idle && started.elapsed() < Duration::from_secs(30 * 60) {
            if let Err(err) = self.client.stop.check() {
                self.client.stop.signal_stop();
                return Err(err);
            }
            if let Err(err) =
                check_network_protection(policy, protection, action, user_switched_wifi)
            {
                self.client.stop.signal_stop();
                return Err(err);
            }
            if !routes.has_primary() {
                // 主业务路由结束后先释放本会话自身的租约，再检查同对端是否仍有其他活跃业务共享物理链路。
                drop(primary_lease.take());
                if !has_shared(false) {
                    break;
                }
            }
            if routes.has_active_sockets() {
                idle = Instant::now() + IDLE;
            }
            if !introduced && started.elapsed() >= Duration::from_millis(1500) {
                routes.open_primary(session)?;
                introduced = true;
            }
            let Some(msg) = receive(session, &self.client.stop)? else {
                continue;
            };
            let Ok(packet) = decode_trans_packet(&msg) else {
                continue;
            };
            let active = match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    let Some(heartbeat) = physical(session, packet.payload)? else {
                        break;
                    };
                    heartbeat
                        && (services.renew_on_keepalive(&self.request.service_name)
                            || has_shared(primary_lease.is_some()))
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    let Some(frame) = decode_miconnect_frame(packet.payload)
                        .ok()
                        .and_then(|mc| mc.frame_v0)
                    else {
                        continue;
                    };
                    let mut handled = false;
                    for logical in frame.logi_conn_frames {
                        if !routes.control(session, &logical)? {
                            continue;
                        }
                        handled = true;
                        if !routes.has_primary() {
                            drop(primary_lease.take());
                            if !has_shared(false) {
                                return Ok(());
                            }
                        }
                        if !introduced && routes.has_primary() && logical.logi_conn_id == self.id {
                            routes.open_primary(session)?;
                            introduced = true;
                        }
                    }
                    handled
                }
                kind @ (TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2) => {
                    routes.payload(session, kind, packet.payload)?
                }
                _ => false,
            };
            if active {
                idle = Instant::now() + IDLE;
            }
        }
        drop(primary_lease);
        Ok(())
    }
}

/// 轮询主网络保护守卫并执行自动止损或速率退让；尊重用户手动切换新 Wi-Fi 绝不抢回旧网。
pub(super) fn check_network_protection(
    policy: &P2pPolicy,
    guard: &mut NetworkProtectionGuard,
    action: P2pAction,
    user_switched_wifi: &mut bool,
) -> anyhow::Result<()> {
    match policy.poll_network_protection(guard) {
        ProtectionVerdict::Healthy => Ok(()),
        ProtectionVerdict::ThrottleTransfer { factor_pct } => {
            policy
                .rate_coordinator()
                .notify_primary_quality_degraded(factor_pct);
            Ok(())
        }
        ProtectionVerdict::RespectUserWifiSwitch { .. } => {
            if !*user_switched_wifi {
                *user_switched_wifi = true;
                tracing::info!("检测到用户手动切换主 Wi-Fi，尊重用户换网并不尝试恢复旧网");
            }
            Ok(())
        }
        ProtectionVerdict::AbortAndRecover {
            anomaly,
            mark_unstable,
            attempt_restore_primary,
        } => {
            tracing::warn!(
                ?action,
                ?anomaly,
                mark_unstable,
                attempt_restore_primary,
                "主网络保护守卫触发止损，立即中止当前 P2P 会话"
            );
            if mark_unstable {
                policy.record_concurrent_session_unstable(action, anomaly);
            }
            anyhow::bail!("主网络保护触发止损 ({anomaly:?})，已中止 P2P 会话")
        }
    }
}

/// 在入组前验证端点，避免无效端口触发平台切网。
pub fn server_endpoint(config: &WifiP2pConfig) -> anyhow::Result<SocketAddr> {
    let server = config.kcp_server.as_ref().context("缺少 P2P KCP 端点")?;
    let port = u16::try_from(server.port).context("P2P KCP 端口超出范围")?;
    anyhow::ensure!(port != 0, "P2P KCP 端口为零");
    Ok(SocketAddr::new(server.ip_addr.trim().parse()?, port))
}

pub(super) fn receive(
    session: &mut XiaomiKcpSession,
    stop: &StopToken,
) -> anyhow::Result<Option<Vec<u8>>> {
    stop.check()?;
    let result = session.receive_message(Duration::from_millis(250));
    stop.check()?;
    match result {
        Ok(msg) => Ok(Some(msg)),
        Err(error) if is_kcp_timeout(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// None 表示对端断开，只有真实保活请求可按业务策略续期。
pub(super) fn physical(
    session: &mut XiaomiKcpSession,
    payload: &[u8],
) -> anyhow::Result<Option<bool>> {
    let frame = decode_miconnect_frame(payload)
        .ok()
        .and_then(|mc| mc.frame_v0?.phys_conn_frame?.frame);
    match frame {
        Some(phys_conn_frame::Frame::DisconnectRequest(_)) => Ok(None),
        Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)) => {
            anyhow::ensure!(
                response.result_code == 0,
                "对端拒绝 P2P 物理同步，状态码 {}",
                response.result_code
            );
            Ok(Some(false))
        }
        Some(phys_conn_frame::Frame::KeepAliveRequest(request)) => {
            let response = build_miconnect_physical_keep_alive_response(&request, unix_ms())?;
            session.send_message(&encode_trans_packet(
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                &response,
            )?)?;
            Ok(Some(true))
        }
        _ => Ok(Some(false)),
    }
}
