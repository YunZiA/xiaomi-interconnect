//! Cast session coordination and `MiPlayCastSink` RTSP/MPEG-TS receiver backend.
//!
//! Coordinates:
//! - `CastProtocol` (`"lyra_lan"`, `"miplay"`, AirPlay, Miracast, DLNA)
//! - `CastSink` trait and `CastSession` state machine
//! - `MiPlayCastSink`: real TCP WFD RTSP + interleaved RTP/MPEG-2 TS receiver
//!   that connects to the phone's `WifiDisplaySource` (default port `7236`),
//!   completes the M1–M7 handshake, demuxes H.264/HEVC Annex-B video and
//!   ADTS AAC/PCM audio frames, and supports on-demand `wfd_idr_request`
//!   keyframe requests.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::rtp_receiver::{AudioCodec, DemuxedMediaFrame, MpegTsDemuxer, RtpReceiver, VideoCodec};
use super::rtsp_sink::{
    NegotiatedWfdParams, RtpTransportMode, RtspPhase, RtspStreamDeframer, RtspStreamFrame,
    WfdRtspSession,
};
use super::signaling::DEFAULT_MIRROR_RTSP_PORT;

/// `cast_protocol` values observed in `MirrorCastManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CastProtocol {
    /// Xiaomi LYRA LAN transport (`"lyra_lan"`).
    LyraLan,
    /// Xiaomi MiPlay (`"miplay"`).
    MiPlay,
    /// Apple AirPlay (`_airplay._tcp`, `_raop._tcp`; hpplay SDK).
    AirPlay,
    /// Wi-Fi Display / Miracast.
    Miracast,
    /// DLNA/UPnP (`_airkan._tcp`, `_miplay_lan._tcp`).
    Dlna,
    /// A protocol this peer does not know.
    Unknown,
}

impl CastProtocol {
    /// Parse the APK's `cast_protocol` string.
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

/// Why a cast could not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CastError {
    /// No receiver backend was injected by the host.
    NoSink,
    /// The backend rejected or failed the session.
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

/// A real cast receiver (AirPlay/Miracast/DLNA/Lyra) wired by the host.
pub trait CastSink: Send + Sync {
    fn protocol(&self) -> CastProtocol;
    /// Start receiving `device_key`'s stream (either `"ip:port"` or `"ip"`).
    fn start(&self, device_key: &str) -> Result<(), CastError>;
    fn stop(&self) -> Result<(), CastError>;
    /// Whether media is actually flowing.
    fn is_streaming(&self) -> bool;
}

fn default_audio_enabled_true() -> bool {
    true
}

/// Snapshot of live MiPlay RTSP / MPEG-TS streaming telemetry.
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

/// Callback invoked for each demuxed video or audio frame from the MPEG-2 TS stream.
pub type MediaFrameCallback = Arc<dyn Fn(&DemuxedMediaFrame) + Send + Sync>;

/// 单台设备（或单个 RTSP 端点）的独立投屏流状态。
struct MiPlayEndpointStream {
    endpoint: String,
    source_ip: String,
    peer_id: RwLock<Option<String>>,
    streaming: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    idr_requested: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    rtsp_phase: Arc<RwLock<Option<RtspPhase>>>,
    negotiated: Arc<RwLock<Option<NegotiatedWfdParams>>>,
    screen_aspect_ratio: Arc<RwLock<Option<f32>>>,
    auth_params: Arc<RwLock<Option<super::protocol::MiPlayCallKey>>>,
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
        auth_params: Option<super::protocol::MiPlayCallKey>,
        audio_enabled: bool,
    ) -> Self {
        Self {
            endpoint,
            source_ip,
            peer_id: RwLock::new(peer_id),
            streaming: Arc::new(AtomicBool::new(true)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            idr_requested: Arc::new(AtomicBool::new(false)),
            audio_enabled: Arc::new(AtomicBool::new(audio_enabled)),
            rtsp_phase: Arc::new(RwLock::new(Some(RtspPhase::Init))),
            negotiated: Arc::new(RwLock::new(None)),
            screen_aspect_ratio: Arc::new(RwLock::new(screen_aspect_ratio)),
            auth_params: Arc::new(RwLock::new(auth_params)),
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
        let bare_ip = t
            .rsplit_once(':')
            .and_then(|(h, p)| {
                if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                    Some(h)
                } else {
                    None
                }
            })
            .unwrap_or(t);
        self.endpoint.eq_ignore_ascii_case(t)
            || self.source_ip.eq_ignore_ascii_case(t)
            || self.source_ip.eq_ignore_ascii_case(bare_ip)
            || self
                .peer_id
                .read()
                .unwrap()
                .as_deref()
                .is_some_and(|pid| pid.eq_ignore_ascii_case(t) || pid.eq_ignore_ascii_case(bare_ip))
    }

    fn stats(&self) -> MiPlayStreamStats {
        MiPlayStreamStats {
            source_endpoint: Some(self.endpoint.clone()),
            rtsp_phase: *self.rtsp_phase.read().unwrap(),
            negotiated: self.negotiated.read().unwrap().clone(),
            screen_aspect_ratio: *self.screen_aspect_ratio.read().unwrap(),
            audio_enabled: self.audio_enabled.load(Ordering::Acquire),
            video_frames: self.video_frames.load(Ordering::Relaxed),
            audio_frames: self.audio_frames.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            packet_loss_count: self.packet_loss_count.load(Ordering::Relaxed),
        }
    }
}

/// 内置小米 Lyra / MiPlay WFD RTSP + MPEG-2 TS 投屏接收器（支持多台设备并发接收与独立渲染窗口）。
pub struct MiPlayCastSink {
    /// 按 `ip:port` 索引的多路并发投屏流。
    streams: RwLock<HashMap<String, Arc<MiPlayEndpointStream>>>,
    /// 最近一次启动的端点键，用于兼容无参查询。
    last_endpoint: RwLock<Option<String>>,
    default_screen_aspect_ratio: RwLock<Option<f32>>,
    default_auth_params: RwLock<Option<super::protocol::MiPlayCallKey>>,
    default_audio_enabled: AtomicBool,
    pending_ratio_by_target: RwLock<HashMap<String, f32>>,
    pending_auth_by_target: RwLock<HashMap<String, super::protocol::MiPlayCallKey>>,
    pending_audio_by_target: RwLock<HashMap<String, bool>>,
    frame_callback: Mutex<Option<MediaFrameCallback>>,
    video_window_enabled: Arc<AtomicBool>,
    connect_timeout: Duration,
}

impl Default for MiPlayCastSink {
    fn default() -> Self {
        Self::new()
    }
}

impl MiPlayCastSink {
    pub fn new() -> Self {
        Self {
            streams: RwLock::new(HashMap::new()),
            last_endpoint: RwLock::new(None),
            default_screen_aspect_ratio: RwLock::new(None),
            default_auth_params: RwLock::new(None),
            default_audio_enabled: AtomicBool::new(true),
            pending_ratio_by_target: RwLock::new(HashMap::new()),
            pending_auth_by_target: RwLock::new(HashMap::new()),
            pending_audio_by_target: RwLock::new(HashMap::new()),
            frame_callback: Mutex::new(None),
            video_window_enabled: Arc::new(AtomicBool::new(!cfg!(test))),
            connect_timeout: Duration::from_secs(5),
        }
    }

