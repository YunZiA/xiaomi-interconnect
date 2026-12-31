//! 局域网投屏必须通过 SDK 的认证根线路和已注册的 cast RPC；此处不建立物理 KCP 连接。

use super::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_TRUST_LEVEL, MIRROR_DATA_STARTUP_TIMEOUT, Runtime,
};
use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
use crate::host::device_profile::Business;
use crate::services::mirror::protocol::{MirrorCastMessage, ProtoScreenAction};
use crate::services::mirror::session::CastSessionState;
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        ConnectionTaskState, DeliveryState, InterconnectEngine, MediumKind,
        protocol::peer::{PeerIdentity, ShortDeviceId},
    },
};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

impl Runtime {
    pub(super) fn check_native_mirror_run(&self, stop: &StopToken) -> anyhow::Result<()> {
        stop.check()?;
        anyhow::ensure!(
            !self.is_closed() && self.effective_mirror_relay_enabled(),
            "投屏已停止"
        );
        Ok(())
    }

    /// 返回当前已就绪且端点仍在活动网卡子网内的 WLAN MessageCenter 认证对端。
    pub(super) fn ready_native_mirror_peer(
        &self,
        device: &DiscoveredXiaomiDevice,
        pin: Option<ShortDeviceId>,
    ) -> Option<PeerIdentity> {
        let selected = pin.or_else(|| self.resolve_business_peer(Business::Mirror, &device.device_id));
        let interfaces = crate::platform::net_interfaces::ipv4_interfaces().unwrap_or_default();
        self.business_engine(Business::Mirror)?
            .snapshot()
            .message_center_peers
            .into_iter()
            .find(|entry| {
                entry.medium == MediumKind::Wlan
                    && selected == Some(entry.peer.short_id)
                    && entry.peer.endpoint.is_none_or(|endpoint| {
                        crate::continuity::transport::p2p::is_on_active_local_subnet(
                            endpoint,
                            &interfaces,
                        )
                    })
            })
            .map(|entry| entry.peer)
    }

    /// 优先查找当前已认证根线路；仅通过原生 SDK 拨号并等待真实 WLAN MessageCenter 就绪。
    pub(super) fn wait_native_mirror_peer(
        &self,
        device: &DiscoveredXiaomiDevice,
        pin: Option<ShortDeviceId>,
        endpoint: Option<SocketAddr>,
        ble_refreshed: bool,
        stop: &StopToken,
    ) -> anyhow::Result<PeerIdentity> {
        self.check_native_mirror_run(stop)?;
        if let Some(peer) = self.ready_native_mirror_peer(device, pin) {
            return Ok(peer);
        }
        let engine = self.business_engine(Business::Mirror)
            .ok_or_else(|| anyhow::anyhow!("投屏身份未就绪"))?;
        let task = if ble_refreshed {
            anyhow::ensure!(self.owns_business(Business::Mirror), "副身份不能通过蓝牙协商投屏");
            // BLE 协商所得新端点只能使用已经有可信证书归属的实际对端拨号。
            let id = pin
                .or_else(|| self.resolve_business_peer(Business::Mirror, &device.device_id))
                .ok_or_else(|| anyhow::anyhow!("BLE 刷新的 LAN 端点缺少已认证对端身份"))?;
            engine.connect_verified_endpoint(
                id,
                endpoint.ok_or_else(|| anyhow::anyhow!("缺少 BLE 刷新的 LAN 端点"))?,
            )?
        } else {
            match engine.connect_discovered_peer_with_pin(&device.device_id, pin) {
                Ok(task) => task,
                Err(error) => {
                    if !crate::runtime::sdk_errors::permits_cached_endpoint(error.code()) {
                        return Err(error.into());
                    }
                    let id = pin.ok_or(error)?;
                    engine.connect_verified_endpoint(id, endpoint.ok_or_else(|| anyhow::anyhow!("缺少可信 WLAN 端点"))?)?
                }
            }
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let result = (|| -> anyhow::Result<PeerIdentity> {
            while Instant::now() < deadline {
                self.check_native_mirror_run(stop)?;
                let snapshot = task.wait_ready(Duration::from_millis(100));
                if snapshot.state == ConnectionTaskState::Ready {
                    return snapshot.peer.ok_or_else(|| anyhow::anyhow!("SDK 连接未提供认证身份"));
                }
                if snapshot.state.is_terminal() {
                    anyhow::bail!("SDK WLAN 投屏连接结束: {:?}", snapshot.failure);
                }
            }
            anyhow::bail!("等待 SDK WLAN 投屏认证根线路就绪超时")
        })();
        if result.is_err() { task.cancel(); }
        result
    }
}

/// 原生 WLAN 投屏开屏信令的等待结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeMirrorOpenOutcome {
    /// 媒体会话已进入 `Streaming` 或 `Paused`。
    Ready,
    /// 本机用户取消、运行代次停止或通道被本机新操作替换。
    Cancelled,
    /// 尚未进入媒体播放，对端或底层传输便关闭了 `cast` 信令通道。
    PeerClosedBeforeMedia,
}

