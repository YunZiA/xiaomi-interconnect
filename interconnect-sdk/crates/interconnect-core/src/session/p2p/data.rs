//! 主动开通的 P2P 数据通道。数据及控制连接共用入组租约，不能跨线程单独移交守卫。

use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{
        build_negotiation_request, finish_rpc_channel_with_mtu, is_kcp_timeout, new_channel_cipher,
        parse_negotiation_response_info, receive_encrypted_business_packet_with_cipher,
        send_encrypted_packet_with_cipher_and_mtu, unwrap_packet_bytes, wrap_packet_bytes,
        ChannelRpcClient, EncryptedChannelStream,
    },
    driver_api::{wifi_p2p::P2pAssociation, StopToken},
    errors::{SdkError, SdkErrorCode},
    netbus::session_registry::PluginRouteGuard,
    transport::p2p::{P2pProtectionWatchdog, TransferRateCoordinator},
    util::clock::unix_ms,
    wire::{
        kcp::{XiaomiKcpSession, XIAOMI_KCP_STREAM_HIGH_WATERMARK},
        netbus_frame::{
            build_miconnect_physical_keep_alive_request, PhysConnKeepAliveRequestFrame,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use std::{
    net::SocketAddr,
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};

pub(super) struct ActiveRoute {
    pub local: u8,
    pub id: u32,
    pub keys: Option<DirectionalD2dKeys>,
}

/// 在业务读取结束前保持控制连接和入组关联。结束时按看门狗、数据、控制、网络的顺序释放，
/// 确保释放底层无线关联前已停止后台主网巡检，避免拆网瞬态被误判为异常掉线。
pub struct P2pDataChannel {
    _watchdog: Option<P2pProtectionWatchdog>,
    data: XiaomiKcpSession,
    control: XiaomiKcpSession,
    _association: P2pAssociation,
    route: ActiveRoute,
    stop: StopToken,
    key: [u8; 32],
    cipher: aes_gcm::Aes256Gcm,
    fallback: aes_gcm::Aes256Gcm,
    max_fragment_plaintext_len: usize,
    rate_coordinator: Option<Arc<TransferRateCoordinator>>,
}

impl P2pDataChannel {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn negotiate(
        control: XiaomiKcpSession,
        association: P2pAssociation,
        route: ActiveRoute,
        stop: StopToken,
        channel: &ChannelRpcClient,
        address: SocketAddr,
        id: u32,
        timeout: Duration,
        mut check: impl FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        check()?;
        // 多网卡环境优先沿控制连接已验证可达的源地址建链。
        let mut data = control
            .local_addr()
            .ok()
            .filter(|local| !local.ip().is_unspecified() && local.is_ipv4() == address.is_ipv4())
            .and_then(|local| {
                XiaomiKcpSession::bind_and_connect(SocketAddr::new(local.ip(), 0), address).ok()
            })
            .map(Ok)
            .unwrap_or_else(|| XiaomiKcpSession::connect(address))?;
        data.send_message(&build_negotiation_request(id))?;
        let deadline = Instant::now() + timeout;
        let negotiated = loop {
            check()?;
            anyhow::ensure!(Instant::now() < deadline, SdkError::new(SdkErrorCode::Timeout, "P2P 数据通道协商超时"));
            match data.receive_message(Duration::from_millis(100)) {
                Ok(reply) => break parse_negotiation_response_info(&reply, id)?,
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            }
        };
        check()?;
        let key = channel.transport_key();
        Ok(Self {
            _watchdog: None,
            data,
            control,
            _association: association,
            route,
            stop,
            key,
            cipher: new_channel_cipher(&key),
            fallback: new_channel_cipher(&channel.user_security_key()),
            max_fragment_plaintext_len: negotiated.max_fragment_plaintext_len(),
            rate_coordinator: None,
        })
    }

    /// 挂载运行期后台主网巡检看门狗与跨业务速率协调器。
    pub(super) fn attach_protection(
        &mut self,
        watchdog: P2pProtectionWatchdog,
        rate_coordinator: Arc<TransferRateCoordinator>,
    ) {
        self._watchdog = Some(watchdog);
        self.rate_coordinator = Some(rate_coordinator);
    }

    /// 借用数据线路期间仍持有原控制连接、后台巡检和网络租约。
    pub fn stream(&mut self) -> EncryptedChannelStream<'_> {
        EncryptedChannelStream::new(&mut self.data, self.key)
            .with_max_fragment_plaintext_len(self.max_fragment_plaintext_len)
            .with_transport_liveness(self.stop.clone(), Arc::new(AtomicBool::new(true)))
            .with_rate_coordinator(self.rate_coordinator.clone())
    }

    pub fn send_rpc(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        self.stop.check()?;
        send_encrypted_packet_with_cipher_and_mtu(
            &mut self.data,
            &self.cipher,
            &wrap_packet_bytes(payload)?,
            self.max_fragment_plaintext_len,
        )
    }

    pub fn flush(&mut self, timeout: Duration) -> anyhow::Result<()> {
        self.data.wait_send_drained(timeout)
    }

    /// 推进物理保活并提交当前路由的待发消息。heartbeat 仅控制本机主动心跳。
    pub fn poll_rpc(
        &mut self,
        sender: &PluginRouteGuard,
        heartbeat: bool,
        timeout: Duration,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.poll_rpc_observed(sender, heartbeat, timeout, |_, _| {})
    }

    /// 同步报告邮箱中每个业务包的本地提交结果，不代表对端已经处理。
    pub fn poll_rpc_observed(
        &mut self,
        sender: &PluginRouteGuard,
        heartbeat: bool,
        timeout: Duration,
        on_send_result: impl Fn(&[u8], bool),
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.stop.check()?;
        for msg in self.control.poll_messages()? {
            if let Ok(packet) = decode_trans_packet(&msg) {
                if packet.data_type == TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                    anyhow::ensure!(
                        super::inbound::physical(&mut self.control, packet.payload)?.is_some(),
                        "对端断开 P2P 控制连接"
                    );
                } else if packet.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    if let Some(keys) = &self.route.keys {
                        anyhow::ensure!(
                            crate::transport::p2p::confirmation_message_keeps_route_alive(
                                &msg,
                                keys,
                                self.route.local,
                                self.route.id,
                            ),
                            "对端关闭 P2P 业务路由"
                        );
                    }
                }
            }
        }
        if heartbeat {
            let frame =
                build_miconnect_physical_keep_alive_request(PhysConnKeepAliveRequestFrame {
                    timestamp_ms: unix_ms(),
                    heartbeat_flags: 1,
                    ..Default::default()
                })?;
            self.control.send_message(&encode_trans_packet(
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                &frame,
            )?)?;
        }
        for delivery in sender.claim_pending() {
            if !sender.is_current() {
                return Ok(None);
            }
            delivery.submit_with(|bytes| {
                let result = self.send_rpc(bytes);
                on_send_result(bytes, result.is_ok());
                result
            })?;
        }
        if self.data.pending_send_segments() > XIAOMI_KCP_STREAM_HIGH_WATERMARK {
            let _ = self
                .data
                .wait_send_below(XIAOMI_KCP_STREAM_HIGH_WATERMARK, Duration::from_millis(10));
        }
        match receive_encrypted_business_packet_with_cipher(
            &mut self.data,
            &self.cipher,
            Some(&self.fallback),
            timeout,
        ) {
            Ok(packet) if sender.is_current() && !self.stop.is_stopped() => Ok(Some(
                unwrap_packet_bytes(&packet).unwrap_or(&packet).to_vec(),
            )),
            Ok(_) => Ok(None),
            Err(error) if is_kcp_timeout(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 仅在本代次仍有效时提交关闭前剩余的业务消息。
    pub fn finish_rpc(&mut self, sender: &PluginRouteGuard) -> anyhow::Result<()> {
        self.stop.check()?;
        finish_rpc_channel_with_mtu(
            &mut self.data,
            &self.key,
            sender,
            self.max_fragment_plaintext_len,
        )
    }
}