    /// 设置全局/默认桌面端投屏声音播放开关，并同步应用到所有活跃流。
    pub fn set_audio_enabled(&self, enabled: bool) {
        self.default_audio_enabled.store(enabled, Ordering::Release);
        for stream in self.streams.read().unwrap().values() {
            stream.audio_enabled.store(enabled, Ordering::Release);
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
            let mut pending = self.pending_audio_by_target.write().unwrap();
            pending.insert(trimmed.to_string(), enabled);
            if !bare.eq_ignore_ascii_case(trimmed) {
                pending.insert(bare.to_string(), enabled);
            }
        }
        let streams = self.streams.read().unwrap();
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

    /// 查询指定设备当前是否允许在电脑端解码播放投屏音频。
    pub fn is_audio_enabled_for(&self, target: &str) -> bool {
        let trimmed = target.trim();
        if !trimmed.is_empty() {
            let streams = self.streams.read().unwrap();
            if let Some(stream) = streams
                .values()
                .find(|s| s.matches_target(trimmed) && s.streaming.load(Ordering::Acquire))
                .or_else(|| streams.values().find(|s| s.matches_target(trimmed)))
            {
                return stream.audio_enabled.load(Ordering::Acquire);
            }
            if let Some(&pending) = self.pending_audio_by_target.read().unwrap().get(trimmed) {
                return pending;
            }
        }
        self.default_audio_enabled.load(Ordering::Acquire)
    }

    pub fn set_video_window_enabled(&self, enabled: bool) {
        self.video_window_enabled.store(enabled, Ordering::Release);
    }

    pub fn set_frame_callback(&self, cb: MediaFrameCallback) {
        *self.frame_callback.lock().unwrap() = Some(cb);
    }

    pub fn set_screen_aspect_ratio(&self, ratio: f32) {
        if ratio > 0.0 {
            *self.default_screen_aspect_ratio.write().unwrap() = Some(ratio);
            if let Some(ep) = self.last_endpoint.read().unwrap().as_deref() {
                if let Some(s) = self.streams.read().unwrap().get(ep) {
                    *s.screen_aspect_ratio.write().unwrap() = Some(ratio);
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
        *self.default_screen_aspect_ratio.write().unwrap() = Some(ratio);
        self.pending_ratio_by_target
            .write()
            .unwrap()
            .insert(trimmed.to_string(), ratio);
        for stream in self.streams.read().unwrap().values() {
            if stream.matches_target(trimmed) {
                *stream.screen_aspect_ratio.write().unwrap() = Some(ratio);
            }
        }
    }

    pub fn set_auth_params(&self, params: Option<super::protocol::MiPlayCallKey>) {
        *self.default_auth_params.write().unwrap() = params;
    }

    /// 为指定设备（`peer_id`、IP 或 `ip:port`）配置 MiPlay RTSP 鉴权与 AES 流解密密钥。
    pub fn set_auth_params_for(
        &self,
        target: &str,
        params: Option<super::protocol::MiPlayCallKey>,
    ) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.set_auth_params(params);
            return;
        }
        *self.default_auth_params.write().unwrap() = params.clone();
        let mut pending = self.pending_auth_by_target.write().unwrap();
        if let Some(p) = &params {
            pending.insert(trimmed.to_string(), p.clone());
        } else {
            pending.remove(trimmed);
        }
        drop(pending);
        for stream in self.streams.read().unwrap().values() {
            if stream.matches_target(trimmed) {
                *stream.auth_params.write().unwrap() = params.clone();
            }
        }
    }

    /// 请求所有活跃手机的 `WifiDisplaySource` 立即编码 IDR 关键帧。
    pub fn request_idr(&self) {
        for stream in self.streams.read().unwrap().values() {
            if stream.streaming.load(Ordering::Acquire) {
                stream.idr_requested.store(true, Ordering::Release);
            }
        }
    }

    /// 请求指定设备（`peer_id`、IP 或 `ip:port`）立即编码 IDR 关键帧。
    pub fn request_idr_for(&self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.request_idr();
            return;
        }
        let mut matched = false;
        for stream in self.streams.read().unwrap().values() {
            if stream.matches_target(trimmed) && stream.streaming.load(Ordering::Acquire) {
                stream.idr_requested.store(true, Ordering::Release);
                matched = true;
            }
        }
        if !matched {
            self.request_idr();
        }
    }

    /// 返回主活跃流（或最近启动流）的统计快照，视频帧与字节数汇总所有并发活跃流。
    pub fn stats(&self) -> MiPlayStreamStats {
        let streams = self.streams.read().unwrap();
        let last_ep = self.last_endpoint.read().unwrap().clone();
        let primary = last_ep
            .as_deref()
            .and_then(|ep| streams.get(ep))
            .filter(|s| s.streaming.load(Ordering::Acquire))
            .or_else(|| {
                streams
                    .values()
                    .find(|s| s.streaming.load(Ordering::Acquire))
            })
            .or_else(|| last_ep.as_deref().and_then(|ep| streams.get(ep)))
            .or_else(|| streams.values().next());

        let Some(primary) = primary else {
            return MiPlayStreamStats {
                screen_aspect_ratio: *self.default_screen_aspect_ratio.read().unwrap(),
                audio_enabled: self.default_audio_enabled.load(Ordering::Acquire),
                ..Default::default()
            };
        };
        primary.stats()
    }

    /// 查询指定设备（`peer_id`、IP 或 `ip:port`）的 RTSP / MPEG-TS 流统计信息。
    pub fn stats_for(&self, target: &str) -> Option<MiPlayStreamStats> {
        let streams = self.streams.read().unwrap();
        streams
            .values()
            .find(|s| s.matches_target(target) && s.streaming.load(Ordering::Acquire))
            .or_else(|| streams.values().find(|s| s.matches_target(target)))
            .map(|s| s.stats())
    }

    /// 返回全部活跃或最近投屏流的统计信息列表（键为 `endpoint`，同时包含关联的 `peer_id` 键）。
    pub fn all_stats(&self) -> HashMap<String, MiPlayStreamStats> {
        let streams = self.streams.read().unwrap();
        let mut out = HashMap::new();
        for (ep, stream) in streams.iter() {
            let st = stream.stats();
            out.insert(ep.clone(), st.clone());
            out.insert(stream.source_ip.clone(), st.clone());
            if let Some(pid) = stream.peer_id.read().unwrap().as_deref() {
                if !pid.is_empty() {
                    out.insert(pid.to_string(), st);
                }
            }
        }
        out
    }

    /// 判断指定设备是否正在接收 RTSP 投屏流。
    pub fn is_device_streaming(&self, target: &str) -> bool {
        let streams = self.streams.read().unwrap();
        streams
            .values()
            .any(|s| s.matches_target(target) && s.streaming.load(Ordering::Acquire))
    }

    /// 停止指定设备（`peer_id`、IP 或 `ip:port`）的 RTSP 投屏流与窗口，不影响其他在线投屏设备。
    pub fn stop_device(&self, target: &str) -> bool {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            let _ = self.stop();
            return true;
        }
        let mut stopped_any = false;
        for stream in self.streams.read().unwrap().values() {
            if stream.matches_target(trimmed) {
                stream.stop_flag.store(true, Ordering::Release);
                stream.streaming.store(false, Ordering::Release);
                stopped_any = true;
            }
        }
        stopped_any
    }

    /// 返回当前所有处于活跃推流状态的设备标识（含 `peer_id`、IP 与 `endpoint`）。
    pub fn active_identifiers(&self) -> Vec<String> {
        let streams = self.streams.read().unwrap();
        let mut ids = Vec::new();
        let mut push_unique = |s: &str| {
            if !s.is_empty() && !ids.iter().any(|existing: &String| existing.eq_ignore_ascii_case(s)) {
                ids.push(s.to_string());
            }
        };
        for stream in streams.values() {
            if stream.streaming.load(Ordering::Acquire) {
                if let Some(pid) = stream.peer_id.read().unwrap().as_deref() {
                    push_unique(pid);
                }
                push_unique(&stream.source_ip);
                push_unique(&stream.endpoint);
            }
        }
        ids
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
        let sock_addr: SocketAddr = addr_str
            .parse()
            .map_err(|e| CastError::Sink(format!("invalid mirror RTSP endpoint '{addr_str}': {e}")))?;
        let ip_only = sock_addr.ip().to_string();
        Ok((ip_only, sock_addr))
    }

    /// 启动指定对端（可选携带 `peer_id`）的 RTSP 投屏接收线程；与其它设备的现有投屏流并行运行。
    pub fn start_for_peer(&self, peer_id: Option<&str>, device_key: &str) -> Result<(), CastError> {
        let (ip_str, sock_addr) = Self::parse_target_addr(device_key)?;
        let endpoint_key = sock_addr.to_string();
        let clean_peer_id = peer_id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);

        if let Some(existing) = self.streams.read().unwrap().get(&endpoint_key).cloned() {
            if existing.streaming.load(Ordering::Acquire)
                && existing.video_frames.load(Ordering::Relaxed) > 0
            {
                if let Some(pid) = clean_peer_id {
                    *existing.peer_id.write().unwrap() = Some(pid);
                }
                info!(%sock_addr, "MiPlayCastSink already streaming from endpoint; ignoring duplicate start");
                return Ok(());
            }
            // 仅停止同一 `ip:port` 端点的旧连接，保留其它设备的并发投屏流
            existing.stop_flag.store(true, Ordering::Release);
            existing.streaming.store(false, Ordering::Release);
        }

        let stream = TcpStream::connect_timeout(&sock_addr, self.connect_timeout)
            .map_err(|e| CastError::Sink(format!("RTSP connect to {sock_addr} failed: {e}")))?;
        let sock2 = socket2::Socket::from(stream);
        // 1 MiB 接收缓冲足以容纳突发 IDR 关键帧，同时避免过大内核队列造成数帧的缓冲区膨胀延迟。
        let _ = sock2.set_recv_buffer_size(1024 * 1024);
        let _ = sock2.set_tcp_nodelay(true);
        let stream: TcpStream = sock2.into();
        enable_tcp_quickack(&stream);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));

        let ratio = {
            let pending = self.pending_ratio_by_target.read().unwrap();
            pending
                .get(&endpoint_key)
                .or_else(|| pending.get(&ip_str))
                .or_else(|| clean_peer_id.as_deref().and_then(|pid| pending.get(pid)))
                .copied()
                .or_else(|| *self.default_screen_aspect_ratio.read().unwrap())
        };
        let auth_params = {
            let pending = self.pending_auth_by_target.read().unwrap();
            pending
                .get(&endpoint_key)
                .or_else(|| pending.get(&ip_str))
                .or_else(|| clean_peer_id.as_deref().and_then(|pid| pending.get(pid)))
                .cloned()
                .or_else(|| self.default_auth_params.read().unwrap().clone())
        };

        let initial_audio_enabled = {
            let pending = self.pending_audio_by_target.read().unwrap();
            pending
                .get(&endpoint_key)
                .or_else(|| pending.get(&ip_str))
                .or_else(|| clean_peer_id.as_deref().and_then(|pid| pending.get(pid)))
                .copied()
                .unwrap_or_else(|| self.default_audio_enabled.load(Ordering::Acquire))
        };

        let ep_stream = Arc::new(MiPlayEndpointStream::new(
            endpoint_key.clone(),
            ip_str.clone(),
            clean_peer_id,
            ratio,
            auth_params.clone(),
            initial_audio_enabled,
        ));
        self.streams
            .write()
            .unwrap()
            .insert(endpoint_key.clone(), Arc::clone(&ep_stream));
        *self.last_endpoint.write().unwrap() = Some(endpoint_key);

        let streaming = Arc::clone(&ep_stream.streaming);
        let stop_flag = Arc::clone(&ep_stream.stop_flag);
        let idr_requested = Arc::clone(&ep_stream.idr_requested);
        let audio_enabled = Arc::clone(&ep_stream.audio_enabled);
        let rtsp_phase = Arc::clone(&ep_stream.rtsp_phase);
        let negotiated = Arc::clone(&ep_stream.negotiated);
        let video_frames = Arc::clone(&ep_stream.video_frames);
        let audio_frames = Arc::clone(&ep_stream.audio_frames);
        let keyframes = Arc::clone(&ep_stream.keyframes);
        let bytes_received = Arc::clone(&ep_stream.bytes_received);
        let packet_loss_count = Arc::clone(&ep_stream.packet_loss_count);
        let frame_cb = self.frame_callback.lock().unwrap().clone();
        let video_window_enabled = self.video_window_enabled.load(Ordering::Acquire);

        std::thread::Builder::new()
            .name(format!("xiaomi-miplay-rtsp-{ip_str}"))
            .spawn(move || {
                run_rtsp_sink_loop(
                    stream,
                    ip_str,
                    streaming,
                    stop_flag,
                    idr_requested,
                    audio_enabled,
                    rtsp_phase,
                    negotiated,
                    video_frames,
                    audio_frames,
                    keyframes,
                    bytes_received,
                    packet_loss_count,
                    frame_cb,
                    video_window_enabled,
                    auth_params,
                );
            })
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
        for stream in self.streams.read().unwrap().values() {
            stream.stop_flag.store(true, Ordering::Release);
            stream.streaming.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn is_streaming(&self) -> bool {
        self.streams
            .read()
            .unwrap()
            .values()
            .any(|s| s.streaming.load(Ordering::Acquire))
    }
}