/// 等待手机重试期间可能断开并重连。相同短标识不足以把接管请求交给另一张证书。
fn has_authenticated_wlan_peer(engine: &InterconnectEngine, peer: &PeerIdentity) -> bool {
    engine.snapshot().message_center_peers.iter().any(|entry| {
        entry.medium == MediumKind::Wlan
            && entry.peer.short_id == peer.short_id
            && entry.peer.cert_did == peer.cert_did
    })
}

/// 绑定到单次同网反向接管工作者生命周期的 RAII 守卫，退出时仅清理自身代次占位。
struct TakeoverWorkerGuard {
    generation: std::sync::Arc<crate::runtime::sync::ServiceGeneration>,
    peer_id: ShortDeviceId,
    worker_id: u64,
}

impl TakeoverWorkerGuard {
    fn mark_settled(&self) {
        self.generation.sessions.with(|sessions| {
            if let Some(entry) = sessions.lan_cast_takeover.get_mut(&self.peer_id) {
                if entry.active_worker_id == Some(self.worker_id) {
                    entry.last_settled_at = Some(Instant::now());
                }
            }
        });
    }
}

impl Drop for TakeoverWorkerGuard {
    fn drop(&mut self) {
        self.generation.sessions.with(|sessions| {
            if let Some(entry) = sessions.lan_cast_takeover.get_mut(&self.peer_id) {
                if entry.active_worker_id == Some(self.worker_id) {
                    entry.active_worker_id = None;
                }
            }
        });
    }
}

/// 单次原生 WLAN 投屏开屏尝试的内部结果，区分已进入后续阶段与未应答握手超时。
enum MirrorCastAttemptOutcome {
    /// 媒体启动流程已收敛（就绪、本机取消或出流前对端拆链）。
    Finished(NativeMirrorOpenOutcome),
    /// 首次出站子路由在尚未提交且租约从未建立前交付超时，可安全回收并最多重开一次。
    UnansweredHandshakeTimeout(anyhow::Error),
}

impl Runtime {
    /// 跟踪本次开通请求直至媒体启动或操作撤销。提交传输层成功不代表手机接受请求。
    /// 一旦发送业务开通请求，失败不得再通过另一介质重复发送。
    pub(super) fn open_native_mirror_cast(
        &self,
        peer: &PeerIdentity,
        stop: &std::sync::Arc<StopToken>,
    ) -> anyhow::Result<()> {
        self.open_native_mirror_cast_outcome(peer, stop).map(|_| ())
    }

