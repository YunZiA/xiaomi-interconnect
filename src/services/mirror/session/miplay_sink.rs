//! MiPlay 接收器、对端媒体流与会话统计。

use super::operation::MediaTicket;
use super::rtsp_receiver::enable_tcp_quickack;
use crate::services::mirror::protocol::MirrorScreenKey;
type StreamKey = (String, Option<MirrorScreenKey>);
use super::*;

fn default_audio_enabled_true() -> bool {
    true
}

/// MiPlay RTSP / MPEG-TS 实时媒体统计快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiPlayStreamStats {
    pub source_endpoint: Option<String>,
    pub rtsp_phase: Option<RtspPhase>,
    pub negotiated: Option<NegotiatedWfdParams>,
    pub screen_aspect_ratio: Option<f32>,
    #[serde(default = "default_audio_enabled_true")]
    pub audio_enabled: bool,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub keyframes: u64,
    pub bytes_received: u64,
    pub packet_loss_count: u64,
}

impl Default for MiPlayStreamStats {
    fn default() -> Self {
        Self {
            source_endpoint: None,
            rtsp_phase: None,
            negotiated: None,
            screen_aspect_ratio: None,
            audio_enabled: true,
            video_frames: 0,
            audio_frames: 0,
            keyframes: 0,
            bytes_received: 0,
            packet_loss_count: 0,
        }
    }
}

/// 每个 MPEG-TS 解复用后的视频或音频帧回调。
pub type MediaFrameCallback = Arc<dyn Fn(&DemuxedMediaFrame) + Send + Sync>;

/// 单条投屏流的低频可变元数据，合并原先分散的 5 把 `RwLock`。
pub(super) struct StreamMetadata {
    pub(super) peer_id: Option<String>,
    pub(super) rtsp_phase: Option<RtspPhase>,
    pub(super) negotiated: Option<NegotiatedWfdParams>,
    pub(super) screen_aspect_ratio: Option<f32>,
    pub(super) auth_params: Option<crate::services::mirror::protocol::MiPlayCallKey>,
}

/// 单台设备（或单个 RTSP 端点）的独立投屏流状态。
struct MiPlayEndpointStream {
    endpoint: String,
    source_ip: String,
    metadata: Arc<CriticalRwLock<StreamMetadata>>,
    streaming: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    operation: Option<Arc<CastOperation>>,
    media_ticket: Option<MediaTicket>,
    idr_requested: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    video_frames: Arc<AtomicU64>,
    audio_frames: Arc<AtomicU64>,
    keyframes: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
    packet_loss_count: Arc<AtomicU64>,
}