/// Build a 16-byte RFC 4585 RTCP Transport Layer Generic NACK (`PT=205, FMT=1`) packet
/// matching `RTPSink::onPacketLost` (`0x172884`) and `RTPSender::parseTSFB` (`0x14d68c`)
/// in `libmirror-jni.so`.
fn build_rtcp_generic_nack(media_ssrc: u32, pid: u16, blp: u16) -> [u8; 16] {
    let ssrc = media_ssrc.to_be_bytes();
    let pid_b = pid.to_be_bytes();
    let blp_b = blp.to_be_bytes();
    [
        0x81, 0xCD, 0x00, 0x03, 0xDE, 0xAD, 0xBE, 0xEF, ssrc[0], ssrc[1], ssrc[2], ssrc[3],
        pid_b[0], pid_b[1], blp_b[0], blp_b[1],
    ]
}

struct RtpReorderBuffer {
    next_seq: Option<u16>,
    last_ssrc: u32,
    pending: std::collections::BTreeMap<u16, (std::time::Instant, Vec<u8>)>,
    nack_sent_at: std::collections::HashMap<u16, std::time::Instant>,
}

impl RtpReorderBuffer {
    fn new() -> Self {
        Self {
            next_seq: None,
            last_ssrc: 0xDEAD_BEEF,
            pending: std::collections::BTreeMap::new(),
            nack_sent_at: std::collections::HashMap::new(),
        }
    }

    fn ingest(&mut self, rtp_packet: &[u8]) -> Vec<Vec<u8>> {
        let Ok((hdr, _)) = RtpReceiver::parse_rtp_header(rtp_packet) else {
            return vec![rtp_packet.to_vec()];
        };
        self.last_ssrc = hdr.ssrc;
        let seq = hdr.sequence_number;
        self.nack_sent_at.remove(&seq);
        let Some(expected) = self.next_seq else {
            self.next_seq = Some(seq.wrapping_add(1));
            return vec![rtp_packet.to_vec()];
        };
        if seq == expected {
            let mut out = vec![rtp_packet.to_vec()];
            let mut cur = expected.wrapping_add(1);
            while let Some((_, pkt)) = self.pending.remove(&cur) {
                self.nack_sent_at.remove(&cur);
                out.push(pkt);
                cur = cur.wrapping_add(1);
            }
            self.next_seq = Some(cur);
            if self.pending.is_empty() {
                self.nack_sent_at.clear();
            }
            return out;
        }
        let diff = seq.wrapping_sub(expected);
        if diff < 256 {
            self.pending
                .entry(seq)
                .or_insert_with(|| (std::time::Instant::now(), rtp_packet.to_vec()));
            if self.pending.len() >= 128 {
                return self.flush_oldest();
            }
            return self.flush_expired();
        }
        if diff < 0x8000 {
            // Large forward jump (>= 256 packets): drain any buffered packets in order and resync.
            let mut out = Vec::with_capacity(self.pending.len() + 1);
            while !self.pending.is_empty() {
                out.extend(self.flush_oldest());
            }
            self.nack_sent_at.clear();
            out.push(rtp_packet.to_vec());
            self.next_seq = Some(seq.wrapping_add(1));
            return out;
        }
        // Late or duplicate packet that already passed `next_seq`: drop it so MPEG-TS continuity isn't corrupted.
        Vec::new()
    }

    /// Generate RFC 4585 RTCP Generic NACK packets for any missing sequence numbers between
    /// `next_seq` and the highest buffered sequence number in `pending`.
    fn pending_nacks(&mut self) -> Vec<[u8; 16]> {
        let Some(expected) = self.next_seq else {
            return Vec::new();
        };
        let Some((&max_seq, _)) = self
            .pending
            .iter()
            .max_by_key(|(&s, _)| s.wrapping_sub(expected))
        else {
            return Vec::new();
        };
        let gap = max_seq.wrapping_sub(expected);
        if gap == 0 || gap >= 128 {
            return Vec::new();
        }
        let now = std::time::Instant::now();
        let mut missing = Vec::new();
        let mut cur = expected;
        while cur != max_seq {
            if !self.pending.contains_key(&cur) {
                let should_send = self
                    .nack_sent_at
                    .get(&cur)
                    .is_none_or(|t| now.duration_since(*t) >= Duration::from_millis(5));
                if should_send {
                    missing.push(cur);
                }
            }
            cur = cur.wrapping_add(1);
        }
        if missing.is_empty() {
            return Vec::new();
        }
        let mut nacks = Vec::new();
        let mut idx = 0;
        while idx < missing.len() {
            let pid = missing[idx];
            self.nack_sent_at.insert(pid, now);
            let mut blp = 0u16;
            idx += 1;
            while idx < missing.len() {
                let delta = missing[idx].wrapping_sub(pid);
                if (1..=16).contains(&delta) {
                    blp |= 1u16 << (delta - 1);
                    self.nack_sent_at.insert(missing[idx], now);
                    idx += 1;
                } else {
                    break;
                }
            }
            nacks.push(build_rtcp_generic_nack(self.last_ssrc, pid, blp));
        }
        nacks
    }

    fn flush_expired(&mut self) -> Vec<Vec<u8>> {
        if self.next_seq.is_none() {
            return Vec::new();
        };
        let mut out = Vec::new();
        while self
            .pending
            .values()
            .any(|(ts, _)| ts.elapsed() >= Duration::from_millis(10))
        {
            let chunk = self.flush_oldest();
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
        }
        out
    }

    fn flush_oldest(&mut self) -> Vec<Vec<u8>> {
        let Some(expected) = self.next_seq else {
            return Vec::new();
        };
        let Some((&best_seq, _)) = self
            .pending
            .iter()
            .min_by_key(|(&s, _)| s.wrapping_sub(expected))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut cur = best_seq;
        while let Some((_, pkt)) = self.pending.remove(&cur) {
            self.nack_sent_at.remove(&cur);
            out.push(pkt);
            cur = cur.wrapping_add(1);
        }
        self.next_seq = Some(cur);
        if self.pending.is_empty() {
            self.nack_sent_at.clear();
        }
        out
    }
}

enum VideoWindowProcess {
    Wgpu(super::wgpu_window::MirrorWgpuWindowHandle),
    Ffplay(FfplayWindowProcess),
}

impl VideoWindowProcess {
    fn codec(&self) -> VideoCodec {
        match self {
            Self::Wgpu(w) => w.codec(),
            Self::Ffplay(f) => f.codec,
        }
    }

    fn spawn_annex_b(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
    ) -> Option<Self> {
        if let Some(wgpu_win) =
            super::wgpu_window::MirrorWgpuWindowHandle::spawn(source_ip, codec, Arc::clone(&stop_flag))
        {
            info!(source_ip, ?codec, "Opened native wgpu YUV420P mirror window");
            return Some(Self::Wgpu(wgpu_win));
        }
        FfplayWindowProcess::spawn_annex_b(source_ip, codec, stop_flag).map(Self::Ffplay)
    }

    fn is_alive(&self) -> bool {
        match self {
            Self::Wgpu(w) => w.is_alive(),
            Self::Ffplay(f) => f.alive.load(Ordering::Acquire),
        }
    }

    fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        match self {
            Self::Wgpu(w) => w.write_video_frame(annex_b, is_keyframe),
            Self::Ffplay(f) => f.write_video_frame(annex_b, is_keyframe),
        }
    }
}