    /// 跟踪原生 WLAN 投屏开屏请求，区分媒体就绪、本机取消与出流前对端拆链。
    /// 首次出站子路由若在尚未提交且租约未建立前 4 秒内无应答（例如扫码登录后手机端 `DevRepo` 仍在收敛），
    /// 会立即回收悬空路由并在 120ms 后最多干净重开一次；一旦已提交或租约曾建立则绝不重试。
    pub(super) fn open_native_mirror_cast_outcome(
        &self,
        peer: &PeerIdentity,
        stop: &std::sync::Arc<StopToken>,
    ) -> anyhow::Result<NativeMirrorOpenOutcome> {
        const FIRST_CAST_DELIVERY_TIMEOUT: Duration = Duration::from_secs(4);
        const SECOND_CAST_DELIVERY_TIMEOUT: Duration = Duration::from_secs(8);
        const REAP_WAIT: Duration = Duration::from_millis(120);

        let engine = self.business_engine(Business::Mirror)
            .ok_or_else(|| anyhow::anyhow!("投屏身份未就绪"))?;
        match self.open_native_mirror_cast_attempt(
            &engine,
            peer,
            stop,
            FIRST_CAST_DELIVERY_TIMEOUT,
            || false,
        )? {
            MirrorCastAttemptOutcome::Finished(outcome) => Ok(outcome),
            MirrorCastAttemptOutcome::UnansweredHandshakeTimeout(first_err) => {
                if stop.is_stopped() || self.check_native_mirror_run(stop).is_err() {
                    return Err(first_err);
                }
                tracing::info!(
                    peer = %peer.short_id,
                    "首次投屏出站子路由在 4 秒内未获应答，回收悬空路由后干净重开一次"
                );
                // 短暂等待 WlanRpcSession 的 5ms 轮询循环回收已关闭的未应答路由并发送 Disconnect。
                let reap_deadline = Instant::now() + REAP_WAIT;
                while Instant::now() < reap_deadline {
                    if stop.is_stopped() || self.check_native_mirror_run(stop).is_err() {
                        return Err(first_err);
                    }
                    std::thread::sleep(
                        Duration::from_millis(20)
                            .min(reap_deadline.saturating_duration_since(Instant::now())),
                    );
                }
                match self.open_native_mirror_cast_attempt(
                    &engine,
                    peer,
                    stop,
                    SECOND_CAST_DELIVERY_TIMEOUT,
                    || false,
                )? {
                    MirrorCastAttemptOutcome::Finished(outcome) => Ok(outcome),
                    MirrorCastAttemptOutcome::UnansweredHandshakeTimeout(second_err) => {
                        Err(second_err)
                    }
                }
            }
        }
    }

    /// 跟踪原生 WLAN 投屏开屏请求，支持自定义子路由交付期限与提前中止条件。
    /// 只要交付未成功（超时、提前中止或取消）且租约从未建立，一律主动关闭未应答的出站租约，避免悬空等待 30 秒。
    fn open_native_mirror_cast_with_options(
        &self,
        engine: &InterconnectEngine,
        peer: &PeerIdentity,
        stop: &std::sync::Arc<StopToken>,
        delivery_timeout: Duration,
        abort_delivery: impl Fn() -> bool,
    ) -> anyhow::Result<NativeMirrorOpenOutcome> {
        match self.open_native_mirror_cast_attempt(engine, peer, stop, delivery_timeout, abort_delivery)? {
            MirrorCastAttemptOutcome::Finished(outcome) => Ok(outcome),
            MirrorCastAttemptOutcome::UnansweredHandshakeTimeout(err) => Err(err),
        }
    }

