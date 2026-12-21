//! 投屏会话生命周期与接收器接口。媒体流、窗口回退和 RTSP 数据循环分属独立模块。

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
mod rtp_reorder;
mod rtsp_receiver;
mod video_window;
pub use miplay_sink::{MediaFrameCallback, MiPlayCastSink, MiPlayStreamStats};
use rtp_reorder::RtpReorderBuffer;
use rtsp_receiver::run_rtsp_sink_loop;
use video_window::VideoWindowProcess;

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

        // 在回环地址模拟手机 WifiDisplaySource。
        let server_thread = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut deframer = RtspStreamDeframer::new();
            let mut buf = [0u8; 4096];

            // 发送 M1 OPTIONS。
            sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
                .unwrap();

            // 读取 M1 响应和 M2 OPTIONS 请求。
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
