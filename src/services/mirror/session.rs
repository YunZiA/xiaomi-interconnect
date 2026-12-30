//! 投屏会话生命周期与接收器接口。媒体流、WGPU 窗口和 RTSP 数据循环分属独立模块。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::host::lock_policy::{CacheMutex, CriticalMutex, CriticalRwLock, LatchMutex};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::protocol::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE, MIRROR_CAST_SERVICE_ID,
};
use super::rtp_receiver::{AudioCodec, DemuxedMediaFrame, MpegTsDemuxer, RtpReceiver, VideoCodec};
use super::rtsp_sink::{
    NegotiatedWfdParams, RtpTransportMode, RtspPhase, RtspStreamDeframer, RtspStreamFrame,
    WfdRtspSession,
};
use super::signaling::DEFAULT_MIRROR_RTSP_PORT;

/// `MirrorCastManager` 中观测到的 `cast_protocol` 投屏协议枚举值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CastProtocol {
    /// 小米 LYRA 局域网传输（lyra_lan）。
    LyraLan,
    /// 小米 MiPlay（miplay）。
    MiPlay,
    /// Apple AirPlay（_airplay._tcp、_raop._tcp；hpplay SDK）。
    AirPlay,
    /// 无线显示：Wi-Fi Display / Miracast。
    Miracast,
    /// DLNA/UPnP 发现服务（_airkan._tcp、_miplay_lan._tcp）。
    Dlna,
    /// 未知投屏协议。
    Unknown,
}

impl CastProtocol {
    /// 解析 APK 的 cast_protocol 字符串。
    pub fn from_str(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "lyra_lan" | "lyra" => Self::LyraLan,
            "miplay" | "miplay_lan" => Self::MiPlay,
            "airplay" | "raop" => Self::AirPlay,
            "miracast" | "wfd" => Self::Miracast,
            "dlna" | "airkan" => Self::Dlna,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LyraLan => "lyra_lan",
            Self::MiPlay => "miplay",
            Self::AirPlay => "airplay",
            Self::Miracast => "miracast",
            Self::Dlna => "dlna",
            Self::Unknown => "unknown",
        }
    }
}

/// 无法启动投屏的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CastError {
    /// 宿主未注入接收器后端。
    NoSink,
    /// 后端拒绝会话或启动失败。
    Sink(String),
}

impl std::fmt::Display for CastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSink => write!(f, "no cast receiver backend is configured"),
            Self::Sink(error) => write!(f, "cast receiver error: {error}"),
        }
    }
}

impl std::error::Error for CastError {}

/// 宿主注入的真实投屏接收器（AirPlay/Miracast/DLNA/Lyra）。
pub trait CastSink: Send + Sync {
    fn protocol(&self) -> CastProtocol;
    /// 开始接收 device_key（ip:port 或 ip）对应的媒体流。
    fn start(&self, device_key: &str) -> Result<(), CastError>;
    fn stop(&self) -> Result<(), CastError>;
    /// 媒体是否正在传输。
    fn is_streaming(&self) -> bool;
}

mod miplay_sink;
mod operation;
mod screens;
pub(crate) use operation::MediaTicket;
pub(crate) mod display_ready;
mod rtp_reorder;
mod rtsp_receiver;
mod video_window;
pub use miplay_sink::{MediaFrameCallback, MiPlayCastSink, MiPlayStreamStats};
use operation::{CastOperation, OperationBook};
use rtp_reorder::RtpReorderBuffer;
use rtsp_receiver::run_rtsp_sink_loop;
use video_window::VideoWindowProcess;

/// 判断对端元数据是否宣告了 `com.xiaomi.mirror:cast` 投屏业务服务。
pub(crate) fn advertises_cast(metadata: &interconnect_core::sdk::PeerMetadata) -> bool {
    metadata.business_services.iter().any(|service| {
        service.service_name == MIRROR_CAST_FULL_SERVICE_NAME
            || (service.service_name == MIRROR_CAST_SERVICE_ID
                && (service.package_name.is_empty() || service.package_name == MIRROR_CAST_PACKAGE))
    })
}

/// 投屏会话的实时状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CastSessionState {
    Idle,
    Negotiating,
    Streaming,
    Paused,
    Terminated,
}

