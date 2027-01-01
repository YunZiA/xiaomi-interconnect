//! 本地 Autonomous GO（P2P 服务端）控制会话。
//!
//! 持有本地建组守卫与 KCP 监听器，完成对端入站控制连接、物理同步与 `ClientIntroduction`
//! 握手后，直接复用 `inbound::Upgrade::serve_introduced` 承接数据通道协商；退出时释放 GO 守卫。

use super::inbound::{check_network_protection, physical, receive, P2pClient, Upgrade};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    domain::peer::PeerIdentity,
    driver_api::wifi_p2p::P2pAction,
    transport::p2p::{NetworkProtectionGuard, P2P_MEDIUM_TYPE},
    util::clock::unix_ms,
    wire::{
        kcp::{XiaomiKcpListener, XiaomiKcpSession},
        logical_channel::{decode_protocol_logical_frame, encode_logical_transport_packet},
        netbus_frame::{
            build_miconnect_physical_sync_response, decode_miconnect_frame,
            logi_conn_inner_frame::Frame, phys_conn_frame, upgrade_inner_frame, DeviceInfo,
            LogiConnClientIntroductionAckFrame, LogiConnRequestFrame, LogiConnUpgradeFrame,
            NetworkInfo, OptionalBool, PhysConnSyncDeviceInfoResponseFrame, WifiCapabilites,
            WifiP2pConfig, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use std::{
    io::ErrorKind,
    sync::mpsc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// 等待手机关联本地 Autonomous GO 并连入 KCP 控制端口的最大时长。
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(18);
/// KCP 控制连接建立后等待物理同步与 `ClientIntroduction` 握手完成的最大时长。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 跨线程持有本地 Autonomous GO 生命周期守卫的句柄。
///
/// 原生 `P2pJoinGuard` 具有线程亲和性（非 `Send`），因此由建组线程驻留持有 `P2pHostedGroup`；
/// 当本句柄被丢弃时通知驻留线程同步释放并回收虚拟网卡资源。
pub(crate) struct LocalP2pGoGuard {
    release_tx: Option<mpsc::Sender<()>>,
    holder: Option<JoinHandle<()>>,
}

impl LocalP2pGoGuard {
    pub(crate) fn new(release_tx: mpsc::Sender<()>, holder: Option<JoinHandle<()>>) -> Self {
        Self {
            release_tx: Some(release_tx),
            holder,
        }
    }
}

impl crate::driver_api::wifi_p2p::P2pJoinGuard for LocalP2pGoGuard {}

impl Drop for LocalP2pGoGuard {
    fn drop(&mut self) {
        drop(self.release_tx.take());
        if let Some(holder) = self.holder.take() {
            let _ = holder.join();
        }
    }
}

/// 面向出站 BLE 协商的本地 Autonomous GO 预备句柄（`Send`，可跨异步 `.await` 持有）。
///
/// 底层 `!Send` 的 `P2pHostedGroup` 由专用建组线程驻留持有；当本句柄或其移交后的
/// `P2pDataChannel` 释放时，通过 `LocalP2pGoGuard` 同步通知驻留线程回收虚拟网卡与 MCC 限速状态。
pub struct PreparedOutboundLocalGo {
    pub(super) server_available: LogiConnUpgradeFrame,
    pub(super) local_addr: std::net::Ipv4Addr,
    pub(super) interface: crate::driver_api::wifi_p2p::NetworkInterfaceId,
    pub(super) listener: XiaomiKcpListener,
    pub(super) go_guard: LocalP2pGoGuard,
}

impl PreparedOutboundLocalGo {
    /// 按策略与信道规划在后台线程建立本地 Autonomous GO 并绑定 KCP 监听端口，返回可跨线程传递的句柄。
    pub fn prepare(
        policy: &crate::transport::p2p::P2pPolicy,
        service_name: &str,
        peer_on_lan: bool,
        peer_query: Option<&crate::wire::netbus_frame::LogiConnServerQueryFrame>,
        local_device_type: u32,
        stop: &crate::driver_api::StopToken,
    ) -> anyhow::Result<Self> {
        use std::net::{IpAddr, SocketAddr};

        stop.check()?;
        let p2p = policy.clone();
        let service = service_name.to_owned();
        let peer_query = peer_query.cloned();
        let prep_stop = p2p.register_active_p2p_session(stop);
        let peer_freq = peer_query
            .as_ref()
            .and_then(|q| q.client_config.as_ref())
            .map(|c| c.frequency)
            .filter(|&f| f >= 2400);
        let (tx, rx) = mpsc::channel();
        let holder = std::thread::Builder::new()
            .name("xiaomi-p2p-outbound-go".into())
            .spawn(move || {
                let outcome = (|| -> anyhow::Result<(
                    crate::driver_api::wifi_p2p::P2pHostedGroup,
                    LogiConnUpgradeFrame,
                    std::net::Ipv4Addr,
                    crate::driver_api::wifi_p2p::NetworkInterfaceId,
                    XiaomiKcpListener,
                    mpsc::Sender<()>,
                    mpsc::Receiver<()>,
                )> {
                    let hosted =
                        p2p.host_for_service(&service, peer_on_lan, peer_freq, &prep_stop)?;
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
                        peer_query.as_ref(),
                        &hosted,
                        kcp_port,
                        local_device_type,
                    );
                    let local_addr = hosted.local_addr;
                    let interface = hosted.interface.clone();
                    let (release_tx, release_rx) = mpsc::channel();
                    Ok((
                        hosted,
                        server_available,
                        local_addr,
                        interface,
                        listener,
                        release_tx,
                        release_rx,
                    ))
                })();
                match outcome {
                    Ok((
                        hosted,
                        server_available,
                        local_addr,
                        interface,
                        listener,
                        release_tx,
                        release_rx,
                    )) => {
                        if tx
                            .send(Ok((
                                server_available,
                                local_addr,
                                interface,
                                listener,
                                release_tx,
                            )))
                            .is_ok()
                        {
                            let _ = release_rx.recv();
                        }
                        drop(hosted);
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                    }
                }
            })?;

        match rx.recv() {
            Ok(Ok((server_available, local_addr, interface, listener, release_tx))) => Ok(Self {
                server_available,
                local_addr,
                interface,
                listener,
                go_guard: LocalP2pGoGuard::new(release_tx, Some(holder)),
            }),
            Ok(Err(err)) => {
                let _ = holder.join();
                Err(err)
            }
            Err(_) => {
                let _ = holder.join();
                anyhow::bail!("出站本地 Autonomous GO 建组线程意外退出")
            }
        }
    }

    /// 返回应通过 BLE GATT 发送给对端手机的 `ServerAvailable` 升级帧。
    pub fn server_available(&self) -> &LogiConnUpgradeFrame {
        &self.server_available
    }

    /// 返回本地 Autonomous GO 虚拟网卡绑定的私网 IPv4 地址。
    pub fn local_addr(&self) -> std::net::Ipv4Addr {
        self.local_addr
    }
}

/// 由已认证 WLAN 子路由移交的本地 Autonomous GO P2P 服务端升级参数。
pub(crate) struct WlanP2pServerUpgradeRun {
    pub client: P2pClient,
    pub listener: XiaomiKcpListener,
    pub go_guard: LocalP2pGoGuard,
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
}

/// 本地 Autonomous GO P2P 服务端协议状态机。
pub(crate) struct P2pServerSession {
    upgrade: Upgrade,
    listener: XiaomiKcpListener,
    _go_guard: LocalP2pGoGuard,
}

/// 同步执行由已认证 WLAN 会话移交的本地 Autonomous GO 服务端升级，退出时自动释放 GO 守卫。
pub(crate) fn run_wlan_server_upgrade(mut run: WlanP2pServerUpgradeRun) -> anyhow::Result<()> {
    run.client.stop = run.client.policy.register_active_p2p_session(&run.client.stop);
    run.client.stop.check()?;
    let session = P2pServerSession {
        upgrade: Upgrade {
            client: run.client,
            config: WifiP2pConfig::default(),
            p2p_required_on_lan: false,
            wire_service: run.request.service_name.clone(),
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
            role_pair_type: 1,
        },
        listener: run.listener,
        _go_guard: run.go_guard,
    };
    session.run()
}

impl P2pServerSession {
    fn run(mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.upgrade.local_device_type != 0, "直连缺少本机认证设备类型");
        let mut protection = self
            .upgrade
            .client
            .policy
            .begin_network_protection_for(P2pAction::HostAutonomousGo);
        let mut user_switched_wifi = false;
        let handshake = self.upgrade.client.policy.begin_p2p_handshake();
        let mut session = self.accept_control_session(&mut protection, &mut user_switched_wifi)?;
        let peer_p2p_endpoint = session.peer_addr()?;
        let primary_lease = self.upgrade.peer.as_ref().map(|peer| {
            self.upgrade
                .client
                .policy
                .acquire_peer_link_lease(peer.short_id, peer_p2p_endpoint)
        });
        let handshake_started = Instant::now();
        self.complete_client_introduction(&mut session, &mut protection, &mut user_switched_wifi)
            .inspect_err(|_| {
                tracing::warn!(
                    elapsed_ms = handshake_started.elapsed().as_millis() as u64,
                    "GO 握手：ClientIntroduction 阶段失败"
                );
            })?;
        tracing::info!(
            elapsed_ms = handshake_started.elapsed().as_millis() as u64,
            "GO 握手：已回复 ClientIntroductionAck，开始业务会话"
        );
        drop(handshake);
        let result = self.upgrade.serve_introduced_protected(
            &mut session,
            peer_p2p_endpoint,
            true,
            P2pAction::HostAutonomousGo,
            &mut protection,
            &mut user_switched_wifi,
            primary_lease,
        );
        if result.is_ok() {
            check_network_protection(
                &self.upgrade.client.policy,
                &mut protection,
                P2pAction::HostAutonomousGo,
                &mut user_switched_wifi,
            )?;
            if !user_switched_wifi {
                self.upgrade
                    .client
                    .policy
                    .record_concurrent_session_verified(P2pAction::HostAutonomousGo);
            }
        }
        result
    }

    fn accept_control_session(
        &mut self,
        protection: &mut NetworkProtectionGuard,
        user_switched_wifi: &mut bool,
    ) -> anyhow::Result<XiaomiKcpSession> {
        let stop = &self.upgrade.client.stop;
        let started = Instant::now();
        let deadline = started + ACCEPT_TIMEOUT;
        let mut polls = 0u64;
        let mut protection_time = Duration::ZERO;
        tracing::info!("GO 接入：开始等待 KCP 控制连接");
        while Instant::now() < deadline {
            stop.check().inspect_err(|_| tracing::warn!("GO 接入：等待期间收到取消信号"))?;
            let poll_started = Instant::now();
            check_network_protection(
                &self.upgrade.client.policy,
                protection,
                P2pAction::HostAutonomousGo,
                user_switched_wifi,
            )
            .inspect_err(|_| tracing::warn!("GO 接入：主网保护检查失败"))?;
            protection_time += poll_started.elapsed();
            polls += 1;
            tracing::debug!(
                count = polls,
                elapsed_ms = protection_time.as_millis() as u64,
                "GO 接入：主网保护轮询次数与累计耗时"
            );
            let slice = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(250));
            match self.listener.accept_next(slice) {
                Ok(session) => {
                    tracing::info!(
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        count = polls,
                        "GO 接入：KCP 控制连接已接受"
                    );
                    return Ok(session);
                }
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::TimedOut) => {}
                Err(error) => {
                    tracing::warn!(
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        status = error.downcast_ref::<std::io::Error>().and_then(|io| io.raw_os_error()),
                        "GO 接入：KCP 监听器返回非超时错误"
                    );
                    return Err(error);
                }
            }
        }
        tracing::warn!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            count = polls,
            "GO 接入：等待 KCP 控制连接超时"
        );
        anyhow::bail!("等待对端接入本地 Autonomous GO KCP 控制端口超时")
    }

    fn complete_client_introduction(
        &mut self,
        session: &mut XiaomiKcpSession,
        protection: &mut NetworkProtectionGuard,
        user_switched_wifi: &mut bool,
    ) -> anyhow::Result<()> {
        let stop = &self.upgrade.client.stop;
        let started = Instant::now();
        let deadline = started + HANDSHAKE_TIMEOUT;
        let mut received = 0u64;
        while Instant::now() < deadline {
            check_network_protection(
                &self.upgrade.client.policy,
                protection,
                P2pAction::HostAutonomousGo,
                user_switched_wifi,
            )?;
            let Some(msg) = receive(session, stop)
                .inspect_err(|_| tracing::warn!("GO 握手：读取控制消息失败"))? else {
                continue;
            };
            received += 1;
            if received == 1 {
                tracing::debug!(
                    bytes = msg.len() as u64,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "GO 握手：收到首条 KCP 控制消息"
                );
            }
            let Ok(packet) = decode_trans_packet(&msg) else {
                tracing::debug!("GO 握手：传输帧解码失败");
                continue;
            };
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    let frame = decode_miconnect_frame(packet.payload)
                        .ok()
                        .and_then(|mc| mc.frame_v0?.phys_conn_frame?.frame);
                    match frame {
                        Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(_)) => {
                            self.send_physical_sync_response(session)
                                .inspect_err(|_| tracing::warn!("GO 握手：设备同步应答发送失败"))?;
                            tracing::debug!("GO 握手：已回复设备同步请求");
                        }
                        _ => {
                            anyhow::ensure!(
                                physical(session, packet.payload)?.is_some(),
                                "对端在本地 Autonomous GO 握手阶段断开物理连接"
                            );
                        }
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    let Some(outer) = decode_miconnect_frame(packet.payload)
                        .ok()
                        .and_then(|mc| mc.frame_v0)
                    else {
                        continue;
                    };
                    for logical in outer.logi_conn_frames {
                        if logical.logi_conn_id != self.upgrade.id {
                            continue;
                        }
                        if !logical.encrypt {
                            tracing::warn!("GO 握手：收到未加密的逻辑帧");
                            anyhow::bail!("拒绝未加密的 P2P ClientIntroduction 帧");
                        }
                        let inner = decode_protocol_logical_frame(&logical, Some(&self.upgrade.keys))
                            .inspect_err(|_| tracing::warn!("GO 握手：加密逻辑帧解码失败"))?;
                        if matches!(inner.frame, Some(Frame::Disconnect(_))) {
                            tracing::warn!("GO 握手：对端主动断开逻辑路由");
                            anyhow::bail!("对端在 P2P 引入阶段主动断开逻辑路由");
                        }
                        let is_intro = inner
                            .upgrade
                            .as_ref()
                            .and_then(|u| u.client_introduction.as_ref())
                            .is_some();
                        if !is_intro {
                            continue;
                        }
                        anyhow::ensure!(
                            inner.frame.is_none()
                                || matches!(inner.frame, Some(Frame::ResponseAck(_))),
                            "P2P ClientIntroduction 携带了不支持的控制帧类型"
                        );
                        if let Ok(remote) = u8::try_from(logical.local_id) {
                            if remote != 0 {
                                self.upgrade.peer_id = remote;
                            }
                        }
                        tracing::debug!("GO 握手：收到 ClientIntroduction");
                        self.send_client_introduction_ack(session)
                            .inspect_err(|_| tracing::warn!("GO 握手：ClientIntroductionAck 发送失败"))?;
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        tracing::warn!(
            count = received,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "GO 握手：等待 ClientIntroduction 超时"
        );
        anyhow::bail!("等待对端 P2P ClientIntroduction 握手超时")
    }

    fn send_physical_sync_response(&self, session: &mut XiaomiKcpSession) -> anyhow::Result<()> {
        let capabilities = self.upgrade.client.policy.wifi_capabilities(Some(false));
        let hash = if self.upgrade.uid.is_empty() {
            String::new()
        } else {
            hex::encode_upper(crate::identity::profile::account_hash_for_uid(
                &self.upgrade.uid,
            ))
        };
        let response = build_miconnect_physical_sync_response(
            1,
            PhysConnSyncDeviceInfoResponseFrame {
                timestamp_ms: unix_ms(),
                device_info: Some(DeviceInfo {
                    device_id: self.upgrade.short_id.clone(),
                    device_name: self.upgrade.name.clone(),
                    device_type: self.upgrade.local_device_type,
                    has_temp_device_id: !hash.is_empty(),
                    temp_device_id: hash,
                    wifi_capabilities: Some(WifiCapabilites {
                        value: capabilities,
                    }),
                    ..Default::default()
                }),
                local_medium_type: P2P_MEDIUM_TYPE,
                result_code: 0,
                network_infos: vec![NetworkInfo {
                    medium_type: P2P_MEDIUM_TYPE,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: true }),
                }],
                ..Default::default()
            },
        )?;
        session.send_message(&encode_trans_packet(
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
            &response,
        )?)
    }

    fn send_client_introduction_ack(&self, session: &mut XiaomiKcpSession) -> anyhow::Result<()> {
        let ack = LogiConnUpgradeFrame {
            frame_type: 4,
            server_available: None,
            server_query: None,
            client_introduction: None,
            client_introduction_ack: Some(LogiConnClientIntroductionAckFrame {
                device_id: self.upgrade.short_id.clone(),
            }),
        };
        session.send_message(&encode_logical_transport_packet(
            self.upgrade.local_id,
            self.upgrade.peer_id,
            self.upgrade.id,
            &upgrade_inner_frame(ack),
            Some(&self.upgrade.keys),
        )?)
    }
}