impl MiPlayEndpointStream {
    fn new(
        endpoint: String,
        source_ip: String,
        peer_id: Option<String>,
        screen_aspect_ratio: Option<f32>,
        auth_params: Option<crate::services::mirror::protocol::MiPlayCallKey>,
        audio_enabled: bool,
    ) -> Self {
        Self {
            endpoint,
            source_ip,
            metadata: Arc::new(CriticalRwLock::new(
                StreamMetadata {
                    peer_id,
                    rtsp_phase: Some(RtspPhase::Init),
                    negotiated: None,
                    screen_aspect_ratio,
                    auth_params,
                },
                "投屏流元数据",
            )),
            streaming: Arc::new(AtomicBool::new(true)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            operation: None,
            media_ticket: None,
            idr_requested: Arc::new(AtomicBool::new(false)),
            audio_enabled: Arc::new(AtomicBool::new(audio_enabled)),
            video_frames: Arc::new(AtomicU64::new(0)),
            audio_frames: Arc::new(AtomicU64::new(0)),
            keyframes: Arc::new(AtomicU64::new(0)),
            bytes_received: Arc::new(AtomicU64::new(0)),
            packet_loss_count: Arc::new(AtomicU64::new(0)),
        }
    }

    fn matches_target(&self, target: &str) -> bool {
        let t = target.trim();
        if t.is_empty() {
            return false;
        }
        self.endpoint.eq_ignore_ascii_case(t)
            || self.source_ip.eq_ignore_ascii_case(t)
            || self
                .metadata
                .read()
                .ok()
                .and_then(|meta| {
                    meta.peer_id
                        .as_deref()
                        .map(|pid| pid.eq_ignore_ascii_case(t))
                })
                .unwrap_or(false)
    }

    fn stats(&self) -> MiPlayStreamStats {
        let (rtsp_phase, negotiated, screen_aspect_ratio) = self
            .metadata
            .read()
            .map(|meta| {
                (
                    meta.rtsp_phase,
                    meta.negotiated.clone(),
                    meta.screen_aspect_ratio,
                )
            })
            .unwrap_or((None, None, None));
        MiPlayStreamStats {
            source_endpoint: Some(self.endpoint.clone()),
            rtsp_phase,
            negotiated,
            screen_aspect_ratio,
            audio_enabled: self.audio_enabled.load(Ordering::Acquire),
            video_frames: self.video_frames.load(Ordering::Relaxed),
            audio_frames: self.audio_frames.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            packet_loss_count: self.packet_loss_count.load(Ordering::Relaxed),
        }
    }

    fn cast_state(&self) -> CastSessionState {
        if let Some(ticket) = &self.media_ticket {
            return ticket.phase();
        }
        if !self.streaming.load(Ordering::Acquire) {
            return CastSessionState::Terminated;
        }
        let Ok(meta) = self.metadata.read() else {
            return CastSessionState::Terminated;
        };
        match meta.rtsp_phase {
            Some(RtspPhase::Playing) => CastSessionState::Streaming,
            Some(RtspPhase::Paused) => CastSessionState::Paused,
            Some(RtspPhase::Teardown) => CastSessionState::Terminated,
            _ => CastSessionState::Negotiating,
        }
    }
}

struct MediaWorkerGuard {
    ticket: Option<MediaTicket>,
    streaming: Arc<AtomicBool>,
}

impl Drop for MediaWorkerGuard {
    fn drop(&mut self) {
        self.streaming.store(false, Ordering::Release);
        if let Some(ticket) = &self.ticket {
            ticket.finish();
        }
    }
}

/// 内置小米 Lyra / MiPlay WFD RTSP + MPEG-2 TS 投屏接收器（支持多台设备并发接收与独立渲染窗口）。
pub struct MiPlayCastSink {
    window_context: LatchMutex<Arc<crate::services::mirror::wgpu_window::MirrorSessionContext>>,
    /// 同一端点也可能承载多个屏幕。旧版 MiPlay 没有屏幕标识。
    streams: CriticalRwLock<HashMap<StreamKey, Arc<MiPlayEndpointStream>>>,
    /// 最近一次启动的端点键，用于兼容无参查询。
    last_endpoint: LatchMutex<Option<StreamKey>>,
    default_screen_aspect_ratio: LatchMutex<Option<f32>>,
    default_auth_params: LatchMutex<Option<crate::services::mirror::protocol::MiPlayCallKey>>,
    default_audio_enabled: AtomicBool,
    pending_ratio_by_target: CacheMutex<HashMap<String, f32>>,
    pending_auth_by_target:
        CriticalRwLock<HashMap<String, crate::services::mirror::protocol::MiPlayCallKey>>,
    pending_audio_by_target: CacheMutex<HashMap<String, bool>>,
    frame_callback: LatchMutex<Option<MediaFrameCallback>>,
    video_window_enabled: Arc<AtomicBool>,
    connect_timeout: Duration,
}

impl Default for MiPlayCastSink {
    fn default() -> Self {
        Self::new()
    }
}

impl MiPlayCastSink {
    pub(crate) fn operation_for_stream(
        &self,
        target: &str,
        stop: &Arc<AtomicBool>,
    ) -> Option<(String, MediaTicket)> {
        self.streams
            .read()
            .ok()?
            .values()
            .find(|stream| stream.matches_target(target) && Arc::ptr_eq(&stream.stop_flag, stop))
            .filter(|stream| {
                stream
                    .media_ticket
                    .as_ref()
                    .is_some_and(MediaTicket::is_current)
            })
            .and_then(|stream| {
                let peer_id = stream
                    .metadata
                    .read()
                    .ok()
                    .and_then(|meta| meta.peer_id.clone())
                    .unwrap_or_else(|| stream.endpoint.clone());
                Some((peer_id, stream.media_ticket.clone()?))
            })
    }