/// 投屏会话协调器（支持多设备并发投屏状态跟踪与单设备/全局控制）。
pub struct CastSession {
    sink: LatchMutex<Option<Arc<dyn CastSink>>>,
    miplay_sink: LatchMutex<Option<Arc<MiPlayCastSink>>>,
    operations: CriticalMutex<OperationBook>,
    /// 投屏播放态（`Streaming`）进入/全部退出时的回调，供运行时联动禁后台无线扫描与限速退让。
    streaming_observer: LatchMutex<Option<Arc<dyn Fn(bool) + Send + Sync>>>,
    last_streaming: AtomicBool,
}

impl Default for CastSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CastSession {
    pub fn new() -> Self {
        Self {
            sink: LatchMutex::new(None),
            miplay_sink: LatchMutex::new(None),
            operations: CriticalMutex::new(OperationBook::default(), "投屏操作簿"),
            streaming_observer: LatchMutex::new(None),
            last_streaming: AtomicBool::new(false),
        }
    }

    /// 注册投屏播放态（任一会话处于 `Streaming`）切换监听器。
    pub(crate) fn set_streaming_observer(&self, callback: impl Fn(bool) + Send + Sync + 'static) {
        self.streaming_observer
            .with(|slot| *slot = Some(Arc::new(callback)));
    }

    fn emit_streaming_state(&self, streaming: bool) {
        let prev = self.last_streaming.swap(streaming, Ordering::AcqRel);
        if prev != streaming {
            if let Some(observer) = self.streaming_observer.with(|slot| slot.clone()) {
                observer(streaming);
            }
        }
    }

    /// 同步计算并分发当前是否存在 `Streaming` 投屏会话（调用方不得持有 `operations` 锁）。
    pub(crate) fn notify_streaming_state(&self) {
        let streaming = self.current_state() == CastSessionState::Streaming;
        self.emit_streaming_state(streaming);
    }

    /// 非阻塞同步当前投屏播放态；若调用点正持有 `operations` 锁则跳过，由外层解锁后补齐，避免重入死锁。
    pub(crate) fn try_notify_streaming_state(&self) {
        let Ok(Some(book)) = self.operations.try_lock() else {
            return;
        };
        let streaming = book.aggregate() == CastSessionState::Streaming;
        drop(book);
        self.emit_streaming_state(streaming);
    }

    /// 构造预绑定内置 [`MiPlayCastSink`] 的 [`CastSession`]。
    pub fn with_miplay_sink() -> (Self, Arc<MiPlayCastSink>) {
        let miplay = Arc::new(MiPlayCastSink::new());
        let session = Self {
            sink: LatchMutex::new(Some(miplay.clone() as Arc<dyn CastSink>)),
            miplay_sink: LatchMutex::new(Some(miplay.clone())),
            ..Self::new()
        };
        (session, miplay)
    }