struct FfplayWindowProcess {
    child: std::process::Child,
    codec: VideoCodec,
    first_frame_sent: bool,
    queue: Arc<(
        Mutex<(std::collections::VecDeque<(Vec<u8>, bool)>, bool)>,
        std::sync::Condvar,
    )>,
    alive: Arc<AtomicBool>,
}

impl FfplayWindowProcess {
    fn spawn_annex_b(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
    ) -> Option<Self> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let title = super::wgpu_window::resolve_mirror_device_title(source_ip);
        let codec_fmt = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
        };
        let mut child = Command::new("ffplay")
            .args([
                "-loglevel",
                "warning",
                "-window_title",
                &title,
                "-x",
                "540",
                "-y",
                "1200",
                "-an",
                "-probesize",
                "4096",
                "-analyzeduration",
                "0",
                "-fpsprobesize",
                "0",
                "-fflags",
                "fastseek+flush_packets+discardcorrupt",
                "-flags",
                "low_delay",
                "-err_recognition",
                "explode",
                "-threads",
                "1",
                "-framedrop",
                "-sync",
                "ext",
                "-framerate",
                "120",
                "-vf",
                "setpts=N/(120*TB)",
                "-f",
                codec_fmt,
                "-i",
                "pipe:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        if let Some(stderr) = child.stderr.take() {
            std::thread::Builder::new()
                .name("ffplay-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        if !line.trim().is_empty() {
                            info!(target: "ffplay", "{line}");
                        }
                    }
                })
                .ok();
        }
        let queue = Arc::new((
            Mutex::new((
                std::collections::VecDeque::<(Vec<u8>, bool)>::with_capacity(64),
                false,
            )),
            std::sync::Condvar::new(),
        ));
        let alive = Arc::new(AtomicBool::new(true));
        if let Some(mut stdin) = child.stdin.take() {
            let q_clone = Arc::clone(&queue);
            let alive_clone = Arc::clone(&alive);
            std::thread::Builder::new()
                .name("ffplay-stdin".into())
                .spawn(move || {
                    let (lock, cvar) = &*q_clone;
                    loop {
                        let chunk = {
                            let mut guard = lock.lock().unwrap();
                            while guard.0.is_empty() && !guard.1 {
                                guard = cvar.wait(guard).unwrap();
                            }
                            if guard.1 && guard.0.is_empty() {
                                break;
                            }
                            guard.0.pop_front()
                        };
                        if let Some((bytes, _)) = chunk {
                            if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() {
                                alive_clone.store(false, Ordering::Release);
                                break;
                            }
                        }
                    }
                })
                .ok();
        }
        spawn_x11_touch_listener(source_ip.to_string(), Arc::clone(&alive), stop_flag);
        info!(
            %source_ip,
            codec = codec_fmt,
            "Spawned low-latency ffplay Annex-B mirror window with XInput2 reverse touch"
        );
        Some(Self {
            child,
            codec,
            first_frame_sent: false,
            queue,
            alive,
        })
    }

    fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(Some(_)) = self.child.try_wait() {
            self.alive.store(false, Ordering::Release);
            return false;
        }
        let aud: &[u8] = match self.codec {
            VideoCodec::H264 => &[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0],
            VideoCodec::Hevc => &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50],
        };
        // Append AUD + 1024 zero bytes (`RAW_PACKET_SIZE` in `libavformat/rawdec.c`) so FFmpeg's
        // raw demuxer immediately flushes the AUD to `h264_parser` without waiting for the next frame.
        let mut unit = Vec::with_capacity(annex_b.len() + aud.len());
        unit.extend_from_slice(annex_b);
        if !annex_b.ends_with(aud) {
            unit.extend_from_slice(aud);
        }
        let mut payload = if !self.first_frame_sent {
            self.first_frame_sent = true;
            let mut p = Vec::with_capacity(unit.len() * 2 + 1024);
            p.extend_from_slice(&unit);
            p.extend_from_slice(&unit);
            p
        } else {
            let mut p = Vec::with_capacity(unit.len() + 1024);
            p.extend_from_slice(&unit);
            p
        };
        payload.resize(payload.len() + 1024, 0u8);

        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap();
        if guard.1 {
            return false;
        }
        if is_keyframe && guard.0.len() >= 2 {
            // A fresh keyframe makes all older queued frames obsolete; drop them cleanly
            // so glass-to-glass latency stays minimal.
            guard.0.clear();
        } else if guard.0.len() >= 16 {
            // Only trim up to the most recent queued keyframe so P-frames never lose their reference.
            if let Some(kf_pos) = guard.0.iter().rposition(|(_, kf)| *kf) {
                if kf_pos > 0 {
                    guard.0.drain(..kf_pos);
                }
            }
        }
        guard.0.push_back((payload, is_keyframe));
        cvar.notify_one();
        true
    }

    fn stop(&mut self) {
        self.alive.store(false, Ordering::Release);
        {
            let (lock, cvar) = &*self.queue;
            let mut guard = lock.lock().unwrap();
            guard.0.clear();
            guard.1 = true;
            cvar.notify_all();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for FfplayWindowProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "linux")]
fn spawn_x11_touch_listener(
    source_ip: String,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("mirror-x11-touch".into())
        .spawn(move || unsafe {
            run_x11_touch_loop(source_ip, alive, stop_flag);
        })
        .ok();
}