    pub(super) fn stop_operation(&self, operation: &Arc<interconnect_core::driver_api::StopToken>) {
        let Ok(streams) = self.streams.read() else {
            return;
        };
        for stream in streams.values().filter(|stream| {
            stream
                .operation
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.token, operation))
        }) {
            stream.stop_flag.store(true, Ordering::Release);
            stream.streaming.store(false, Ordering::Release);
        }
    }

    pub(crate) fn set_window_context(
        &self,
        context: Arc<crate::services::mirror::wgpu_window::MirrorSessionContext>,
    ) {
        self.window_context.with(|slot| *slot = context);
    }

    /// 返回当前投屏接收器所属宿主实例的活跃窗口地址。
    pub(crate) fn active_window_ips(&self) -> Vec<String> {
        let context = self.window_context.with(|slot| slot.clone());
        context.active_window_ips()
    }

    /// 等待目标设备对应的投屏窗口完成打开登记，超时或外部中止返回 `false`。
    pub(crate) fn wait_for_window_open(
        &self,
        candidates: &[String],
        timeout: Duration,
        should_stop: impl Fn() -> bool,
    ) -> bool {
        let context = self.window_context.with(|slot| slot.clone());
        context.wait_for_window_open(candidates, timeout, should_stop)
    }

    pub fn new() -> Self {
        Self {
            window_context: LatchMutex::new(Arc::new(Default::default())),
            streams: CriticalRwLock::new(HashMap::new(), "投屏活跃流表"),
            last_endpoint: LatchMutex::new(None),
            default_screen_aspect_ratio: LatchMutex::new(None),
            default_auth_params: LatchMutex::new(None),
            default_audio_enabled: AtomicBool::new(true),
            pending_ratio_by_target: CacheMutex::new_default("投屏待用宽高比缓存"),
            pending_auth_by_target: CriticalRwLock::new(HashMap::new(), "投屏待用鉴权参数"),
            pending_audio_by_target: CacheMutex::new_default("投屏待用音频开关缓存"),
            frame_callback: LatchMutex::new(None),
            video_window_enabled: Arc::new(AtomicBool::new(!cfg!(test))),
            connect_timeout: Duration::from_secs(5),
        }
    }

    /// 设置全局/默认桌面端投屏声音播放开关，并同步应用到所有活跃流。
    pub fn set_audio_enabled(&self, enabled: bool) {
        self.default_audio_enabled.store(enabled, Ordering::Release);
        if let Ok(streams) = self.streams.read() {
            for stream in streams.values() {
                stream.audio_enabled.store(enabled, Ordering::Release);
            }
        }
    }

    /// 设置指定设备（`peer_id`、IP 或 `ip:port`）的桌面端音频播放开关。
    pub fn set_audio_enabled_for(&self, target: &str, enabled: bool) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.set_audio_enabled(enabled);
            return;
        }
        let bare = trimmed
            .rsplit_once(':')
            .and_then(|(h, p)| {
                if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                    Some(h)
                } else {
                    None
                }
            })
            .unwrap_or(trimmed);
        {
            let mut pending = self.pending_audio_by_target.lock();
            pending.insert(trimmed.to_string(), enabled);
            if !bare.eq_ignore_ascii_case(trimmed) {
                pending.insert(bare.to_string(), enabled);
            }
        }
        if let Ok(streams) = self.streams.read() {
            let mut matched_any = false;
            for stream in streams.values() {
                if stream.matches_target(trimmed) {
                    stream.audio_enabled.store(enabled, Ordering::Release);
                    matched_any = true;
                }
            }
            if !matched_any || streams.len() <= 1 {
                self.default_audio_enabled.store(enabled, Ordering::Release);
            }
        }
    }

    /// 查询指定设备当前是否允许在电脑端解码播放投屏音频。
    pub fn is_audio_enabled_for(&self, target: &str) -> bool {
        let trimmed = target.trim();
        if !trimmed.is_empty() {
            if let Ok(streams) = self.streams.read() {
                if let Some(stream) = streams
                    .values()
                    .find(|s| s.matches_target(trimmed) && s.streaming.load(Ordering::Acquire))
                    .or_else(|| streams.values().find(|s| s.matches_target(trimmed)))
                {
                    return stream.audio_enabled.load(Ordering::Acquire);
                }
            }
            if let Some(&pending) = self.pending_audio_by_target.lock().get(trimmed) {
                return pending;
            }
        }
        self.default_audio_enabled.load(Ordering::Acquire)
    }

    pub fn set_video_window_enabled(&self, enabled: bool) {
        self.video_window_enabled.store(enabled, Ordering::Release);
    }

    pub fn set_frame_callback(&self, cb: MediaFrameCallback) {
        self.frame_callback.with(|slot| *slot = Some(cb));
    }

    pub fn set_screen_aspect_ratio(&self, ratio: f32) {
        if ratio > 0.0 {
            self.default_screen_aspect_ratio
                .with(|slot| *slot = Some(ratio));
            if let Some(ep) = self.last_endpoint.with(|slot| slot.clone()) {
                if let Ok(streams) = self.streams.read() {
                    if let Some(s) = streams.get(&ep) {
                        if let Ok(mut meta) = s.metadata.write() {
                            meta.screen_aspect_ratio = Some(ratio);
                        }
                    }
                }
            }
        }
    }

    /// 为指定设备（`peer_id`、IP 或 `ip:port`）设置屏幕宽高比，不覆盖其他设备的宽高比状态。
    pub fn set_screen_aspect_ratio_for(&self, target: &str, ratio: f32) {
        if ratio <= 0.0 {
            return;
        }
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.set_screen_aspect_ratio(ratio);
            return;
        }
        self.default_screen_aspect_ratio
            .with(|slot| *slot = Some(ratio));
        self.pending_ratio_by_target
            .lock()
            .insert(trimmed.to_string(), ratio);
        if let Ok(streams) = self.streams.read() {
            for stream in streams.values() {
                if stream.matches_target(trimmed) {
                    if let Ok(mut meta) = stream.metadata.write() {
                        meta.screen_aspect_ratio = Some(ratio);
                    }
                }
            }
        }
    }

    pub fn set_auth_params(
        &self,
        params: Option<crate::services::mirror::protocol::MiPlayCallKey>,
    ) {
        self.default_auth_params.with(|slot| *slot = params);
    }

    /// 为指定设备（`peer_id`、IP 或 `ip:port`）配置 MiPlay RTSP 鉴权与 AES 流解密密钥。
    pub fn set_auth_params_for(
        &self,
        target: &str,
        params: Option<crate::services::mirror::protocol::MiPlayCallKey>,
    ) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.set_auth_params(params);
            return;
        }
        if let Ok(mut pending) = self.pending_auth_by_target.write() {
            if let Some(p) = &params {
                pending.insert(trimmed.to_string(), p.clone());
            } else {
                pending.remove(trimmed);
            }
        }
        if let Ok(streams) = self.streams.read() {
            for stream in streams.values() {
                if stream.matches_target(trimmed) {
                    if let Ok(mut meta) = stream.metadata.write() {
                        meta.auth_params = params.clone();
                    }
                }
            }
        }
    }

    fn take_auth_params_for_start(
        &self,
        peer: Option<&str>,
        endpoint: &str,
        ip: &str,
    ) -> Option<crate::services::mirror::protocol::MiPlayCallKey> {
        let mut pending = self.pending_auth_by_target.write().ok()?;
        // 已知认证对端时不得回退到其他设备或旧 IP 的密钥；每次启动消费本轮信令参数。
        match peer {
            Some(peer) => pending.remove(peer),
            None => pending
                .remove(endpoint)
                .or_else(|| pending.remove(ip))
                .or_else(|| self.default_auth_params.with(|slot| slot.clone())),
        }
    }

    /// 请求所有活跃手机的 `WifiDisplaySource` 立即编码 IDR 关键帧。
    pub fn request_idr(&self) {
        if let Ok(streams) = self.streams.read() {
            for stream in streams.values() {
                if stream.streaming.load(Ordering::Acquire) {
                    stream.idr_requested.store(true, Ordering::Release);
                }
            }
        }
    }

    /// 仅通知同一屏幕当前媒体代次请求关键帧，尺寸变化时同步更新画面比例。
    pub(crate) fn update_screen(&self, key: &MirrorScreenKey, ratio: Option<f32>) {
        let Ok(streams) = self.streams.read() else {
            return;
        };
        for stream in streams.values() {
            if !stream
                .media_ticket
                .as_ref()
                .is_some_and(|t| t.screen() == Some(key) && t.is_current())
            {
                continue;
            }
            if let Some(ratio) = ratio.filter(|v| *v > 0.0) {
                if let Ok(mut meta) = stream.metadata.write() {
                    meta.screen_aspect_ratio = Some(ratio);
                }
            }
            stream.idr_requested.store(true, Ordering::Release);
        }
    }

    /// 兼容设备级请求。只有显式空目标可以广播，未知设备或端点不影响其余屏幕。
    pub fn request_idr_for(&self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.request_idr();
            return;
        }
        if let Ok(streams) = self.streams.read() {
            for stream in streams.values() {
                if stream.matches_target(trimmed) && stream.streaming.load(Ordering::Acquire) {
                    stream.idr_requested.store(true, Ordering::Release);
                }
            }
        }
    }

    /// 返回主活跃流（或最近启动流）的统计快照，视频帧与字节数汇总所有并发活跃流。
    pub fn stats(&self) -> MiPlayStreamStats {
        let Ok(streams) = self.streams.read() else {
            return MiPlayStreamStats {
                screen_aspect_ratio: self.default_screen_aspect_ratio.with(|slot| *slot),
                audio_enabled: self.default_audio_enabled.load(Ordering::Acquire),
                ..Default::default()
            };
        };
        let last_ep = self.last_endpoint.with(|slot| slot.clone());
        let primary = last_ep
            .as_ref()
            .and_then(|ep| streams.get(ep))
            .filter(|s| s.streaming.load(Ordering::Acquire))
            .or_else(|| {
                streams
                    .values()
                    .find(|s| s.streaming.load(Ordering::Acquire))
            })
            .or_else(|| last_ep.as_ref().and_then(|ep| streams.get(ep)))
            .or_else(|| streams.values().next());

        let Some(primary) = primary else {
            return MiPlayStreamStats {
                screen_aspect_ratio: self.default_screen_aspect_ratio.with(|slot| *slot),
                audio_enabled: self.default_audio_enabled.load(Ordering::Acquire),
                ..Default::default()
            };
        };
        primary.stats()
    }

    /// 查询指定设备（`peer_id`、IP 或 `ip:port`）的 RTSP / MPEG-TS 流统计信息。
    pub fn stats_for(&self, target: &str) -> Option<MiPlayStreamStats> {
        let streams = self.streams.read().ok()?;
        streams
            .values()
            .find(|s| s.matches_target(target) && s.streaming.load(Ordering::Acquire))
            .or_else(|| streams.values().find(|s| s.matches_target(target)))
            .map(|s| s.stats())
    }

    /// 返回全部活跃或最近投屏流的统计信息列表（键为 `endpoint`，同时包含关联的 `peer_id` 键）。
    pub fn all_stats(&self) -> HashMap<String, MiPlayStreamStats> {
        let Ok(streams) = self.streams.read() else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        for (ep, stream) in streams.iter() {
            let st = stream.stats();
            out.insert(ep.0.clone(), st.clone());
            out.insert(stream.source_ip.clone(), st.clone());
            if let Ok(meta) = stream.metadata.read() {
                if let Some(pid) = meta.peer_id.as_deref() {
                    if !pid.is_empty() {
                        out.insert(pid.to_string(), st);
                    }
                }
            }
        }
        out
    }

    /// 接收器兼容查询：已绑定流读取操作凭据；独立接收器使用 RTSP 自身阶段。
    pub(super) fn media_state(&self, target: Option<&str>) -> Option<CastSessionState> {
        let streams = self.streams.read().ok()?;
        streams
            .values()
            .filter(|stream| target.is_none_or(|target| stream.matches_target(target)))
            .map(|stream| stream.cast_state())
            .max_by_key(|state| match state {
                CastSessionState::Streaming => 4,
                CastSessionState::Paused => 3,
                CastSessionState::Negotiating => 2,
                CastSessionState::Terminated => 1,
                CastSessionState::Idle => 0,
            })
    }

    fn parse_target_addr(device_key: &str) -> Result<(String, SocketAddr), CastError> {
        let trimmed = device_key.trim();
        if trimmed.is_empty() {
            return Err(CastError::Sink("empty target device endpoint".to_string()));
        }
        let addr_str = if trimmed.contains(':') {
            trimmed.to_string()
        } else {
            format!("{trimmed}:{DEFAULT_MIRROR_RTSP_PORT}")
        };
        let sock_addr: SocketAddr = addr_str.parse().map_err(|e| {
            CastError::Sink(format!("invalid mirror RTSP endpoint '{addr_str}': {e}"))
        })?;
        let ip_only = sock_addr.ip().to_string();
        Ok((ip_only, sock_addr))
    }

    /// 启动指定对端（可选携带 `peer_id`）的 RTSP 投屏接收线程；与其它设备的现有投屏流并行运行。
    pub fn start_for_peer(&self, peer_id: Option<&str>, device_key: &str) -> Result<(), CastError> {
        self.start_for_peer_admitted(peer_id, device_key, None, None)
    }

    pub(super) fn start_for_peer_admitted(
        &self,
        peer_id: Option<&str>,
        device_key: &str,
        operation: Option<&Arc<CastOperation>>,
        auth: Option<Option<crate::services::mirror::protocol::MiPlayCallKey>>,
    ) -> Result<(), CastError> {
        let admitted = || operation.is_none_or(|operation| operation.is_active());
        if !admitted() {
            return Err(CastError::Sink("投屏操作已撤销".into()));
        }
        let (ip_str, sock_addr) = Self::parse_target_addr(device_key)?;
        let endpoint_key = sock_addr.to_string();
        let clean_peer_id = peer_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let stream_key = (
            endpoint_key.clone(),
            operation.and_then(|op| op.screen.get()).cloned(),
        );
        if let Some(existing) = self
            .streams
            .read()
            .map_err(|e| CastError::Sink(e.to_string()))?
            .get(&stream_key)
            .cloned()
        {
            if existing.streaming.load(Ordering::Acquire)
                && existing
                    .media_ticket
                    .as_ref()
                    .is_none_or(MediaTicket::is_current)
                && operation.is_none_or(|operation| {
                    existing
                        .operation
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, operation))
                })
            {
                if let Some(pid) = clean_peer_id {
                    if let Ok(mut meta) = existing.metadata.write() {
                        meta.peer_id = Some(pid);
                    }
                }
                info!(%sock_addr, "MiPlayCastSink already streaming from endpoint; ignoring duplicate start");
                return Ok(());
            }
        }

        let stream = TcpStream::connect_timeout(&sock_addr, self.connect_timeout)
            .map_err(|e| CastError::Sink(format!("RTSP connect to {sock_addr} failed: {e}")))?;
        if !admitted() {
            return Err(CastError::Sink("投屏操作已撤销".into()));
        }
        let sock2 = socket2::Socket::from(stream);
        // 1 MiB 接收缓冲足以容纳突发 IDR 关键帧，同时避免过大内核队列造成数帧的缓冲区膨胀延迟。
        let _ = sock2.set_recv_buffer_size(1024 * 1024);
        let _ = sock2.set_tcp_nodelay(true);
        let stream: TcpStream = sock2.into();
        enable_tcp_quickack(&stream);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));

        let ratio = if let Some(op) = operation.filter(|op| op.screen.get().is_some()) {
            op.aspect_ratio.with(|slot| *slot)
        } else {
            let pending = self.pending_ratio_by_target.lock();
            pending
                .get(&endpoint_key)
                .or_else(|| pending.get(&ip_str))
                .or_else(|| clean_peer_id.as_deref().and_then(|pid| pending.get(pid)))
                .copied()
                .or_else(|| self.default_screen_aspect_ratio.with(|slot| *slot))
        };
        let auth_params = auth.unwrap_or_else(|| {
            self.take_auth_params_for_start(clean_peer_id.as_deref(), &endpoint_key, &ip_str)
        });

        let initial_audio_enabled = {
            let pending = self.pending_audio_by_target.lock();
            pending
                .get(&endpoint_key)
                .or_else(|| pending.get(&ip_str))
                .or_else(|| clean_peer_id.as_deref().and_then(|pid| pending.get(pid)))
                .copied()
                .unwrap_or_else(|| self.default_audio_enabled.load(Ordering::Acquire))
        };

        let mut ep_stream = MiPlayEndpointStream::new(
            endpoint_key.clone(),
            ip_str.clone(),
            clean_peer_id,
            ratio,
            auth_params.clone(),
            initial_audio_enabled,
        );
        ep_stream.operation = operation.cloned();
        if let Some(screen) = operation.filter(|op| op.screen.get().is_some()) {
            ep_stream.audio_enabled = screen.audio_enabled.clone();
            ep_stream.idr_requested = screen.idr_requested.clone();
        }
        let (ep_stream, retired) = {
            let mut streams = self
                .streams
                .write()
                .map_err(|e| CastError::Sink(e.to_string()))?;
            if !admitted() {
                return Err(CastError::Sink("投屏操作已撤销".into()));
            }
            if let Some(operation) = operation {
                ep_stream.media_ticket = Some(
                    operation
                        .attach_media(&endpoint_key)
                        .ok_or_else(|| CastError::Sink("投屏操作已撤销".into()))?,
                );
            }
            let ep_stream = Arc::new(ep_stream);
            let mut retired = Vec::new();
            // 同一操作换端点时撤销旧媒体工作者；新凭据已接管，旧工作者的完成回调无权结算。
            for previous in streams.values().filter(|stream| {
                operation.is_some_and(|operation| {
                    stream
                        .operation
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, operation))
                })
            }) {
                previous.stop_flag.store(true, Ordering::Release);
                previous.streaming.store(false, Ordering::Release);
            }
            streams.retain(|_, stream| {
                stream
                    .media_ticket
                    .as_ref()
                    .is_none_or(MediaTicket::is_current)
            });
            if let Some(existing) = streams.insert(stream_key.clone(), Arc::clone(&ep_stream)) {
                existing.stop_flag.store(true, Ordering::Release);
                existing.streaming.store(false, Ordering::Release);
                if let Some(ticket) = &existing.media_ticket {
                    retired.push(ticket.clone());
                }
            }
            (ep_stream, retired)
        };
        for ticket in retired {
            ticket.finish();
        }
        self.last_endpoint.with(|slot| *slot = Some(stream_key));

        let streaming = Arc::clone(&ep_stream.streaming);
        let stop_flag = Arc::clone(&ep_stream.stop_flag);
        let idr_requested = Arc::clone(&ep_stream.idr_requested);
        let audio_enabled = Arc::clone(&ep_stream.audio_enabled);
        let metadata = Arc::clone(&ep_stream.metadata);
        let video_frames = Arc::clone(&ep_stream.video_frames);
        let audio_frames = Arc::clone(&ep_stream.audio_frames);
        let keyframes = Arc::clone(&ep_stream.keyframes);
        let bytes_received = Arc::clone(&ep_stream.bytes_received);
        let packet_loss_count = Arc::clone(&ep_stream.packet_loss_count);
        let frame_cb = self.frame_callback.with(|slot| slot.clone());
        let video_window_enabled = self.video_window_enabled.load(Ordering::Acquire);
        let window_context = self
            .window_context
            .with(|slot| slot.for_media(ep_stream.media_ticket.clone()));
        let guard = MediaWorkerGuard {
            ticket: ep_stream.media_ticket.clone(),
            streaming: streaming.clone(),
        };

        let trace = operation.map(|op| op.trace).unwrap_or_else(|| {
            crate::host::logging::Trace::background(crate::host::logging::Operation::Mirror)
        });
        std::thread::Builder::new()
            .name(format!("xiaomi-miplay-rtsp-{ip_str}"))
            .spawn(move || trace.run(|| {
                let _guard = guard;
                run_rtsp_sink_loop(
                    stream,
                    ip_str,
                    streaming,
                    stop_flag,
                    idr_requested,
                    audio_enabled,
                    metadata,
                    video_frames,
                    audio_frames,
                    keyframes,
                    bytes_received,
                    packet_loss_count,
                    frame_cb,
                    video_window_enabled,
                    auth_params,
                    window_context,
                    _guard.ticket.as_ref(),
                );
            }))
            .map_err(|e| CastError::Sink(format!("failed to spawn RTSP sink worker: {e}")))?;

        Ok(())
    }
}