    fn open_native_mirror_cast_attempt(
        &self,
        engine: &InterconnectEngine,
        peer: &PeerIdentity,
        stop: &std::sync::Arc<StopToken>,
        delivery_timeout: Duration,
        abort_delivery: impl Fn() -> bool,
    ) -> anyhow::Result<MirrorCastAttemptOutcome> {
        self.check_native_mirror_run(stop)?;
        self.plugin_host.cast.bind_operation_alias(stop, &peer.short_id.to_string());
        if let Some(endpoint) = peer.endpoint { self.plugin_host.cast.bind_operation_alias(stop, &endpoint.ip().to_string()); }
        let routes = engine.routing_handle()
            .ok_or_else(|| anyhow::anyhow!("SDK 投屏代次已停止"))?;
        stop.check()?;
        let service = MIRROR_CAST_FULL_SERVICE_NAME;
        self.plugin_host
            .mirror_cast
            .arm_auto_unlock(&peer.short_id.to_string());
        let payload = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            crate::host::clock::unix_ms().max(1),
            0,
            0,
            0,
        ))
        .encode();
        // 业务请求与当前认证数据通道解耦：已有租约直接入队，未建立才协商，不拆掉手机主动建立的可用通道。
        let (sender, receipt) = routes.send_or_open_with_receipt(
            peer.short_id,
            service,
            payload,
            Some(MIRROR_CAST_TRUST_LEVEL),
        )?;
        let deadline = Instant::now() + delivery_timeout;
        let mut delivery_timed_out = false;
        let result = (|| -> anyhow::Result<()> {
            while Instant::now() < deadline {
                self.check_native_mirror_run(stop)?;
                let delivery = receipt.wait_terminal(Duration::from_millis(50));
                match delivery.state {
                    DeliveryState::Submitted => return Ok(()),
                    DeliveryState::NotSent => {
                        let channel = sender.snapshot();
                        anyhow::bail!("SDK 投屏信令未发送: {:?}，通道状态 {:?}，状态码 {:?}，原因 {:?}",
                            delivery.failure, channel.state, channel.wire_status, channel.detail);
                    }
                    DeliveryState::OutcomeUnknown => anyhow::bail!("SDK 投屏信令交付结果未知: {:?}", delivery.failure),
                    DeliveryState::Queued | DeliveryState::Claimed => {
                        if abort_delivery() {
                            anyhow::bail!("收到新一轮同网 52020 试探，中止未应答的旧接管子路由");
                        }
                    }
                }
            }
            delivery_timed_out = true;
            anyhow::bail!("等待 SDK 投屏信令交付超时")
        })();
        // 无论超时、提前中止还是本机取消，只要交付失败就撤销队列中指令；
        // 若租约从未进入已建立状态，必须立即关闭以便 WlanRpcSession 下一轮立即回收。
        if let Err(err) = result {
            receipt.cancel_queued();
            let was_established = sender.was_established();
            if !was_established {
                sender.close();
            }
            if delivery_timed_out && !was_established {
                return Ok(MirrorCastAttemptOutcome::UnansweredHandshakeTimeout(err));
            }
            return Err(err);
        }
        tracing::info!("电脑主动投屏信令已提交 WLAN，等待本次媒体就绪");

        let classify_pre_media_exit = || {
            if matches!(
                sender.snapshot().close_reason,
                Some(
                    interconnect_core::sdk::CloseReason::PeerClosed
                        | interconnect_core::sdk::CloseReason::TransportError
                )
            ) {
                NativeMirrorOpenOutcome::PeerClosedBeforeMedia
            } else {
                NativeMirrorOpenOutcome::Cancelled
            }
        };

        // 与 P2P 使用同一启动期限。以媒体工作者上报的状态为准；期限仅用于结束无响应操作。
        let deadline = Instant::now() + MIRROR_DATA_STARTUP_TIMEOUT;
        loop {
            match self.plugin_host.cast.state_for_operation(stop) {
                CastSessionState::Streaming | CastSessionState::Paused => {
                    return Ok(MirrorCastAttemptOutcome::Finished(
                        NativeMirrorOpenOutcome::Ready,
                    ));
                }
                CastSessionState::Terminated => {
                    return Ok(MirrorCastAttemptOutcome::Finished(classify_pre_media_exit()));
                }
                CastSessionState::Idle | CastSessionState::Negotiating => {
                    if stop.is_stopped() {
                        return Ok(MirrorCastAttemptOutcome::Finished(classify_pre_media_exit()));
                    }
                }
            }
            self.check_native_mirror_run(stop)?;
            anyhow::ensure!(Instant::now() < deadline, "投屏信令已提交，但未在启动期限内收到手机画面");
            std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    /// 手机端 `RemoteDevicePC` 在同局域网发送 `com.xiaomi.mirror:cast (conn_type = 32)` 被本机策略拦截并回复 `52020` 后，
    /// 由桌面端在已认证 WLAN 会话上反向发起 `WLAN (128)` 投屏接管，避免手机端因不支持 `52020` 自回退而一直卡在「正在共享」。
    ///
    /// 手机 `RemoteDevicePC` 的 P2P 建链通常包含 2 次连续试探（间隔约 2.2s），在第 1 次与第 2 次之间仍处于
    /// `CONNECTING` 状态并可能拆掉桌面端提前打开的反向通道；此处通过尾随静默窗口合并连续试探，并在出流前
    /// 被对端拆链时执行有界退避重连，避免前沿防抖吞掉手机最后一次 `52020`。
    pub(in crate::runtime) fn takeover_lan_mirror_cast_after_p2p_intercept(
        self: &std::sync::Arc<Self>,
        source: &std::sync::Arc<InterconnectEngine>,
        peer: PeerIdentity,
    ) {
        use crate::host::device_profile::DeviceMode;
        use crate::host::logging::{Operation, Reason, Stage, Timer, Trace};
        use crate::runtime::sync::LanCastTakeoverPeerState;
        use interconnect_core::sdk::host_adapter::HostAdapter;

        const POST_SETTLE_COOLDOWN: Duration = Duration::from_millis(800);
        const PEER_TEARDOWN_SETTLE: Duration = Duration::from_millis(450);
        const MAX_SETTLE_WAIT: Duration = Duration::from_secs(4);
        const TAKEOVER_DELIVERY_TIMEOUT: Duration = Duration::from_millis(2_000);
        const PRE_MEDIA_RETRY_WAIT: Duration = Duration::from_millis(1_650);
        const POLL_STEP: Duration = Duration::from_millis(30);
        const MAX_TOTAL_ATTEMPTS: usize = 4;

        // 回退事件与后续重试绑定同一个引擎。副身份只允许反向 WLAN，不读取主身份的切网授权。
        let Some(generation) = self.transport.current_generation() else {
            return;
        };
        let Some(engine) = self.business_engine(Business::Mirror) else {
            return;
        };
        let Some(engine_stop) = engine.stop_token() else {
            return;
        };
        if !std::sync::Arc::ptr_eq(source, &engine)
            || self.business_mode(Business::Mirror) != Some(DeviceMode::XiaomiPc)
            || generation.stop.is_stopped()
            || self.check_native_mirror_run(&engine_stop).is_err()
            || (std::sync::Arc::ptr_eq(source, &self.engine)
                && self.sdk_host.allow_p2p_upgrade(MIRROR_CAST_FULL_SERVICE_NAME, true))
            || !has_authenticated_wlan_peer(&engine, &peer)
        {
            return;
        }
        let short_id = peer.short_id.to_string();
        let peer_ip = peer.endpoint.map(|ep| ep.ip().to_string());
        let Some(worker_id) = generation.sessions.with(|sessions| {
            let map = &mut sessions.lan_cast_takeover;
            let now = Instant::now();
            if let Some(entry) = map.get_mut(&peer.short_id) {
                if entry.active_worker_id.is_some() {
                    // 已有唯一在途工作者：仅刷新尾随时间戳与试探序号，不因 Negotiating 丢弃后续重试事件。
                    entry.last_intercept_at = now;
                    entry.intercept_seq = entry.intercept_seq.wrapping_add(1).max(1);
                    return None;
                }
                if self.plugin_host.cast.is_device_active(&short_id)
                    || peer_ip
                        .as_deref()
                        .is_some_and(|ip| self.plugin_host.cast.is_device_active(ip))
                    || self
                        .plugin_host
                        .mirror_cast
                        .has_live_signaling_lease_for(&short_id)
                {
                    return None;
                }
                if entry
                    .last_settled_at
                    .is_some_and(|settled| now.duration_since(settled) < POST_SETTLE_COOLDOWN)
                {
                    return None;
                }
                let next_seq = entry.intercept_seq.wrapping_add(1).max(1);
                entry.last_intercept_at = now;
                entry.last_settled_at = None;
                entry.active_worker_id = Some(next_seq);
                entry.intercept_seq = next_seq;
                Some(next_seq)
            } else {
                if self.plugin_host.cast.is_device_active(&short_id)
                    || peer_ip
                        .as_deref()
                        .is_some_and(|ip| self.plugin_host.cast.is_device_active(ip))
                    || self
                        .plugin_host
                        .mirror_cast
                        .has_live_signaling_lease_for(&short_id)
                {
                    return None;
                }
                map.insert(
                    peer.short_id,
                    LanCastTakeoverPeerState {
                        last_intercept_at: now,
                        last_settled_at: None,
                        active_worker_id: Some(1),
                        intercept_seq: 1,
                    },
                );
                Some(1)
            }
        }) else {
            return;
        };

        let guard = TakeoverWorkerGuard {
            generation: std::sync::Arc::clone(&generation),
            peer_id: peer.short_id,
            worker_id,
        };
        if let Some(ip) = peer_ip.as_deref() {
            self.plugin_host
                .mirror_cast
                .set_peer_ip(&short_id, ip.to_owned());
        }
        let _ = self.plugin_host.mirror_cast.drain_outbound_for(&short_id);
        self.plugin_host
            .mirror_cast
            .clear_stale_session_for(&short_id);
        let mut targets = vec![short_id.as_str()];
        if let Some(ip) = peer_ip.as_deref() {
            targets.push(ip);
        }
        let operation = self.plugin_host.cast.begin_operation(&targets, &engine_stop);
        let worker_operation = operation.clone();
        self.changes.notify(crate::application_events::Domain::Mirror);

        let runtime = std::sync::Arc::clone(self);
        let trace = Trace::background(Operation::Cast);
        let spawned = std::thread::Builder::new()
            .name("xiaomi-mirror-lan-takeover".into())
            .spawn(move || {
                let _guard = guard;
                trace.run(|| {
                    let timer = Timer::start(Stage::Connect);
                    let read_state = || {
                        generation.sessions.with(|sessions| {
                            sessions
                                .lan_cast_takeover
                                .get(&peer.short_id)
                                .map(|entry| (entry.last_intercept_at, entry.intercept_seq))
                        })
                    };
                    let begin_next_op = || {
                        let mut t = vec![short_id.as_str()];
                        if let Some(ip) = peer_ip.as_deref() {
                            t.push(ip);
                        }
                        runtime.plugin_host.cast.begin_operation(&t, &engine_stop)
                    };

                    let mut current_op = worker_operation;
                    let mut total_attempts = 0usize;
                    let mut last_attempt_seq = 0u64;
                    let mut retries_for_seq = 0usize;

                    loop {
                        // 1. 尾随静默窗口：等待距离最近一次 52020 拦截至少 PEER_TEARDOWN_SETTLE。
                        let settle_started = Instant::now();
                        loop {
                            if current_op.is_stopped()
                                || runtime.check_native_mirror_run(&current_op).is_err()
                            {
                                _guard.mark_settled();
                                timer.finish(Some(Reason::Cancelled));
                                runtime.plugin_host.cast.finish_operation(&current_op);
                                runtime.changes.notify(crate::application_events::Domain::Mirror);
                                return;
                            }
                            if runtime
                                .plugin_host
                                .mirror_cast
                                .has_live_signaling_lease_for(&short_id)
                            {
                                tracing::info!("手机已建立局域网投屏信令租约，取消重复反向接管");
                                _guard.mark_settled();
                                timer.finish(None);
                                runtime.changes.notify(crate::application_events::Domain::Mirror);
                                return;
                            }
                            let now = Instant::now();
                            let last_intercept = read_state()
                                .map(|(ts, _)| ts)
                                .unwrap_or(settle_started);
                            let quiet_remaining = PEER_TEARDOWN_SETTLE
                                .saturating_sub(now.saturating_duration_since(last_intercept));
                            let cap_remaining = MAX_SETTLE_WAIT
                                .saturating_sub(now.saturating_duration_since(settle_started));
                            if quiet_remaining.is_zero() || cap_remaining.is_zero() {
                                break;
                            }
                            std::thread::sleep(POLL_STEP.min(quiet_remaining).min(cap_remaining));
                        }

                        if runtime
                            .plugin_host
                            .mirror_cast
                            .has_live_signaling_lease_for(&short_id)
                        {
                            tracing::info!("手机已建立局域网投屏信令租约，取消重复反向接管");
                            _guard.mark_settled();
                            timer.finish(None);
                            runtime.changes.notify(crate::application_events::Domain::Mirror);
                            return;
                        }

                        if generation.stop.is_stopped() || !has_authenticated_wlan_peer(&engine, &peer) {
                            _guard.mark_settled();
                            timer.finish(Some(Reason::Cancelled));
                            runtime.plugin_host.cast.finish_operation(&current_op);
                            runtime.changes.notify(crate::application_events::Domain::Mirror);
                            return;
                        }
                        let attempt_seq = read_state().map(|(_, seq)| seq).unwrap_or(worker_id);
                        if attempt_seq != last_attempt_seq {
                            last_attempt_seq = attempt_seq;
                            retries_for_seq = 0;
                        }
                        total_attempts += 1;
                        let _ = runtime.plugin_host.mirror_cast.drain_outbound_for(&short_id);
                        runtime
                            .plugin_host
                            .mirror_cast
                            .clear_stale_session_for(&short_id);
                        tracing::info!(
                            attempt = total_attempts,
                            intercept_seq = attempt_seq,
                            "已拦截手机同网 P2P 投屏请求，桌面端反向发起 WLAN 投屏接管"
                        );

                        let retry_error = match runtime.open_native_mirror_cast_with_options(
                            &engine,
                            &peer,
                            &current_op,
                            TAKEOVER_DELIVERY_TIMEOUT,
                            || read_state().map(|(_, seq)| seq).unwrap_or(attempt_seq) > attempt_seq,
                        ) {
                            Ok(NativeMirrorOpenOutcome::Ready) => {
                                _guard.mark_settled();
                                timer.finish(None);
                                runtime.changes.notify(crate::application_events::Domain::Mirror);
                                return;
                            }
                            Ok(NativeMirrorOpenOutcome::Cancelled) => {
                                _guard.mark_settled();
                                timer.finish(Some(Reason::Cancelled));
                                runtime.plugin_host.cast.finish_operation(&current_op);
                                runtime.changes.notify(crate::application_events::Domain::Mirror);
                                return;
                            }
                            Ok(NativeMirrorOpenOutcome::PeerClosedBeforeMedia) => None,
                            Err(err) => {
                                if current_op.is_stopped()
                                    || engine_stop.is_stopped()
                                    || runtime.check_native_mirror_run(&engine_stop).is_err()
                                {
                                    _guard.mark_settled();
                                    timer.finish(Some(Reason::Cancelled));
                                    runtime.plugin_host.cast.finish_operation(&current_op);
                                    runtime.changes.notify(crate::application_events::Domain::Mirror);
                                    return;
                                }
                                Some(err)
                            }
                        };

                        if engine_stop.is_stopped()
                            || runtime.check_native_mirror_run(&engine_stop).is_err()
                        {
                            _guard.mark_settled();
                            timer.finish(Some(Reason::Cancelled));
                            runtime.plugin_host.cast.finish_operation(&current_op);
                            runtime.changes.notify(crate::application_events::Domain::Mirror);
                            return;
                        }

                        let latest_seq = read_state().map(|(_, seq)| seq).unwrap_or(attempt_seq);
                        let can_retry = total_attempts < MAX_TOTAL_ATTEMPTS
                            && (latest_seq > attempt_seq || retries_for_seq < 1)
                            && has_authenticated_wlan_peer(&engine, &peer);
                        if !can_retry {
                            timer.finish(Some(Reason::Unavailable));
                            runtime.plugin_host.cast.finish_operation(&current_op);
                            if let Some(err) = retry_error {
                                tracing::warn!(attempt = total_attempts, ?err, "投屏局域网反向接管失败");
                                runtime.set_last_error(format!("投屏局域网接管失败：{err}"));
                            } else {
                                tracing::warn!(
                                    attempt = total_attempts,
                                    "手机在反向 WLAN 投屏出流前多次断开通道，停止本轮自动接管"
                                );
                            }
                            runtime.changes.notify(crate::application_events::Domain::Mirror);
                            return;
                        }

                        if let Some(err) = retry_error {
                            tracing::info!(
                                attempt = total_attempts,
                                ?err,
                                "反向 WLAN 投屏建链与对端重试竞争失败，等待静默后重连"
                            );
                        } else {
                            tracing::info!(
                                attempt = total_attempts,
                                "手机在 P2P 重试收尾期提前断开了反向投屏通道，等待静默后重连"
                            );
                        }

                        // 立即重建活跃操作代次，避免旧已终止别名造成误判且保证退避期可响应用户取消。
                        current_op = begin_next_op();
                        runtime.changes.notify(crate::application_events::Domain::Mirror);

                        if read_state().map(|(_, seq)| seq).unwrap_or(attempt_seq) == attempt_seq {
                            let retry_deadline = Instant::now() + PRE_MEDIA_RETRY_WAIT;
                            while Instant::now() < retry_deadline {
                                if current_op.is_stopped()
                                    || runtime.check_native_mirror_run(&current_op).is_err()
                                {
                                    _guard.mark_settled();
                                    timer.finish(Some(Reason::Cancelled));
                                    runtime.plugin_host.cast.finish_operation(&current_op);
                                    runtime.changes.notify(crate::application_events::Domain::Mirror);
                                    return;
                                }
                                if runtime
                                    .plugin_host
                                    .mirror_cast
                                    .has_live_signaling_lease_for(&short_id)
                                {
                                    tracing::info!("手机已建立局域网投屏信令租约，取消重复反向接管");
                                    _guard.mark_settled();
                                    timer.finish(None);
                                    runtime.changes.notify(crate::application_events::Domain::Mirror);
                                    return;
                                }
                                if read_state().map(|(_, seq)| seq).unwrap_or(attempt_seq) > attempt_seq
                                {
                                    break;
                                }
                                std::thread::sleep(
                                    POLL_STEP.min(
                                        retry_deadline.saturating_duration_since(Instant::now()),
                                    ),
                                );
                            }
                            if read_state().map(|(_, seq)| seq).unwrap_or(attempt_seq) == attempt_seq {
                                retries_for_seq += 1;
                            }
                        }
                    }
                })
            })
            .is_ok();
        if !spawned {
            self.plugin_host.cast.finish_operation(&operation);
            self.changes.notify(crate::application_events::Domain::Mirror);
        }
    }
}