#[cfg(not(target_os = "linux"))]
fn spawn_x11_touch_listener(
    _source_ip: String,
    _alive: Arc<AtomicBool>,
    _stop_flag: Arc<AtomicBool>,
) {
}
#[cfg(target_os = "linux")]
#[repr(C)]
struct XClassHint {
    res_name: *mut libc::c_char,
    res_class: *mut libc::c_char,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct XIEventMask {
    deviceid: libc::c_int,
    mask_len: libc::c_int,
    mask: *mut libc::c_uchar,
}

#[cfg(target_os = "linux")]
unsafe fn run_x11_touch_loop(
    source_ip: String,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    use crate::services::mirror::protocol::{
        command_type, FingerCoord, MirrorCastMessage, ProtoCommand, ProtoFinger,
    };

    let x11 = libc::dlopen(b"libX11.so.6\0".as_ptr() as *const _, libc::RTLD_LAZY);
    let xi = libc::dlopen(b"libXi.so.6\0".as_ptr() as *const _, libc::RTLD_LAZY);
    if x11.is_null() || xi.is_null() {
        return;
    }

    type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
    type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XDefaultRootWindowFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong;
    type XQueryTreeFn = unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *mut libc::c_ulong,
        *mut libc::c_ulong,
        *mut *mut libc::c_ulong,
        *mut libc::c_uint,
    ) -> libc::c_int;
    type XGetClassHintFn =
        unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, *mut XClassHint) -> libc::c_int;
    type XFreeFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XGetGeometryFn = unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *mut libc::c_ulong,
        *mut libc::c_int,
        *mut libc::c_int,
        *mut libc::c_uint,
        *mut libc::c_uint,
        *mut libc::c_uint,
        *mut libc::c_uint,
    ) -> libc::c_int;
    type XPendingFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XNextEventFn = unsafe extern "C" fn(*mut libc::c_void, *mut [u8; 192]) -> libc::c_int;
    type XGetEventDataFn = unsafe extern "C" fn(*mut libc::c_void, *mut u8) -> libc::c_int;
    type XFreeEventDataFn = unsafe extern "C" fn(*mut libc::c_void, *mut u8);
    type XFlushFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XISelectEventsFn = unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *const XIEventMask,
        libc::c_int,
    ) -> libc::c_int;

    macro_rules! sym {
        ($lib:expr, $name:literal, $ty:ty) => {{
            let p = libc::dlsym($lib, concat!($name, "\0").as_ptr() as *const _);
            if p.is_null() {
                return;
            }
            std::mem::transmute::<*mut libc::c_void, $ty>(p)
        }};
    }

    let x_open_display = sym!(x11, "XOpenDisplay", XOpenDisplayFn);
    let x_close_display = sym!(x11, "XCloseDisplay", XCloseDisplayFn);
    let x_default_root = sym!(x11, "XDefaultRootWindow", XDefaultRootWindowFn);
    let x_query_tree = sym!(x11, "XQueryTree", XQueryTreeFn);
    let x_get_class_hint = sym!(x11, "XGetClassHint", XGetClassHintFn);
    let x_free = sym!(x11, "XFree", XFreeFn);
    let x_get_geometry = sym!(x11, "XGetGeometry", XGetGeometryFn);
    let x_pending = sym!(x11, "XPending", XPendingFn);
    let x_next_event = sym!(x11, "XNextEvent", XNextEventFn);
    let x_get_event_data = sym!(x11, "XGetEventData", XGetEventDataFn);
    let x_free_event_data = sym!(x11, "XFreeEventData", XFreeEventDataFn);
    let x_flush = sym!(x11, "XFlush", XFlushFn);
    let xi_select_events = sym!(xi, "XISelectEvents", XISelectEventsFn);

    let dpy = x_open_display(std::ptr::null());
    if dpy.is_null() {
        return;
    }
    let root = x_default_root(dpy);

    unsafe fn find_ffplay_window(
        dpy: *mut libc::c_void,
        win: libc::c_ulong,
        x_query_tree: XQueryTreeFn,
        x_get_class_hint: XGetClassHintFn,
        x_free: XFreeFn,
    ) -> Option<libc::c_ulong> {
        let mut hint = XClassHint {
            res_name: std::ptr::null_mut(),
            res_class: std::ptr::null_mut(),
        };
        if x_get_class_hint(dpy, win, &mut hint) != 0 {
            let mut matched = false;
            if !hint.res_name.is_null() {
                let s = std::ffi::CStr::from_ptr(hint.res_name).to_bytes();
                if s == b"ffplay" {
                    matched = true;
                }
                x_free(hint.res_name as *mut _);
            }
            if !hint.res_class.is_null() {
                x_free(hint.res_class as *mut _);
            }
            if matched {
                return Some(win);
            }
        }
        let mut root_ret = 0;
        let mut parent_ret = 0;
        let mut children: *mut libc::c_ulong = std::ptr::null_mut();
        let mut nchildren = 0;
        if x_query_tree(
            dpy,
            win,
            &mut root_ret,
            &mut parent_ret,
            &mut children,
            &mut nchildren,
        ) == 0
        {
            return None;
        }
        let mut found = None;
        if !children.is_null() {
            for i in (0..nchildren as usize).rev() {
                let child = *children.add(i);
                if let Some(w) =
                    find_ffplay_window(dpy, child, x_query_tree, x_get_class_hint, x_free)
                {
                    found = Some(w);
                    break;
                }
            }
            x_free(children as *mut _);
        }
        found
    }

    let mut target_win = None;
    for _ in 0..80 {
        if !alive.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            x_close_display(dpy);
            return;
        }
        if let Some(w) = find_ffplay_window(dpy, root, x_query_tree, x_get_class_hint, x_free) {
            target_win = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    let Some(ffplay_win) = target_win else {
        x_close_display(dpy);
        return;
    };

    // XI_ButtonPress = 4, XI_ButtonRelease = 5, XI_Motion = 6
    let mut mask_bytes = [0u8; 4];
    mask_bytes[0] = (1 << 4) | (1 << 5) | (1 << 6);
    let evmask = XIEventMask {
        deviceid: 1, // XIAllMasterDevices
        mask_len: 4,
        mask: mask_bytes.as_mut_ptr(),
    };
    xi_select_events(dpy, ffplay_win, &evmask, 1);
    x_flush(dpy);
    info!(window_id = format_args!("0x{ffplay_win:x}"), "Attached XInput2 reverse touch listener to mirror window");

    let mut left_down = false;
    let mut last_move = std::time::Instant::now();
    let mut xev = [0u8; 192];

    while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
        if x_pending(dpy) <= 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        x_next_event(dpy, &mut xev);
        let ev_type = *(xev.as_ptr() as *const libc::c_int);
        // GenericEvent == 35
        if ev_type != 35 {
            continue;
        }
        if x_get_event_data(dpy, xev.as_mut_ptr()) == 0 {
            continue;
        }
        let evtype = *(xev.as_ptr().add(36) as *const libc::c_int);
        let data_ptr = *(xev.as_ptr().add(48) as *const *const u8);
        if !data_ptr.is_null() && (evtype == 4 || evtype == 5 || evtype == 6) {
            let detail = *(data_ptr.add(56) as *const libc::c_int);
            let event_x = *(data_ptr.add(104) as *const f64);
            let event_y = *(data_ptr.add(112) as *const f64);

            let mut root_r = 0;
            let mut x_r = 0;
            let mut y_r = 0;
            let mut win_w = 540u32;
            let mut win_h = 1200u32;
            let mut bw_r = 0;
            let mut depth_r = 0;
            let _ = x_get_geometry(
                dpy,
                ffplay_win,
                &mut root_r,
                &mut x_r,
                &mut y_r,
                &mut win_w,
                &mut win_h,
                &mut bw_r,
                &mut depth_r,
            );
            let win_w = win_w.max(1) as f64;
            let win_h = win_h.max(1) as f64;

            let (phone_w, phone_h, screen_id) = crate::runtime::plugins::plugin_host()
                .and_then(|host| host.mirror_cast.screen_config_for_target(&source_ip))
                .map(|cfg| {
                    let (ew, eh) = cfg.effective_dimensions();
                    (ew.max(1), eh.max(1), cfg.screen_id)
                })
                .unwrap_or((1080, 2400, 0));

            let px = ((event_x / win_w) * (phone_w as f64))
                .round()
                .clamp(0.0, (phone_w - 1) as f64) as i32;
            let py = ((event_y / win_h) * (phone_h as f64))
                .round()
                .clamp(0.0, (phone_h - 1) as f64) as i32;

            if let Some(host) = crate::runtime::plugins::plugin_host() {
                match evtype {
                    4 => {
                        // XI_ButtonPress
                        match detail {
                            1 => {
                                // Left click -> ACTION_DOWN (0)
                                left_down = true;
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Finger(ProtoFinger {
                                        session_id: 0,
                                        screen_id,
                                        action: 0,
                                        coords: vec![FingerCoord {
                                            x: px,
                                            y: py,
                                            pointer_id: 0,
                                        }],
                                        x_precision: 1.0,
                                        y_precision: 1.0,
                                        pointer_count: 1,
                                    }),
                                );
                            }
                            3 => {
                                // Right click -> Android BACK
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: true,
                                        command_type: command_type::BACK,
                                    }),
                                );
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: false,
                                        command_type: command_type::BACK,
                                    }),
                                );
                            }
                            2 => {
                                // Middle click -> Android HOME
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: true,
                                        command_type: command_type::HOME,
                                    }),
                                );
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: false,
                                        command_type: command_type::HOME,
                                    }),
                                );
                            }
                            4 | 5 if !left_down => {
                                // Wheel Up (4) / Wheel Down (5) -> vertical finger swipe
                                let step_y = if detail == 4 { 70 } else { -70 };
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Finger(ProtoFinger {
                                        session_id: 0,
                                        screen_id,
                                        action: 0,
                                        coords: vec![FingerCoord {
                                            x: px,
                                            y: py,
                                            pointer_id: 0,
                                        }],
                                        x_precision: 1.0,
                                        y_precision: 1.0,
                                        pointer_count: 1,
                                    }),
                                );
                                for s in 1..=3 {
                                    let sy = (py + step_y * s).clamp(0, (phone_h - 1) as i32);
                                    host.mirror_cast.queue_message_for(
                                        &source_ip,
                                        &MirrorCastMessage::Finger(ProtoFinger {
                                            session_id: 0,
                                            screen_id,
                                            action: 2,
                                            coords: vec![FingerCoord {
                                                x: px,
                                                y: sy,
                                                pointer_id: 0,
                                            }],
                                            x_precision: 1.0,
                                            y_precision: 1.0,
                                            pointer_count: 1,
                                        }),
                                    );
                                }
                                let end_y = (py + step_y * 3).clamp(0, (phone_h - 1) as i32);
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Finger(ProtoFinger {
                                        session_id: 0,
                                        screen_id,
                                        action: 1,
                                        coords: vec![FingerCoord {
                                            x: px,
                                            y: end_y,
                                            pointer_id: 0,
                                        }],
                                        x_precision: 1.0,
                                        y_precision: 1.0,
                                        pointer_count: 1,
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }
                    6 => {
                        // XI_Motion
                        if left_down && last_move.elapsed() >= Duration::from_millis(4) {
                            last_move = std::time::Instant::now();
                            host.mirror_cast.queue_coalesced_finger_move_for(
                                &source_ip,
                                screen_id,
                                px,
                                py,
                                0,
                            );
                            let _ = host.flush_outbound();
                        }
                    }
                    5 => {
                        // XI_ButtonRelease
                        if detail == 1 && left_down {
                            left_down = false;
                            host.mirror_cast.queue_message_for(
                                &source_ip,
                                &MirrorCastMessage::Finger(ProtoFinger {
                                    session_id: 0,
                                    screen_id,
                                    action: 1,
                                    coords: vec![FingerCoord {
                                        x: px,
                                        y: py,
                                        pointer_id: 0,
                                    }],
                                    x_precision: 1.0,
                                    y_precision: 1.0,
                                    pointer_count: 1,
                                }),
                            );
                            let _ = host.flush_outbound();
                        }
                    }
                    _ => {}
                }
                if evtype == 4 {
                    let _ = host.flush_outbound();
                }
            }
        }
        x_free_event_data(dpy, xev.as_mut_ptr());
    }

    x_close_display(dpy);
}

/// 在 Linux 单向高帧率 TCP 媒体接收套接字上启用 `TCP_QUICKACK`，
/// 防止内核进入 40ms 延迟确认（Delayed ACK）模式阻塞手机端发送窗口。
#[inline]
fn enable_tcp_quickack(stream: &TcpStream) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let one: libc::c_int = 1;
        unsafe {
            let _ = libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_QUICKACK,
                &one as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
    }
}

fn configure_udp_socket(sock: UdpSocket, recv_buf_bytes: usize, timeout: Option<Duration>) -> UdpSocket {
    let sock2 = socket2::Socket::from(sock);
    let _ = sock2.set_recv_buffer_size(recv_buf_bytes);
    let sock: UdpSocket = sock2.into();
    let _ = sock.set_read_timeout(timeout);
    sock
}