    fn strip_port(target: &str) -> &str {
        let trimmed = target.trim();
        if let Some((host, port)) = trimmed.rsplit_once(':') {
            if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
                return host;
            }
        }
        trimmed
    }

    pub(crate) fn begin_operation(
        &self,
        targets: &[&str],
        parent: &interconnect_core::driver_api::StopToken,
    ) -> Arc<interconnect_core::driver_api::StopToken> {
        let Ok(mut operations) = self.operations.lock() else {
            let dead = parent.child();
            dead.request_stop();
            return Arc::new(dead);
        };
        let (operation, replaced) = operations.begin(targets, parent);
        for old in replaced {
            old.stop();
            if let Some(sink) = self.miplay_sink() {
                sink.stop_operation(&old.token);
            }
        }
        operation.token.clone()
    }

    /// 复用目标设备上仍在运行的操作（避免打断已有主屏或应用小窗）；
    /// 仅在无活跃操作或此前已停止时开启新操作并恢复准入，返回 `(token, created_new)`。
    pub(crate) fn ensure_operation(
        &self,
        targets: &[&str],
        parent: &interconnect_core::driver_api::StopToken,
    ) -> (Arc<interconnect_core::driver_api::StopToken>, bool) {
        {
            let Ok(mut operations) = self.operations.lock() else {
                let dead = parent.child();
                dead.request_stop();
                return (Arc::new(dead), false);
            };
            let existing = targets
                .iter()
                .filter(|t| !t.trim().is_empty())
                .find_map(|t| operations.get(t).filter(|op| op.is_active()));
            if let Some(op) = existing {
                operations.admission_closed = false;
                for target in targets {
                    operations.bind(&op, target);
                }
                return (op.token.clone(), false);
            }
        }
        (self.begin_operation(targets, parent), true)
    }

    pub(crate) fn operation_for(
        &self,
        target: &str,
    ) -> Option<Arc<interconnect_core::driver_api::StopToken>> {
        self.operations
            .lock()
            .ok()?
            .get(target)
            .map(|operation| operation.token.clone())
    }

    pub(crate) fn is_operation_active(&self, target: &str) -> bool {
        self.is_device_active(target)
    }

    /// 按发起操作的令牌读取阶段，而不是按可能已被新操作接管的设备别名读取。
    pub(crate) fn state_for_operation(
        &self,
        token: &Arc<interconnect_core::driver_api::StopToken>,
    ) -> CastSessionState {
        let Ok(book) = self.operations.lock() else {
            return CastSessionState::Terminated;
        };
        let Some(record) = book.by_token(token) else {
            return CastSessionState::Terminated;
        };
        book.screens
            .values()
            .filter(|screen| {
                screen
                    .parent
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(p, &record))
            })
            .map(|screen| screen.operation.phase())
            .max_by_key(|phase| operation::rank(*phase))
            .unwrap_or_else(|| record.phase())
    }

    /// 关闭指定操作实际拥有的别名和接收流，不按设备名误关已经接管的下一次操作。
    pub(crate) fn finish_operation(
        &self,
        operation: &Arc<interconnect_core::driver_api::StopToken>,
    ) {
        if let Ok(operations) = self.operations.lock() {
            if let Some(record) = operations.by_token(operation) {
                record.stop();
            } else {
                operation.request_stop();
            }
            if let Some(sink) = self.miplay_sink() {
                sink.stop_operation(operation);
            }
        } else {
            operation.request_stop();
        }
        self.notify_streaming_state();
    }

    pub(crate) fn finish_current_operation(
        &self,
        target: &str,
        ticket: &operation::MediaTicket,
        before_stop: impl FnOnce(),
    ) -> bool {
        let Ok(operations) = self.operations.lock() else {
            return false;
        };
        let Some(record) = ticket
            .screen()
            .and_then(|key| operations.screens.get(key).map(|s| s.operation.clone()))
            .or_else(|| operations.get(target))
            .filter(|current| ticket.belongs_to(current))
        else {
            return false;
        };
        if !ticket.finish_with(before_stop) {
            return false;
        }
        if let Some(sink) = self.miplay_sink() {
            sink.stop_operation(&record.token);
        }
        true
    }

    pub(crate) fn bind_operation_alias(
        &self,
        operation: &Arc<interconnect_core::driver_api::StopToken>,
        target: &str,
    ) {
        if target.trim().is_empty() || operation.is_stopped() {
            return;
        }
        let Ok(mut operations) = self.operations.lock() else {
            return;
        };
        if operation.is_stopped() {
            return;
        }
        if let Some(record) = operations.by_token(operation) {
            operations.bind(&record, target);
        }
    }

    /// 只有新建立的认证入站或流转待机租约可以解除旧操作的停止门禁，周期轮询不得调用。
    /// 此处只允许新信令到达，仍需实际显示配置和鉴权才能启动接收器。
    pub(crate) fn prepare_for_inbound_lease(&self, peer: &str, endpoint: Option<&str>) -> bool {
        self.operations
            .lock()
            .map(|mut operations| operations.prepare_inbound(peer, endpoint))
            .unwrap_or(false)
    }

    /// 收到实际显示配置时捕获操作实例；已经撤销的操作不能被延迟信令重新激活。
    pub(crate) fn admit_display(
        &self,
        peer: &str,
        endpoint: &str,
    ) -> Option<Arc<interconnect_core::driver_api::StopToken>> {
        self.operations
            .lock()
            .ok()?
            .admit_display(peer, endpoint)
            .map(|operation| operation.token.clone())
    }

    pub fn set_sink(&self, sink: Option<Arc<dyn CastSink>>) {
        self.sink.with(|slot| *slot = sink);
    }

    pub fn sink(&self) -> Option<Arc<dyn CastSink>> {
        self.sink.with(|slot| slot.clone())
    }

    pub fn miplay_sink(&self) -> Option<Arc<MiPlayCastSink>> {
        self.miplay_sink.with(|slot| slot.clone())
    }

    /// 返回当前配置的接收端协议类型。
    pub fn protocol(&self) -> Option<CastProtocol> {
        self.sink().map(|sink| sink.protocol())
    }

    /// 启动 `device_key` 的投屏会话。
    pub fn start_cast(&self, device_key: &str) -> Result<(), CastError> {
        self.start_cast_for_peer(None, device_key)
    }

    /// 启动指定 `peer_id` 与 `device_key`（`ip[:port]`）的投屏会话，保留其它正在投屏的设备会话。
    pub fn start_cast_for_peer(
        &self,
        peer_id: Option<&str>,
        device_key: &str,
    ) -> Result<(), CastError> {
        let target = peer_id.unwrap_or(device_key);
        let operation = self
            .operation_for(target)
            .filter(|token| !token.is_stopped())
            .unwrap_or_else(|| {
                self.begin_operation(
                    &[target, device_key],
                    &interconnect_core::driver_api::StopToken::default(),
                )
            });
        self.start_cast_for_operation(peer_id, device_key, &operation)
    }

    pub(crate) fn start_cast_for_operation(
        &self,
        peer_id: Option<&str>,
        device_key: &str,
        operation: &Arc<interconnect_core::driver_api::StopToken>,
    ) -> Result<(), CastError> {
        self.start_cast_for_operation_with_auth(peer_id, device_key, operation, None)
    }

    pub(crate) fn start_cast_for_operation_with_auth(
        &self,
        peer_id: Option<&str>,
        device_key: &str,
        operation: &Arc<interconnect_core::driver_api::StopToken>,
        auth: Option<Option<super::protocol::MiPlayCallKey>>,
    ) -> Result<(), CastError> {
        let record = {
            let mut operations = self
                .operations
                .lock()
                .map_err(|err| CastError::Sink(err.to_string()))?;
            let record = operations
                .by_token(operation)
                .filter(|record| record.is_active())
                .ok_or_else(|| CastError::Sink("投屏操作已撤销".into()))?;
            if let Some(peer) = peer_id {
                operations.bind(&record, peer);
            }
            operations.bind(&record, device_key);
            record
        };
        let _start = record
            .media_start
            .lock()
            .map_err(|err| CastError::Sink(err.to_string()))?;
        if !record.is_active() {
            return Err(CastError::Sink("投屏操作已撤销".into()));
        }
        let Some(sink) = self.sink() else {
            record.stop();
            return Err(CastError::NoSink);
        };
        let start_res = if let Some(miplay) = self.miplay_sink() {
            miplay.start_for_peer_admitted(peer_id, device_key, Some(&record), auth)
        } else {
            sink.start(device_key)
                .map(|()| record.report_synchronous_sink(device_key, sink.is_streaming()))
        };
        if start_res.is_err() {
            self.finish_operation(operation);
        } else if let Some(endpoint) = record.endpoint() {
            if let Ok(mut operations) = self.operations.lock() {
                operations.bind(&record, &endpoint);
            }
        }
        self.notify_streaming_state();
        start_res
    }

    /// 判断指定设备是否已被请求停止投屏。
    pub fn is_stop_requested_for(&self, target: &str) -> bool {
        self.operations
            .lock()
            .map(|operations| operations.stopped_for(target))
            .unwrap_or(true)
    }

    /// 停止指定设备的投屏流；若仍有其他设备在投屏，则保持全局会话为 `Streaming`。
    pub fn stop_device(&self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.stop();
            return;
        }
        if let Ok(mut operations) = self.operations.lock() {
            let operation = operations.stop_device(trimmed);
            self.stop_matching_screens(&mut operations, |key, screen| {
                key.peer_id.eq_ignore_ascii_case(trimmed)
                    || screen.ip == trimmed
                    || format!("{}:{}", screen.ip, screen.port) == trimmed
            });
            if let Some(miplay) = self.miplay_sink() {
                miplay.stop_operation(&operation.token);
            } else if let Some(sink) = self.sink() {
                let _ = sink.stop();
            }
        }
        self.notify_streaming_state();
    }

    pub fn stop(&self) {
        self.operations.teardown(|operations| {
            operations.admission_closed = true;
            self.stop_matching_screens(operations, |_, _| true);
            for operation in operations.aliases.values() {
                operation.stop();
            }
            if let Some(sink) = self.sink() {
                let _ = sink.stop();
            }
        });
        self.notify_streaming_state();
    }

    /// 上一运行代次已关闭，允许新认证通道发起投屏；旧操作令牌仍保持撤销。
    pub(crate) fn reset_for_service_generation(&self) {
        self.operations.teardown(|operations| {
            self.stop_matching_screens(operations, |_, _| true);
            for operation in operations.aliases.values() {
                operation.stop();
            }
            if let Some(sink) = self.sink() {
                let _ = sink.stop();
            }
            operations.aliases.clear();
            operations.admission_closed = false;
        });
        self.notify_streaming_state();
    }

    pub fn current_state(&self) -> CastSessionState {
        self.operations
            .lock()
            .map(|operations| operations.aggregate())
            .unwrap_or(CastSessionState::Terminated)
    }

    /// 查询指定设备的投屏会话状态。
    pub fn current_state_for(&self, target: &str) -> CastSessionState {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return self.current_state();
        }
        self.operations
            .lock()
            .ok()
            .and_then(|operations| {
                operations
                    .phases()
                    .get(&trimmed.to_ascii_uppercase())
                    .copied()
            })
            .unwrap_or(CastSessionState::Idle)
    }

    pub fn active_device(&self) -> Option<String> {
        self.active_devices().into_iter().next()
    }

    /// 返回当前所有处于活跃投屏状态的设备标识列表（包含 `peer_id`、IP 及 `ip:port`）。
    pub fn active_devices(&self) -> Vec<String> {
        self.operations
            .lock()
            .map(|operations| operations.active_identifiers())
            .unwrap_or_default()
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.current_state(),
            CastSessionState::Negotiating | CastSessionState::Streaming | CastSessionState::Paused
        )
    }

    /// 判断指定设备是否已有正在建立或已就绪的投屏会话，避免协商阶段重复发起连接。
    pub fn is_device_active(&self, target: &str) -> bool {
        matches!(
            self.current_state_for(target),
            CastSessionState::Negotiating | CastSessionState::Streaming | CastSessionState::Paused
        )
    }

    /// 宿主读取具体设备的业务状态，窗口列表只用于展示实际窗口。
    pub(crate) fn operation_states(&self) -> HashMap<String, CastSessionState> {
        self.operations
            .lock()
            .map(|operations| operations.phases())
            .unwrap_or_default()
    }

    pub(crate) fn status_snapshot(
        &self,
    ) -> (
        CastSessionState,
        Vec<String>,
        HashMap<String, CastSessionState>,
    ) {
        let Ok(operations) = self.operations.lock() else {
            return (CastSessionState::Terminated, Vec::new(), HashMap::new());
        };
        let states = operations.phases();
        (
            operations.aggregate_phases(&states),
            OperationBook::active_from_phases(&states),
            states,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn miplay_cast_sink_completes_rtsp_handshake_and_demuxes_ts_over_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // 在回环地址模拟手机 WifiDisplaySource。
        let server_thread = std::thread::spawn(move || {
            use crate::services::mirror::rtsp_sink::{compute_rtsp_hmac_hex, gen_ip_port_auth_key};

            let (mut sock, client) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut deframer = RtspStreamDeframer::new();
            let mut buf = [0u8; 4096];

            // 从模拟手机一侧观察实际端口，验证接收线程没有混用监听端口和临时端口。
            let key = gen_ip_port_auth_key(
                &client.ip().to_string(),
                client.port(),
                &addr.ip().to_string(),
                addr.port(),
            );
            let expected = compute_rtsp_hmac_hex(4, "fixture-loopback", key.as_bytes()).unwrap();
            sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\nauthMsg:fixture-loopback\r\nauthKeyType:1\r\nauthAlgorithmTypes:7\r\n\r\n")
                .unwrap();

            // 只有确认 M1 应答后才接受 M2。
            let mut authenticated = false;
            let mut seen_m2 = false;
            while !seen_m2 {
                let n = sock.read(&mut buf).unwrap();
                assert_ne!(n, 0, "OPTIONS 协商期间连接已关闭");
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    if m.is_response() {
                        assert_eq!(m.status_code(), Some(200));
                        assert_eq!(m.cseq(), Some(1));
                        assert_eq!(m.header("authMsgAck"), Some(expected.as_str()));
                        authenticated = true;
                    } else if m.method() == Some("OPTIONS") {
                        assert!(authenticated);
                        let cseq = m.cseq().unwrap();
                        let resp = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER\r\n\r\n"
                        );
                        sock.write_all(resp.as_bytes()).unwrap();
                        seen_m2 = true;
                    }
                }
            }

            // 发送 M5 SETUP 触发消息。
            let m5_body = "wfd_trigger_method: SETUP\r\n";
            let m5 = format!(
                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m5_body.len(),
                m5_body
            );
            sock.write_all(m5.as_bytes()).unwrap();

            // 等待 M6 SETUP 与 M7 PLAY。
            let mut playing = false;
            while !playing {
                let n = sock.read(&mut buf).unwrap();
                assert_ne!(n, 0, "进入播放前连接已关闭");
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    match m.method() {
                        Some("SETUP") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 123456;timeout=30\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                        }
                        Some("PLAY") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 123456\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                            playing = true;
                        }
                        _ => {}
                    }
                }
            }

            // 发送包含视频 PES TS（PID 0x0101）的交错 RTP 包。
            let mut pes = vec![
                0x00, 0x00, 0x01, 0xE0, // 视频 stream_id
                0x00, 0x11, // pes_packet_length = 17 (3 + 5 + 9)
                0x80, 0x80, 0x05, 0x21, 0x00, 0x05, 0xBF, 0x21, // PTS = 90000
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xAA, // IDR NALU
            ];
            let mut ts = [0xFFu8; 188];
            ts[0] = 0x47;
            ts[1] = 0x41; // PUSI=1, PID=0x0101
            ts[2] = 0x01;
            ts[3] = 0x30; // 适配域 + 载荷
            let stuff = 184 - pes.len();
            ts[4] = (stuff - 1) as u8;
            ts[5] = 0x00;
            ts[188 - pes.len()..].copy_from_slice(&mut pes);

            let mut rtp = vec![0x80, 33, 0x00, 0x01, 0, 1, 0x5F, 0x90, 1, 2, 3, 4];
            rtp.extend_from_slice(&ts);

            let mut interleaved = vec![b'$', 0];
            interleaved.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
            interleaved.extend_from_slice(&rtp);
            sock.write_all(&interleaved).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });

        let (session, miplay) = CastSession::with_miplay_sink();
        session.start_cast(&addr.to_string()).unwrap();

        // 最多等待 2 秒完成解复用。
        let start = std::time::Instant::now();
        while miplay.stats().video_frames == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }

        let stats = miplay.stats();
        assert_eq!(stats.video_frames, 1);
        assert_eq!(stats.keyframes, 1);
        assert_eq!(stats.rtsp_phase, Some(RtspPhase::Playing));
        assert_eq!(session.current_state(), CastSessionState::Streaming);

        server_thread.join().unwrap();
        // 手机先结束 TCP 且没有窗口回调时，媒体工作者仍必须结算唯一操作记录。
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while session.current_state() != CastSessionState::Terminated
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let (state, active, states) = session.status_snapshot();
        assert_eq!(state, CastSessionState::Terminated);
        assert!(active.is_empty());
        assert_eq!(states[&addr.to_string()], CastSessionState::Terminated);
        session.stop();
    }

    #[test]
    fn rtp_reorder_buffer_emits_rfc4585_nack_and_recovers_retransmitted_packets() {
        let mut reorder = RtpReorderBuffer::new();

        let make_rtp = |seq: u16| -> Vec<u8> {
            let mut pkt = vec![0x80, 33];
            pkt.extend_from_slice(&seq.to_be_bytes());
            pkt.extend_from_slice(&90_000u32.to_be_bytes());
            pkt.extend_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
            pkt.push(0x47);
            pkt
        };

        // 序号 10 正常到达。
        let out10 = reorder.ingest(&make_rtp(10));
        assert_eq!(out10.len(), 1);
        assert!(reorder.pending_nacks().is_empty());

        // 序号 11、12 丢失，13 乱序到达。
        let out13 = reorder.ingest(&make_rtp(13));
        assert!(out13.is_empty());

        let nacks = reorder.pending_nacks();
        assert_eq!(nacks.len(), 1);
        assert_eq!(
            nacks[0],
            [
                0x81, 0xCD, 0x00, 0x03, 0xDE, 0xAD, 0xBE, 0xEF, 0xDE, 0xAD, 0xBE, 0xEF, 0x00,
                11, // PID = 11
                0x00, 0x01, // BLP 第 0 位表示 seq 12 同样丢失
            ]
        );

        // 重传的 11、12 到达。
        let out11 = reorder.ingest(&make_rtp(11));
        assert_eq!(out11.len(), 1);
        let out12 = reorder.ingest(&make_rtp(12));
        assert_eq!(out12.len(), 2); // 冲刷序号 12 与已缓冲的 13
    }
}