impl CastSink for MiPlayCastSink {
    fn protocol(&self) -> CastProtocol {
        CastProtocol::LyraLan
    }

    fn start(&self, device_key: &str) -> Result<(), CastError> {
        self.start_for_peer(None, device_key)
    }

    fn stop(&self) -> Result<(), CastError> {
        self.pending_auth_by_target.teardown(|pending| pending.clear());
        self.default_auth_params.with(|slot| *slot = None);
        self.streams.teardown(|streams| {
            for stream in streams.values() {
                stream.stop_flag.store(true, Ordering::Release);
                stream.streaming.store(false, Ordering::Release);
                if let Some(ticket) = &stream.media_ticket {
                    ticket.finish();
                }
            }
        });
        Ok(())
    }

    fn is_streaming(&self) -> bool {
        self.media_state(None) == Some(CastSessionState::Streaming)
    }
}

#[cfg(test)]
mod auth_scope_tests {
    use super::*;
    use crate::services::mirror::protocol::MiPlayCallKey;

    #[test]
    fn unknown_idr_target_never_falls_back_to_broadcast() {
        let sink = MiPlayCastSink::new();
        let stream = Arc::new(MiPlayEndpointStream::new(
            "fixture-endpoint".into(), "fixture-host".into(),
            Some("fixture-device".into()), None, None, true,
        ));
        sink.streams.write().unwrap().insert((stream.endpoint.clone(), None), stream.clone());
        sink.request_idr_for("fixture-missing");
        assert!(!stream.idr_requested.load(Ordering::Acquire));
        sink.request_idr_for("");
        assert!(stream.idr_requested.load(Ordering::Acquire));
    }