fn bind_even_udp_socket_pair() -> Option<(UdpSocket, Option<UdpSocket>, u16)> {
    // Bind within 52130..52158 (even RTP port + odd RTCP port) which is allowed by UFW firewall (52117:52160/udp).
    for candidate_port in (52130u16..=52158u16).step_by(2) {
        if let Ok(rtp_sock) = UdpSocket::bind(("0.0.0.0", candidate_port)) {
            let rtp_sock = configure_udp_socket(
                rtp_sock,
                8 * 1024 * 1024,
                Some(Duration::from_millis(2)),
            );
            let rtcp_sock = UdpSocket::bind(("0.0.0.0", candidate_port.saturating_add(1)))
                .ok()
                .map(|s| {
                    let s = configure_udp_socket(s, 512 * 1024, None);
                    let _ = s.set_nonblocking(true);
                    s
                });
            return Some((rtp_sock, rtcp_sock, candidate_port));
        }
    }
    if let Ok(rtp_sock) = UdpSocket::bind("0.0.0.0:0") {
        if let Ok(addr) = rtp_sock.local_addr() {
            let port = addr.port();
            let rtp_sock = configure_udp_socket(
                rtp_sock,
                8 * 1024 * 1024,
                Some(Duration::from_millis(2)),
            );
            let rtcp_sock = UdpSocket::bind(("0.0.0.0", port.saturating_add(1)))
                .ok()
                .map(|s| {
                    let s = configure_udp_socket(s, 512 * 1024, None);
                    let _ = s.set_nonblocking(true);
                    s
                });
            return Some((rtp_sock, rtcp_sock, port));
        }
    }
    None
}

fn feed_video_frame_to_player(
    codec: VideoCodec,
    annex_b: &[u8],
    is_keyframe: bool,
    source_ip: &str,
    video_window_enabled: bool,
    video_player: &mut Option<VideoWindowProcess>,
    stop_flag: &Arc<AtomicBool>,
) {
    if !video_window_enabled || annex_b.is_empty() {
        return;
    }
    if video_player.as_ref().is_some_and(|p| p.codec() != codec) {
        *video_player = None;
    }
    if video_player.is_none() {
        *video_player = VideoWindowProcess::spawn_annex_b(source_ip, codec, Arc::clone(stop_flag));
    }
    if let Some(player) = video_player.as_mut() {
        if !player.write_video_frame(annex_b, is_keyframe) {
            info!(%source_ip, "Mirror video window closed by user; stopping RTSP stream for device");
            stop_flag.store(true, Ordering::Release);
            if let Some(host) = crate::runtime::plugins::plugin_host() {
                let destroy = super::protocol::MirrorCastMessage::ScreenAction(
                    super::protocol::ProtoScreenAction::destroy_screen(0),
                );
                host.mirror_cast.queue_message_for(source_ip, &destroy);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_demuxed_frames(
    demuxed: Vec<DemuxedMediaFrame>,
    source_ip: &str,
    video_window_enabled: bool,
    video_player: &mut Option<VideoWindowProcess>,
    audio_player: Option<&super::audio_sink::MirrorAudioPlayer>,
    stop_flag: &Arc<AtomicBool>,
    video_frames: &AtomicU64,
    audio_frames: &AtomicU64,
    keyframes: &AtomicU64,
    frame_cb: &Option<MediaFrameCallback>,
) {
    for media_frame in demuxed {
        match &media_frame {
            DemuxedMediaFrame::Video {
                codec,
                annex_b,
                is_keyframe,
                ..
            } => {
                video_frames.fetch_add(1, Ordering::Relaxed);
                if *is_keyframe {
                    keyframes.fetch_add(1, Ordering::Relaxed);
                }
                feed_video_frame_to_player(
                    *codec,
                    annex_b,
                    *is_keyframe,
                    source_ip,
                    video_window_enabled,
                    video_player,
                    stop_flag,
                );
            }
            DemuxedMediaFrame::Audio { codec, data, .. } => {
                audio_frames.fetch_add(1, Ordering::Relaxed);
                if let Some(ap) = audio_player {
                    ap.enqueue(*codec, data);
                }
            }
        }
        if let Some(cb) = frame_cb {
            cb(&media_frame);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_rtsp_sink_loop(
    mut stream: TcpStream,
    source_ip: String,
    streaming: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    idr_requested: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    rtsp_phase: Arc<RwLock<Option<RtspPhase>>>,
    negotiated: Arc<RwLock<Option<NegotiatedWfdParams>>>,
    video_frames: Arc<AtomicU64>,
    audio_frames: Arc<AtomicU64>,
    keyframes: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
    packet_loss_count: Arc<AtomicU64>,
    frame_cb: Option<MediaFrameCallback>,
    video_window_enabled: bool,
    auth_params: Option<super::protocol::MiPlayCallKey>,
) {
    let mut deframer = RtspStreamDeframer::new();
    let udp_pair: Option<(UdpSocket, Option<UdpSocket>, u16)> = None;
    let transport_mode = RtpTransportMode::TcpInterleaved;
    let mut rtsp = WfdRtspSession::new(source_ip.clone(), transport_mode);
    let local_addr = stream.local_addr().ok();
    let peer_addr = stream.peer_addr().ok();
    rtsp.set_socket_endpoints(
        local_addr
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|| "0.0.0.0".to_string()),
        local_addr.map(|a| a.port()).unwrap_or(0),
        peer_addr
            .map(|a| a.port())
            .unwrap_or(DEFAULT_MIRROR_RTSP_PORT),
    );
    rtsp.set_auth_params(auth_params);
    let mut ts_demux = MpegTsDemuxer::new();
    let mut reorder = RtpReorderBuffer::new();
    let mut read_buf = vec![0u8; 128 * 1024];
    let mut udp_buf = [0u8; 65536];
    let mut video_player: Option<VideoWindowProcess> = None;
    let audio_player = super::audio_sink::MirrorAudioPlayer::spawn(
        &source_ip,
        video_window_enabled,
        Arc::clone(&audio_enabled),
        Arc::clone(&stop_flag),
    );
    let mut tcp_nonblocking = false;
    let mut playing_fast_timeout_set = false;
    let mut peer_rtcp_addr: Option<SocketAddr> = None;
    let mut last_idr_sent = std::time::Instant::now()
        .checked_sub(Duration::from_secs(5))
        .unwrap_or_else(std::time::Instant::now);

    info!(%source_ip, ?transport_mode, "MiPlay WFD RTSP sink worker started");
    while !stop_flag.load(Ordering::Acquire) {
        if let Some(player) = video_player.as_ref() {
            if !player.is_alive() {
                info!(%source_ip, "Mirror sub-window closed; stopping RTSP stream");
                stop_flag.store(true, Ordering::Release);
                break;
            }
        }
        if idr_requested.swap(false, Ordering::AcqRel) && rtsp.phase() == RtspPhase::Playing {
            let req = rtsp.build_idr_request();
            if let Err(err) = stream.write_all(&req) {
                warn!(?err, "Failed to send RTSP wfd_idr_request");
                break;
            }
            last_idr_sent = std::time::Instant::now();
        }

        if matches!(rtsp.transport_mode(), RtpTransportMode::UdpUnicast { .. }) {
            if let Some((udp_sock, rtcp_sock, _)) = &udp_pair {
            for _ in 0..1024 {
                match udp_sock.recv_from(&mut udp_buf) {
                    Ok((n, peer)) if n > 0 => {
                        let prev = bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                        if prev < 2048 {
                            info!(len = n, %peer, "Received initial UDP RTP media packet from phone");
                        }
                        if peer_rtcp_addr.is_none() {
                            let rtcp_port = rtsp
                                .server_rtcp_port()
                                .unwrap_or_else(|| peer.port().saturating_add(1));
                            peer_rtcp_addr = Some(SocketAddr::new(peer.ip(), rtcp_port));
                        }
                        for ordered_pkt in reorder.ingest(&udp_buf[..n]) {
                            if let Ok(demuxed) = ts_demux.ingest_rtp_packet(&ordered_pkt) {
                                packet_loss_count
                                    .store(ts_demux.packet_loss_count(), Ordering::Relaxed);
                                process_demuxed_frames(
                                    demuxed,
                                    &source_ip,
                                    video_window_enabled,
                                    &mut video_player,
                                    audio_player.as_ref(),
                                    &stop_flag,
                                    &video_frames,
                                    &audio_frames,
                                    &keyframes,
                                    &frame_cb,
                                );
                            }
                        }
                        if let (Some(rtcp), Some(target_rtcp)) = (rtcp_sock.as_ref(), peer_rtcp_addr)
                        {
                            for nack in reorder.pending_nacks() {
                                let _ = rtcp.send_to(&nack, target_rtcp);
                            }
                        }
                    }
                    _ => {
                        if let (Some(rtcp), Some(target_rtcp)) = (rtcp_sock.as_ref(), peer_rtcp_addr)
                        {
                            for nack in reorder.pending_nacks() {
                                let _ = rtcp.send_to(&nack, target_rtcp);
                            }
                        }
                        for ordered_pkt in reorder.flush_expired() {
                            if let Ok(demuxed) = ts_demux.ingest_rtp_packet(&ordered_pkt) {
                                packet_loss_count
                                    .store(ts_demux.packet_loss_count(), Ordering::Relaxed);
                                process_demuxed_frames(
                                    demuxed,
                                    &source_ip,
                                    video_window_enabled,
                                    &mut video_player,
                                    audio_player.as_ref(),
                                    &stop_flag,
                                    &video_frames,
                                    &audio_frames,
                                    &keyframes,
                                    &frame_cb,
                                );
                            }
                        }
                        break;
                    }
                }
            }
                }
            }

        if ts_demux.awaiting_keyframe()
            && rtsp.phase() == RtspPhase::Playing
            && last_idr_sent.elapsed() >= Duration::from_millis(250)
        {
            let req = rtsp.build_idr_request();
            let _ = stream.write_all(&req);
            last_idr_sent = std::time::Instant::now();
        }

        match stream.read(&mut read_buf) {
            Ok(0) => {
                info!("MiPlay WFD RTSP source closed connection");
                break;
            }
            Ok(n) => {
                enable_tcp_quickack(&stream);
                bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                deframer.push_bytes(&read_buf[..n]);
                loop {
                    match deframer.next_frame() {
                        Ok(Some(RtspStreamFrame::Message(msg))) => {
                            info!(
                                start_line = %msg.start_line,
                                body = %msg.body.trim(),
                                "RTSP message received"
                            );
                            match rtsp.handle_message(&msg) {
                                Ok(replies) => {
                                    *rtsp_phase.write().unwrap() = Some(rtsp.phase());
                                    *negotiated.write().unwrap() = Some(rtsp.negotiated().clone());
                                    ts_demux.set_default_video_codec(rtsp.negotiated().video_codec);
                                    let neg_audio_codec = if rtsp
                                        .negotiated()
                                        .audio_codec
                                        .eq_ignore_ascii_case("LPCM")
                                    {
                                        AudioCodec::Pcm
                                    } else {
                                        AudioCodec::Aac
                                    };
                                    ts_demux.set_default_audio_codec(neg_audio_codec);
                                    let aes_params = if rtsp.negotiated().encrypted {
                                        rtsp.negotiated()
                                            .aes_key
                                            .zip(rtsp.negotiated().aes_iv)
                                    } else {
                                        None
                                    };
                                    ts_demux.set_pes_aes_cbc(aes_params);
                                    if let Some(rtcp_port) = rtsp.server_rtcp_port() {
                                        if let Ok(ip) = source_ip.parse() {
                                            peer_rtcp_addr = Some(SocketAddr::new(ip, rtcp_port));
                                        }
                                    }
                                    for pkt in replies {
                                        info!(
                                            reply = %String::from_utf8_lossy(&pkt).trim(),
                                            "RTSP message sent"
                                        );
                                        if let Err(err) = stream.write_all(&pkt) {
                                            warn!(?err, "RTSP socket write failed");
                                            stop_flag.store(true, Ordering::Release);
                                            break;
                                        }
                                    }
                                    if rtsp.phase() == RtspPhase::Playing && !tcp_nonblocking {
                                        if matches!(
                                            rtsp.transport_mode(),
                                            RtpTransportMode::UdpUnicast { .. }
                                        ) && udp_pair.is_some()
                                        {
                                            let _ = stream.set_nonblocking(true);
                                            tcp_nonblocking = true;
                                        } else if !playing_fast_timeout_set {
                                            let _ = stream.set_read_timeout(Some(Duration::from_millis(2)));
                                            playing_fast_timeout_set = true;
                                        }
                                        if video_window_enabled && video_player.is_none() {
                                            video_player = VideoWindowProcess::spawn_annex_b(
                                                &source_ip,
                                                rtsp.negotiated().video_codec,
                                                Arc::clone(&stop_flag),
                                            );
                                        }
                                    }
                                    if rtsp.phase() == RtspPhase::Teardown {
                                        stop_flag.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                                Err(err) => {
                                    warn!(?err, "RTSP handshake error");
                                    stop_flag.store(true, Ordering::Release);
                                    break;
                                }
                            }
                        }
                        Ok(Some(RtspStreamFrame::Interleaved { channel, payload })) => {
                            // Channel 0 carries RTP media stream (MPEG-2 TS packets); channel 1 is RTCP.
                            if channel == 0 {
                                match ts_demux.ingest_rtp_packet(&payload) {
                                    Ok(demuxed) => {
                                        packet_loss_count
                                            .store(ts_demux.packet_loss_count(), Ordering::Relaxed);
                                        process_demuxed_frames(
                                            demuxed,
                                            &source_ip,
                                            video_window_enabled,
                                            &mut video_player,
                                            audio_player.as_ref(),
                                            &stop_flag,
                                            &video_frames,
                                            &audio_frames,
                                            &keyframes,
                                            &frame_cb,
                                        );
                                    }
                                    Err(err) => {
                                        debug!(?err, "RTP/MPEG-TS packet parse skipped");
                                    }
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            warn!(?err, "RTSP stream deframer error");
                            stop_flag.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(err) => {
                warn!(?err, "RTSP socket read failed");
                break;
            }
        }
    }

    drop(audio_player);
    drop(video_player);
    if rtsp.phase() == RtspPhase::Playing || rtsp.phase() == RtspPhase::Paused {
        let teardown = rtsp.build_teardown_request();
        let _ = stream.write_all(&teardown);
    }
    *rtsp_phase.write().unwrap() = Some(RtspPhase::Teardown);
    streaming.store(false, Ordering::Release);
    super::wgpu_window::notify_mirror_window_closed(&source_ip);
    info!(%source_ip, "MiPlay WFD RTSP sink worker stopped");
}

/// Active status of a cast session.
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
    state: RwLock<CastSessionState>,
    sink: RwLock<Option<Arc<dyn CastSink>>>,
    miplay_sink: RwLock<Option<Arc<MiPlayCastSink>>>,
    active_device: RwLock<Option<String>>,
    /// 按设备标识（`peer_id`、IP 或 `ip:port`）记录的会话状态。
    device_states: RwLock<HashMap<String, CastSessionState>>,
    /// 已显式请求停止投屏的设备集合。
    stop_requested_devices: RwLock<HashSet<String>>,
    stop_requested: AtomicBool,
}

impl Default for CastSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CastSession {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(CastSessionState::Idle),
            sink: RwLock::new(None),
            miplay_sink: RwLock::new(None),
            active_device: RwLock::new(None),
            device_states: RwLock::new(HashMap::new()),
            stop_requested_devices: RwLock::new(HashSet::new()),
            stop_requested: AtomicBool::new(false),
        }
    }

    /// 构造预绑定内置 [`MiPlayCastSink`] 的 [`CastSession`]。
    pub fn with_miplay_sink() -> (Self, Arc<MiPlayCastSink>) {
        let miplay = Arc::new(MiPlayCastSink::new());
        let session = Self {
            state: RwLock::new(CastSessionState::Idle),
            sink: RwLock::new(Some(miplay.clone() as Arc<dyn CastSink>)),
            miplay_sink: RwLock::new(Some(miplay.clone())),
            active_device: RwLock::new(None),
            device_states: RwLock::new(HashMap::new()),
            stop_requested_devices: RwLock::new(HashSet::new()),
            stop_requested: AtomicBool::new(false),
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

    pub fn set_sink(&self, sink: Option<Arc<dyn CastSink>>) {
        *self.sink.write().unwrap() = sink;
    }

    pub fn sink(&self) -> Option<Arc<dyn CastSink>> {
        self.sink.read().unwrap().clone()
    }

    pub fn miplay_sink(&self) -> Option<Arc<MiPlayCastSink>> {
        self.miplay_sink.read().unwrap().clone()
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
        let sink = self.sink().ok_or(CastError::NoSink)?;
        let bare_ip = Self::strip_port(device_key).to_string();
        {
            let mut state = self.state.write().unwrap();
            if !matches!(*state, CastSessionState::Streaming) {
                *state = CastSessionState::Negotiating;
            }
        }
        {
            let mut dev_states = self.device_states.write().unwrap();
            dev_states.insert(device_key.trim().to_string(), CastSessionState::Negotiating);
            if !bare_ip.is_empty() {
                dev_states.insert(bare_ip.clone(), CastSessionState::Negotiating);
            }
            if let Some(pid) = peer_id.map(str::trim).filter(|s| !s.is_empty()) {
                dev_states.insert(pid.to_string(), CastSessionState::Negotiating);
            }
        }
        let start_res = if let Some(miplay) = self.miplay_sink() {
            miplay.start_for_peer(peer_id, device_key)
        } else {
            sink.start(device_key)
        };
        match start_res {
            Ok(()) => {
                *self.active_device.write().unwrap() = Some(device_key.to_string());
                *self.state.write().unwrap() = CastSessionState::Streaming;
                self.stop_requested.store(false, Ordering::SeqCst);
                let mut stop_set = self.stop_requested_devices.write().unwrap();
                stop_set.remove(device_key.trim());
                stop_set.remove(bare_ip.as_str());
                if let Some(pid) = peer_id.map(str::trim).filter(|s| !s.is_empty()) {
                    stop_set.remove(pid);
                }
                drop(stop_set);
                let mut dev_states = self.device_states.write().unwrap();
                dev_states.insert(device_key.trim().to_string(), CastSessionState::Streaming);
                if !bare_ip.is_empty() {
                    dev_states.insert(bare_ip, CastSessionState::Streaming);
                }
                if let Some(pid) = peer_id.map(str::trim).filter(|s| !s.is_empty()) {
                    dev_states.insert(pid.to_string(), CastSessionState::Streaming);
                }
                Ok(())
            }
            Err(error) => {
                let mut dev_states = self.device_states.write().unwrap();
                dev_states.insert(device_key.trim().to_string(), CastSessionState::Idle);
                if !bare_ip.is_empty() {
                    dev_states.insert(bare_ip, CastSessionState::Idle);
                }
                if let Some(pid) = peer_id.map(str::trim).filter(|s| !s.is_empty()) {
                    dev_states.insert(pid.to_string(), CastSessionState::Idle);
                }
                drop(dev_states);
                if !self.sink().is_some_and(|s| s.is_streaming()) {
                    *self.state.write().unwrap() = CastSessionState::Idle;
                }
                Err(error)
            }
        }
    }

    pub fn prepare_for_new_session(&self) {
        self.stop_requested.store(false, Ordering::SeqCst);
        self.stop_requested_devices.write().unwrap().clear();
        let mut state = self.state.write().unwrap();
        if *state == CastSessionState::Terminated {
            *state = CastSessionState::Idle;
        }
    }

    /// 重置指定设备的停止标志与终止状态，准备为该设备发起新投屏会话而不打断其他在线投屏设备。
    pub fn prepare_for_device(&self, target: &str) {
        self.stop_requested.store(false, Ordering::SeqCst);
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.prepare_for_new_session();
            return;
        }
        let bare = Self::strip_port(trimmed);
        {
            let mut stop_set = self.stop_requested_devices.write().unwrap();
            stop_set.retain(|item| {
                !item.eq_ignore_ascii_case(trimmed) && !item.eq_ignore_ascii_case(bare)
            });
        }
        {
            let mut dev_states = self.device_states.write().unwrap();
            for (k, st) in dev_states.iter_mut() {
                if (k.eq_ignore_ascii_case(trimmed) || k.eq_ignore_ascii_case(bare))
                    && *st == CastSessionState::Terminated
                {
                    *st = CastSessionState::Idle;
                }
            }
        }
        let mut state = self.state.write().unwrap();
        if *state == CastSessionState::Terminated {
            *state = CastSessionState::Idle;
        }
    }

    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    /// 判断指定设备是否已被请求停止投屏。
    pub fn is_stop_requested_for(&self, target: &str) -> bool {
        if self.stop_requested.load(Ordering::Acquire) {
            return true;
        }
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return false;
        }
        let bare = Self::strip_port(trimmed);
        self.stop_requested_devices
            .read()
            .unwrap()
            .iter()
            .any(|item| item.eq_ignore_ascii_case(trimmed) || item.eq_ignore_ascii_case(bare))
    }

    /// 停止指定设备的投屏流；若仍有其他设备在投屏，则保持全局会话为 `Streaming`。
    pub fn stop_device(&self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            self.stop();
            return;
        }
        let bare = Self::strip_port(trimmed);
        {
            let mut stop_set = self.stop_requested_devices.write().unwrap();
            stop_set.insert(trimmed.to_string());
            if !bare.is_empty() {
                stop_set.insert(bare.to_string());
            }
        }
        if let Some(miplay) = self.miplay_sink() {
            miplay.stop_device(trimmed);
        } else if let Some(sink) = self.sink() {
            let _ = sink.stop();
        }
        {
            let mut dev_states = self.device_states.write().unwrap();
            dev_states.insert(trimmed.to_string(), CastSessionState::Terminated);
            if !bare.is_empty() {
                dev_states.insert(bare.to_string(), CastSessionState::Terminated);
            }
        }
        let remaining = self.active_devices();
        if let Some(first_remaining) = remaining.first() {
            *self.active_device.write().unwrap() = Some(first_remaining.clone());
            *self.state.write().unwrap() = CastSessionState::Streaming;
        } else {
            *self.active_device.write().unwrap() = None;
            *self.state.write().unwrap() = CastSessionState::Terminated;
        }
    }

    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        if let Some(sink) = self.sink() {
            let _ = sink.stop();
        }
        for st in self.device_states.write().unwrap().values_mut() {
            *st = CastSessionState::Terminated;
        }
        *self.active_device.write().unwrap() = None;
        *self.state.write().unwrap() = CastSessionState::Terminated;
    }

    pub fn current_state(&self) -> CastSessionState {
        let observed = *self.state.read().unwrap();
        if observed == CastSessionState::Streaming {
            if let Some(sink) = self.sink() {
                if !sink.is_streaming() {
                    if self.miplay_sink().is_some() {
                        return CastSessionState::Terminated;
                    }
                    return CastSessionState::Paused;
                }
            }
        }
        observed
    }

    /// 查询指定设备的投屏会话状态。
    pub fn current_state_for(&self, target: &str) -> CastSessionState {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return self.current_state();
        }
        if let Some(miplay) = self.miplay_sink() {
            if miplay.is_device_streaming(trimmed) {
                return CastSessionState::Streaming;
            }
            let bare = Self::strip_port(trimmed);
            let recorded = self
                .device_states
                .read()
                .unwrap()
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(trimmed) || k.eq_ignore_ascii_case(bare))
                .map(|(_, v)| *v);
            if let Some(CastSessionState::Streaming | CastSessionState::Terminated) = recorded {
                return CastSessionState::Terminated;
            }
            if let Some(st) = recorded {
                return st;
            }
            return CastSessionState::Idle;
        }
        self.current_state()
    }

    pub fn active_device(&self) -> Option<String> {
        if let Some(miplay) = self.miplay_sink() {
            let active_ids = miplay.active_identifiers();
            if let Some(cur) = self.active_device.read().unwrap().clone() {
                let bare = Self::strip_port(&cur);
                if active_ids
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(&cur) || id.eq_ignore_ascii_case(bare))
                {
                    return Some(cur);
                }
            }
            if let Some(first) = active_ids.into_iter().next() {
                return Some(first);
            }
        }
        self.active_device.read().unwrap().clone()
    }

    /// 返回当前所有处于活跃投屏状态的设备标识列表（包含 `peer_id`、IP 及 `ip:port`）。
    pub fn active_devices(&self) -> Vec<String> {
        if let Some(miplay) = self.miplay_sink() {
            let ids = miplay.active_identifiers();
            if !ids.is_empty() {
                return ids;
            }
        }
        if self.is_active() {
            if let Some(dev) = self.active_device.read().unwrap().clone() {
                return vec![dev];
            }
        }
        Vec::new()
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.current_state(),
            CastSessionState::Streaming | CastSessionState::Paused
        )
    }

    /// 判断指定设备当前是否处于活跃投屏状态。
    pub fn is_device_active(&self, target: &str) -> bool {
        matches!(
            self.current_state_for(target),
            CastSessionState::Streaming | CastSessionState::Paused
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

        // Simulated phone WifiDisplaySource on localhost
        let server_thread = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut deframer = RtspStreamDeframer::new();
            let mut buf = [0u8; 4096];

            // Send M1 OPTIONS
            sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
                .unwrap();

            // Read M1 response + M2 OPTIONS request
            let mut seen_m2 = false;
            while !seen_m2 {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    if m.method() == Some("OPTIONS") {
                        let cseq = m.cseq().unwrap();
                        let resp = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER\r\n\r\n"
                        );
                        sock.write_all(resp.as_bytes()).unwrap();
                        seen_m2 = true;
                    }
                }
            }

            // Send M5 trigger SETUP
            let m5_body = "wfd_trigger_method: SETUP\r\n";
            let m5 = format!(
                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m5_body.len(),
                m5_body
            );
            sock.write_all(m5.as_bytes()).unwrap();

            // Wait for M6 SETUP and M7 PLAY
            let mut playing = false;
            while !playing {
                let n = sock.read(&mut buf).unwrap();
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

            // Send one interleaved RTP packet containing a heuristic Video PES TS packet (PID 0x0101)
            let mut pes = vec![
                0x00, 0x00, 0x01, 0xE0, // video stream_id
                0x00, 0x11, // pes_packet_length = 17 (3 + 5 + 9)
                0x80, 0x80, 0x05, 0x21, 0x00, 0x05, 0xBF, 0x21, // PTS = 90000
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xAA, // IDR NALU
            ];
            let mut ts = [0xFFu8; 188];
            ts[0] = 0x47;
            ts[1] = 0x41; // PUSI=1, PID=0x0101
            ts[2] = 0x01;
            ts[3] = 0x30; // adaptation + payload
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

        // Wait up to 2s for frame to be demuxed
        let start = std::time::Instant::now();
        while miplay.stats().video_frames == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }

        let stats = miplay.stats();
        assert_eq!(stats.video_frames, 1);
        assert_eq!(stats.keyframes, 1);
        assert_eq!(stats.rtsp_phase, Some(RtspPhase::Playing));

        session.stop();
        server_thread.join().unwrap();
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

        // Seq 10 arrives in order
        let out10 = reorder.ingest(&make_rtp(10));
        assert_eq!(out10.len(), 1);
        assert!(reorder.pending_nacks().is_empty());

        // Seq 11 & 12 are lost; seq 13 arrives out of order
        let out13 = reorder.ingest(&make_rtp(13));
        assert!(out13.is_empty());

        let nacks = reorder.pending_nacks();
        assert_eq!(nacks.len(), 1);
        assert_eq!(
            nacks[0],
            [
                0x81, 0xCD, 0x00, 0x03,
                0xDE, 0xAD, 0xBE, 0xEF,
                0xDE, 0xAD, 0xBE, 0xEF,
                0x00, 11, // PID = 11
                0x00, 0x01, // BLP bit 0 = seq 12 also missing
            ]
        );

        // Retransmitted seq 11 and 12 arrive
        let out11 = reorder.ingest(&make_rtp(11));
        assert_eq!(out11.len(), 1);
        let out12 = reorder.ingest(&make_rtp(12));
        assert_eq!(out12.len(), 2); // flushes 12 and buffered 13
    }
}