    #[test]
    fn pending_miplay_auth_is_peer_scoped_and_consumed_once() {
        let sink = MiPlayCastSink::new();
        let key = MiPlayCallKey {
            auth_key: "fixture-auth".into(),
            ..Default::default()
        };
        sink.set_auth_params_for("FIXTURE_A", Some(key.clone()));
        assert!(sink
            .take_auth_params_for_start(Some("FIXTURE_B"), "192.0.2.1:7236", "192.0.2.1")
            .is_none());
        assert!(sink
            .take_auth_params_for_start(None, "192.0.2.1:7236", "192.0.2.1")
            .is_none());
        assert_eq!(
            sink.take_auth_params_for_start(Some("FIXTURE_A"), "192.0.2.1:7236", "192.0.2.1"),
            Some(key)
        );
        assert!(sink
            .take_auth_params_for_start(Some("FIXTURE_A"), "192.0.2.1:7236", "192.0.2.1")
            .is_none());
    }

    #[test]
    fn rtsp_worker_start_is_not_media_success_and_failure_is_terminal() {
        let sink = MiPlayCastSink::new();
        let endpoint = "192.0.2.1:7236";
        let stream = Arc::new(MiPlayEndpointStream::new(
            endpoint.into(),
            "192.0.2.1".into(),
            Some("FIXTURE_A".into()),
            None,
            None,
            true,
        ));
        sink.streams
            .write()
            .unwrap()
            .insert((endpoint.into(), None), stream.clone());
        assert_eq!(
            sink.media_state(Some("FIXTURE_A")),
            Some(CastSessionState::Negotiating)
        );
        assert!(!sink.is_streaming());
        stream.metadata.write().unwrap().rtsp_phase = Some(RtspPhase::OptionsExchanged);
        assert_eq!(sink.media_state(None), Some(CastSessionState::Negotiating));
        stream.metadata.write().unwrap().rtsp_phase = Some(RtspPhase::Playing);
        assert_eq!(sink.media_state(None), Some(CastSessionState::Streaming));
        assert!(sink.is_streaming());
        stream.metadata.write().unwrap().rtsp_phase = Some(RtspPhase::Paused);
        assert_eq!(sink.media_state(None), Some(CastSessionState::Paused));
        stream.streaming.store(false, Ordering::Release);
        assert_eq!(sink.media_state(None), Some(CastSessionState::Terminated));
        assert!(!sink.is_streaming());
        assert_eq!(sink.media_state(Some("FIXTURE_B")), None);
    }
}
