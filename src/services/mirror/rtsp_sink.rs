//! Wi-Fi Display (WFD) + 小米 MiPlay RTSP 1.0 Sink 客户端（对应 `libmirror-jni.so` `WifiDisplaySink`）。
//!
//! 实现与手机端 `WifiDisplaySource`（默认 TCP 端口 `7236`）之间的 M1–M7 RTSP 握手、
//! RFC 2326 `$ <channel:u8> <len:u16_be>` 交织 RTP 解帧，以及关键帧（`wfd_idr_request`）与 `TEARDOWN` 请求。

use std::collections::HashMap;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::rtp_receiver::VideoCodec;
use super::protocol::MiPlayCallKey;

/// 在 M3（`wfd_client_rtp_ports`）与 M6（`SETUP`）中协商的 RTP 传输模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtpTransportMode {
    /// `RTP/AVP/TCP;interleaved mode=play` — RTP 数据包复用在 RTSP TCP 连接上传输。
    TcpInterleaved,
    /// `RTP/AVP/UDP;unicast <port> 0 mode=play` — RTP 数据包发送至本机 UDP `port`。
    UdpUnicast { local_rtp_port: u16 },
}

/// WFD RTSP Sink 状态机阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtspPhase {
    Init,
    OptionsExchanged,
    CapabilitiesQueried,
    ParametersSet,
    AwaitingSetupResponse,
    AwaitingPlayResponse,
    Playing,
    Paused,
    Teardown,
}

/// 手机在 M4（`SET_PARAMETER`）中上报的协商流参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedWfdParams {
    pub stream_url: String,
    pub video_codec: VideoCodec,
    pub video_width: u32,
    pub video_height: u32,
    pub video_fps: u32,
    pub video_bitrate: u32,
    pub video_gamut: u32,
    pub audio_codec: String,
    pub encrypted: bool,
    #[serde(skip)]
    pub aes_key: Option<[u8; 16]>,
    #[serde(skip)]
    pub aes_iv: Option<[u8; 16]>,
}

impl Default for NegotiatedWfdParams {
    fn default() -> Self {
        Self {
            stream_url: "rtsp://localhost/wfd1.0/streamid=0".to_string(),
            video_codec: VideoCodec::H264,
            video_width: 1920,
            video_height: 1080,
            video_fps: 60,
            video_bitrate: 4_000_000,
            video_gamut: 0,
            audio_codec: "AAC".to_string(),
            encrypted: false,
            aes_key: None,
            aes_iv: None,
        }
    }
}

/// 从 TCP 流解析出的 RTSP 数据帧：文本 RTSP 报文或交织二进制 RTP 帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtspStreamFrame {
    /// RFC 2326 第 10.12 节交织二进制数据（`$ <channel:u8> <len:u16_be> <payload>`）。
    Interleaved { channel: u8, payload: Vec<u8> },
    /// RTSP/1.0 文本请求或响应。
    Message(RtspMessage),
}

/// 已解析的 RTSP/1.0 文本报文（请求或响应）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspMessage {
    pub start_line: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RtspMessage {
    pub fn is_response(&self) -> bool {
        self.start_line.starts_with("RTSP/1.0 ")
    }

    pub fn method(&self) -> Option<&str> {
        if self.is_response() {
            None
        } else {
            self.start_line.split_whitespace().next()
        }
    }

    pub fn status_code(&self) -> Option<u16> {
        if !self.is_response() {
            return None;
        }
        self.start_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn cseq(&self) -> Option<u32> {
        self.header("CSeq").and_then(|v| v.trim().parse::<u32>().ok())
    }
}

/// TCP 流的增量解帧器，同时解析 RTSP 文本报文与 `$` 交织二进制 RTP 帧。
///
/// 采用 `read_pos` 游标按 O(1) 推进已消费字节，仅在缓冲区全部消费完毕或已读前缀超过阈值时才一次性紧缩，
/// 避免高频 RTP 包（每秒数千包）逐包触发 `Vec::drain` 导致 O(N²) 内存搬移与接收队列堆积。
#[derive(Default)]
pub struct RtspStreamDeframer {
    buf: Vec<u8>,
    read_pos: usize,
}

impl RtspStreamDeframer {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128 * 1024),
            read_pos: 0,
        }
    }

    #[inline]
    fn unread(&self) -> &[u8] {
        &self.buf[self.read_pos..]
    }

    #[inline]
    fn consume(&mut self, count: usize) {
        self.read_pos += count;
        if self.read_pos >= self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= 64 * 1024 && self.read_pos * 2 >= self.buf.len() {
            let remaining = self.buf.len() - self.read_pos;
            self.buf.copy_within(self.read_pos.., 0);
            self.buf.truncate(remaining);
            self.read_pos = 0;
        }
    }

    pub fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.read_pos >= self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// 弹出下一条完整帧（`Interleaved` 或 `Message`）。
    pub fn next_frame(&mut self) -> Result<Option<RtspStreamFrame>> {
        // 跳过文本报文之间的前导 CR/LF，但绝不跳过二进制交织前导符 '$' (0x24)。
        let leading_crlf = self
            .unread()
            .iter()
            .take_while(|&&b| b == b'\r' || b == b'\n')
            .count();
        if leading_crlf > 0 {
            self.consume(leading_crlf);
        }
        let unread = self.unread();
        if unread.is_empty() {
            return Ok(None);
        }

        // 检查 RFC 2326 交织二进制帧：'$' + 1B 通道号 + 2B 大端长度。
        if unread[0] == b'$' {
            if unread.len() < 4 {
                return Ok(None);
            }
            let channel = unread[1];
            let len = u16::from_be_bytes([unread[2], unread[3]]) as usize;
            if unread.len() < 4 + len {
                return Ok(None);
            }
            let payload = unread[4..4 + len].to_vec();
            self.consume(4 + len);
            return Ok(Some(RtspStreamFrame::Interleaved { channel, payload }));
        }

        // 否则按以 "\r\n\r\n" 结束头部的 RTSP/1.0 文本报文解析。
        let Some(hdr_end) = unread.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Ok(None);
        };

        let header_block = std::str::from_utf8(&unread[..hdr_end])
            .context("RTSP header block is not valid UTF-8")?;
        let mut lines = header_block.split("\r\n");
        let start_line = lines.next().unwrap_or_default().to_string();
        let mut headers = Vec::new();
        let mut content_length: usize = 0;

        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                if key.eq_ignore_ascii_case("Content-Length") {
                    content_length = val.parse::<usize>().unwrap_or(0);
                }
                headers.push((key, val));
            }
        }

        let total_len = hdr_end + 4 + content_length;
        if unread.len() < total_len {
            return Ok(None);
        }

        let body_bytes = &unread[hdr_end + 4..total_len];
        let body = String::from_utf8_lossy(body_bytes).into_owned();
        self.consume(total_len);

        Ok(Some(RtspStreamFrame::Message(RtspMessage {
            start_line,
            headers,
            body,
        })))
    }
}

/// WFD + 小米 MiPlay RTSP Sink 状态机（`WifiDisplaySink`）。
pub struct WfdRtspSession {
    source_ip: String,
    local_ip: String,
    local_port: u16,
    remote_port: u16,
    transport_mode: RtpTransportMode,
    phase: RtspPhase,
    next_client_cseq: u32,
    pending_requests: HashMap<u32, &'static str>,
    session_id: Option<String>,
    server_rtp_port: Option<u16>,
    server_rtcp_port: Option<u16>,
    negotiated: NegotiatedWfdParams,
    auth_params: Option<MiPlayCallKey>,
    chosen_auth_key_type: u32,
    chosen_auth_alg: u32,
    advertise_hevc: bool,
}

impl WfdRtspSession {
    pub fn new(source_ip: impl Into<String>, transport_mode: RtpTransportMode) -> Self {
        let ip = source_ip.into();
        let mut negotiated = NegotiatedWfdParams::default();
        negotiated.stream_url = format!("rtsp://{ip}/wfd1.0/streamid=0");
        Self {
            source_ip: ip,
            local_ip: "0.0.0.0".to_string(),
            local_port: 0,
            remote_port: 7236,
            transport_mode,
            phase: RtspPhase::Init,
            next_client_cseq: 1,
            pending_requests: HashMap::new(),
            session_id: None,
            server_rtp_port: None,
            server_rtcp_port: None,
            negotiated,
            auth_params: None,
            chosen_auth_key_type: 0,
            chosen_auth_alg: 0,
            advertise_hevc: false,
        }
    }

    /// 设置本机是否支持原生 HEVC 解码；决定 M3 `xiaomi_codec_type` 响应是否宣告 HEVC（`1`）。
    pub fn set_hevc_supported(&mut self, supported: bool) {
        self.advertise_hevc = supported;
    }

    pub fn set_socket_endpoints(
        &mut self,
        local_ip: impl Into<String>,
        local_port: u16,
        remote_port: u16,
    ) {
        self.local_ip = local_ip.into();
        self.local_port = local_port;
        self.remote_port = remote_port;
    }

    pub fn set_auth_params(&mut self, auth_params: Option<MiPlayCallKey>) {
        self.negotiated.aes_key = auth_params.as_ref().and_then(|p| p.aes_key.first_chunk().copied());
        self.negotiated.aes_iv = auth_params.as_ref().and_then(|p| p.aes_iv.first_chunk().copied());
        self.auth_params = auth_params;
    }

    pub fn phase(&self) -> RtspPhase {
        self.phase
    }

    pub fn transport_mode(&self) -> RtpTransportMode {
        self.transport_mode
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn negotiated(&self) -> &NegotiatedWfdParams {
        &self.negotiated
    }

    pub fn server_rtp_port(&self) -> Option<u16> {
        self.server_rtp_port
    }

    pub fn server_rtcp_port(&self) -> Option<u16> {
        self.server_rtcp_port
    }

    fn alloc_cseq(&mut self, method: &'static str) -> u32 {
        let cseq = self.next_client_cseq;
        self.next_client_cseq = self.next_client_cseq.saturating_add(1);
        self.pending_requests.insert(cseq, method);
        cseq
    }

    fn client_rtp_ports_line(&self) -> String {
        match self.transport_mode {
            RtpTransportMode::TcpInterleaved => {
                "wfd_client_rtp_ports: RTP/AVP/TCP;interleaved mode=play".to_string()
            }
            RtpTransportMode::UdpUnicast { local_rtp_port } => {
                format!("wfd_client_rtp_ports: RTP/AVP/UDP;unicast {local_rtp_port} 0 mode=play")
            }
        }
    }

    fn setup_transport_header(&self) -> String {
        match self.transport_mode {
            RtpTransportMode::TcpInterleaved => "RTP/AVP/TCP;interleaved=0-1".to_string(),
            RtpTransportMode::UdpUnicast { local_rtp_port } => {
                let rtcp_port = local_rtp_port.saturating_add(1);
                format!("RTP/AVP/UDP;unicast;client_port={local_rtp_port}-{rtcp_port}")
            }
        }
    }

    /// 处理来自手机端 `WifiDisplaySource` 的入站 RTSP 报文（请求或响应），
    /// 返回须写入 TCP 套接字的出站 RTSP 报文列表。
    pub fn handle_message(&mut self, msg: &RtspMessage) -> Result<Vec<Vec<u8>>> {
        if msg.is_response() {
            return self.handle_response(msg);
        }
        let Some(method) = msg.method() else {
            bail!("Malformed RTSP start line: {}", msg.start_line);
        };
        let cseq = msg.cseq().unwrap_or(1);

        match method {
            "OPTIONS" => {
                // M1：服务端查询 Sink 能力 -> 回复 200 OK（可选附带 authMsgAck）并发送 M2 OPTIONS * RTSP/1.0
                self.phase = RtspPhase::OptionsExchanged;
                let mut extra_m1_headers = String::new();
                self.chosen_auth_key_type = 0;
                self.chosen_auth_alg = 0;
                if let (Some(auth_msg), Some(key_type_str), Some(alg_types_str)) = (
                    msg.header("authMsg"),
                    msg.header("authKeyType"),
                    msg.header("authAlgorithmTypes"),
                ) {
                    let phone_key_mask = key_type_str.trim().parse::<u32>().unwrap_or(0);
                    let phone_alg_mask = alg_types_str.trim().parse::<u32>().unwrap_or(0);
                    let has_lyra_key = self
                        .auth_params
                        .as_ref()
                        .is_some_and(|p| !p.auth_key.is_empty());
                    let sink_key_mask = if has_lyra_key { 0x3 } else { 0x1 };
                    let common_key = sink_key_mask & phone_key_mask;
                    let chosen_key_type = if (common_key & 0x2) != 0 {
                        2
                    } else if (common_key & 0x1) != 0 {
                        1
                    } else {
                        0
                    };
                    let chosen_alg = if (phone_alg_mask & 0x4) != 0 {
                        4
                    } else if (phone_alg_mask & 0x2) != 0 {
                        2
                    } else if (phone_alg_mask & 0x1) != 0 {
                        1
                    } else {
                        0
                    };
                    if chosen_key_type != 0 && chosen_alg != 0 {
                        let auth_key = if chosen_key_type == 2 {
                            self.auth_params
                                .as_ref()
                                .map(|p| p.auth_key.clone())
                                .unwrap_or_default()
                        } else {
                            gen_ip_port_auth_key(
                                &self.local_ip,
                                self.local_port,
                                &self.source_ip,
                                self.remote_port,
                            ).into_bytes()
                        };
                        if let Some(ack_hex) =
                            compute_rtsp_hmac_hex(chosen_alg, auth_msg.trim(), &auth_key)
                        {
                            self.chosen_auth_key_type = chosen_key_type;
                            self.chosen_auth_alg = chosen_alg;
                            extra_m1_headers.push_str(&format!(
                                "authKeyType:{chosen_key_type}\r\nauthAlgorithmVal:{chosen_alg}\r\nauthMsgAck:{ack_hex}\r\n"
                            ));
                        }
                    }
                }
                tracing::info!(
                    peer_challenge = msg.header("authMsg").is_some(),
                    peer_key_mask = msg.header("authKeyType").and_then(|v| v.trim().parse::<u32>().ok()),
                    peer_algorithm_mask = msg.header("authAlgorithmTypes").and_then(|v| v.trim().parse::<u32>().ok()),
                    chosen_key_type = self.chosen_auth_key_type,
                    chosen_algorithm = self.chosen_auth_alg,
                    "投屏 RTSP OPTIONS 鉴权协商"
                );
                let reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER\r\n{extra_m1_headers}fastRTSPVersion: 0\r\n\r\n"
                );
                let m2_cseq = self.alloc_cseq("OPTIONS");
                let mut extra_m2_headers = String::from("lib_version: 4.0.6101515 20241212\r\n");
                if self.chosen_auth_key_type != 0 {
                    let now_us = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_micros())
                        .unwrap_or(1);
                    let challenge = md5_hex_lower(now_us.to_string().as_bytes());
                    extra_m2_headers.push_str(&format!("authMsg:{challenge}\r\n"));
                }
                let m2 = format!(
                    "OPTIONS * RTSP/1.0\r\nCSeq: {m2_cseq}\r\nRequire: org.wfa.wfd1.0\r\n{extra_m2_headers}\r\n"
                );
                Ok(vec![reply.into_bytes(), m2.into_bytes()])
            }
            "GET_PARAMETER" => {
                // M3（能力查询）或周期性 GET_PARAMETER 心跳保活
                if msg.body.trim().is_empty() {
                    let reply = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                    );
                    return Ok(vec![reply.into_bytes()]);
                }
                if msg.body.lines().any(|l| l.trim().trim_end_matches(':') == "wfd_tcp_enable") {
                    self.transport_mode = RtpTransportMode::TcpInterleaved;
                }
                self.phase = RtspPhase::CapabilitiesQueried;
                let body = self.build_get_parameter_response_body(&msg.body);
                let reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                Ok(vec![reply.into_bytes()])
            }
            "SET_PARAMETER" => {
                // M4（下发协商参数）或 M5（wfd_trigger_method: SETUP/PLAY/PAUSE/TEARDOWN）
                let mut trigger_method: Option<String> = None;
                self.parse_set_parameter_body(&msg.body, &mut trigger_method);

                let ok_reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                );
                let mut out = vec![ok_reply.into_bytes()];

                if let Some(trigger) = trigger_method {
                    match trigger.as_str() {
                        "SETUP" => {
                            self.phase = RtspPhase::AwaitingSetupResponse;
                            out.push(self.build_setup_request());
                        }
                        "PLAY" => {
                            self.phase = RtspPhase::AwaitingPlayResponse;
                            out.push(self.build_play_request());
                        }
                        "PAUSE" => {
                            self.phase = RtspPhase::Paused;
                            out.push(self.build_pause_request());
                        }
                        "TEARDOWN" => {
                            self.phase = RtspPhase::Teardown;
                            out.push(self.build_teardown_request());
                        }
                        _ => {}
                    }
                } else if self.phase == RtspPhase::CapabilitiesQueried {
                    self.phase = RtspPhase::ParametersSet;
                }
                Ok(out)
            }
            _ => {
                let reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
                );
                Ok(vec![reply.into_bytes()])
            }
        }
    }

    fn handle_response(&mut self, msg: &RtspMessage) -> Result<Vec<Vec<u8>>> {
        let Some(cseq) = msg.cseq() else {
            return Ok(Vec::new());
        };
        let Some(req_method) = self.pending_requests.remove(&cseq) else {
            return Ok(Vec::new());
        };
        let status = msg.status_code().unwrap_or(500);
        if status != 200 {
            bail!("RTSP {req_method} (cseq={cseq}) failed with status {status}");
        }

        match req_method {
            "SETUP" => {
                // 解析 Session 头（剥离 `;timeout=...`）与 Transport `server_port`，随后发出 M7 PLAY
                if let Some(raw_session) = msg.header("Session") {
                    let clean = raw_session
                        .split(';')
                        .next()
                        .unwrap_or(raw_session)
                        .trim()
                        .to_string();
                    self.session_id = Some(clean);
                }
                if let Some(transport_hdr) = msg.header("Transport") {
                    for part in transport_hdr.split(';') {
                        let part = part.trim();
                        if let Some(ports_str) = part.strip_prefix("server_port=") {
                            if let Some((rtp_s, rtcp_s)) = ports_str.split_once('-') {
                                if let (Ok(rtp_p), Ok(rtcp_p)) = (
                                    rtp_s.trim().parse::<u16>(),
                                    rtcp_s.trim().parse::<u16>(),
                                ) {
                                    self.server_rtp_port = Some(rtp_p);
                                    self.server_rtcp_port = Some(rtcp_p);
                                }
                            } else if let Ok(rtp_p) = ports_str.trim().parse::<u16>() {
                                self.server_rtp_port = Some(rtp_p);
                                self.server_rtcp_port = Some(rtp_p.saturating_add(1));
                            }
                        }
                    }
                }
                self.phase = RtspPhase::AwaitingPlayResponse;
                Ok(vec![self.build_play_request()])
            }
            "PLAY" => {
                self.phase = RtspPhase::Playing;
                Ok(Vec::new())
            }
            "PAUSE" => {
                self.phase = RtspPhase::Paused;
                Ok(Vec::new())
            }
            "TEARDOWN" => {
                self.phase = RtspPhase::Teardown;
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn build_get_parameter_response_body(&self, req_body: &str) -> String {
        let mut lines = Vec::new();
        for raw_line in req_body.lines() {
            let param = raw_line.trim().trim_end_matches(':');
            if param.is_empty() {
                continue;
            }
            match param {
                "wfd_video_formats" => {
                    // 最高支持 1080p60 的 CEA/VESA/HH 分辨率位掩码
                    lines.push(
                        "wfd_video_formats: 00 00 02 04 0001FFFF 1FFFFFFF 00000FFF 00 0000 0000 00 none none"
                            .to_string(),
                    );
                }
                "wfd_audio_codecs" => {
                    lines.push("wfd_audio_codecs: AAC 00000001 00".to_string());
                }
                "wfd_audio_codecs_v2" => {
                    lines.push("wfd_audio_codecs_v2: 1 3".to_string());
                }
                "wfd_video_enctype" => {
                    // 0 = H.264（最低延迟且具备通用 SPS/PPS/IDR 恢复能力）
                    lines.push("wfd_video_enctype: 0".to_string());
                }
                "wfd_video_gamuttype" => {
                    lines.push("wfd_video_gamuttype: 0 0".to_string());
                }
                "wfd_video_bitrate" => {
                    lines.push(format!("wfd_video_bitrate: {}", self.negotiated.video_bitrate));
                }
                "wfd_current_video_info" => {
                    lines.push(format!(
                        "wfd_current_video_info: {} {} {} 0",
                        self.negotiated.video_width,
                        self.negotiated.video_height,
                        self.negotiated.video_fps
                    ));
                }
                "wfd_client_rtp_ports" => {
                    lines.push(self.client_rtp_ports_line());
                    if !req_body.lines().any(|l| {
                        matches!(
                            l.trim().trim_end_matches(':'),
                            "miplay_support_image" | "wfd_image_enable" | "wfd_image_enable_v2"
                        )
                    }) {
                        lines.push("miplay_support_image: none".to_string());
                    }
                }
                "wfd_content_protection" => {
                    lines.push("wfd_content_protection: none".to_string());
                }
                "wfd_content_SP_protection" => {
                    lines.push("wfd_content_SP_protection: none".to_string());
                }
                "wfd_uibc_capability" => {
                    lines.push("wfd_uibc_capability: none".to_string());
                }
                "wfd_standby_resume_capability" => {
                    lines.push("wfd_standby_resume_capability: supported".to_string());
                }
                "wfd_idr_request_capability" => {
                    lines.push("wfd_idr_request_capability: 1".to_string());
                }
                "wfd_connector_type" => {
                    lines.push("wfd_connector_type: 07".to_string());
                }
                "wfd_coupled_sink" => {
                    lines.push("wfd_coupled_sink: 00 none".to_string());
                }
                "wfd_3d_video_formats" => {
                    lines.push("wfd_3d_video_formats: none".to_string());
                }
                "wfd_display_edid" => {
                    lines.push("wfd_display_edid: none".to_string());
                }
                "wfd_slice_codec" => {
                    lines.push("wfd_slice_codec: none".to_string());
                }
                "miplay_support_image" | "wfd_image_enable" | "wfd_image_enable_v2" => {
                    lines.push("miplay_support_image: none".to_string());
                }
                "wfd_mirror_control_enable" => {
                    lines.push("wfd_mirror_control_enable:enable".to_string());
                }
                "wfd_support_secure_win" => {
                    lines.push("wfd_support_secure_win:enable".to_string());
                }
                "wfd_delay_test_enable" => {
                    lines.push("wfd_delay_test_enable:enable".to_string());
                }
                "wfd_micc_options_v2" => {
                    lines.push("wfd_micc_options_v2: none".to_string());
                }
                "device_info" => {
                    lines.push(format!(
                        "device_info: {} {} {} {} {} {} {}",
                        self.negotiated.video_width,
                        self.negotiated.video_height,
                        self.negotiated.video_bitrate,
                        self.negotiated.video_width,
                        self.negotiated.video_height,
                        self.negotiated.video_width,
                        self.negotiated.video_height
                    ));
                }
                "wfd_tcp_enable" => {
                    lines.push("wfd_tcp_enable:enable".to_string());
                }
                "wfd_tcp_multi_session_enable" => {
                    lines.push("wfd_tcp_multi_session_enable:enable".to_string());
                }
                "wfd_dynamic_video_enable" => {
                    lines.push("wfd_dynamic_video_enable: 1".to_string());
                }
                "xiaomi_Screen_Width" => {
                    lines.push(format!(
                        "xiaomi_Screen_Width: {}",
                        self.negotiated.video_width
                    ));
                }
                "xiaomi_Screen_Height" => {
                    lines.push(format!(
                        "xiaomi_Screen_Height: {}",
                        self.negotiated.video_height
                    ));
                }
                "xiaomi_Video_MaxBitrate" => {
                    lines.push(format!(
                        "xiaomi_Video_MaxBitrate: {}",
                        self.negotiated.video_bitrate
                    ));
                }
                "xiaomi_Framerate" => {
                    lines.push(format!(
                        "xiaomi_Framerate: {}",
                        self.negotiated.video_fps
                    ));
                }
                "xiaomi_Rotation_Mode" => {
                    lines.push("xiaomi_Rotation_Mode: 0".to_string());
                }
                "xiaomi_Cast_Mode" => {
                    lines.push("xiaomi_Cast_Mode: 0".to_string());
                }
                "xiaomi_codec_type" => {
                    // 按运行期探测到的原生 HEVC 解码能力决定是否向手机宣告 HEVC，
                    // 避免未安装对应解码器时协商到无法原生解码的 HEVC 流。
                    let codecs = if self.advertise_hevc { "0 1" } else { "0" };
                    lines.push(format!("xiaomi_codec_type: {codecs}"));
                }
                "xiaomi_mouse_support" => {
                    lines.push("xiaomi_mouse_support: 1".to_string());
                }
                "xiaomi_Cursor_Render" => {
                    lines.push("xiaomi_Cursor_Render: 1".to_string());
                }
                "xiaomi_IDR_Request" => {
                    lines.push("xiaomi_IDR_Request: 1".to_string());
                }
                "xiaomi_keepalive_time" => {
                    lines.push("xiaomi_keepalive_time: 10".to_string());
                }
                "xiaomi_v2_audio_info" => {
                    lines.push("xiaomi_v2_audio_info: 48000 16 2 3 192000".to_string());
                }
                "wfd_buffer_capabity" => {
                    // 对应 WifiDisplaySink::registerWFDCapability (0xb5d364)：
                    // 配置 auth_key 时基值为 0x64 (100)，否则为 0x24 (36)；按位或 0x02 得 102 或 38。
                    let cap = if self
                        .auth_params
                        .as_ref()
                        .is_some_and(|p| !p.auth_key.is_empty())
                    {
                        102
                    } else {
                        38
                    };
                    lines.push(format!("wfd_buffer_capabity: {cap}"));
                }
                "wfd_vnd_sec_max_FPS" => {
                    lines.push(format!("wfd_vnd_sec_max_FPS: {}", self.negotiated.video_fps));
                }
                "wfd_video_decode_ability" => {
                    lines.push("wfd_video_decode_ability: 1".to_string());
                }
                "lib_version" => {
                    lines.push("lib_version: 0_".to_string());
                }
                "wfd_enable_slice" => {
                    lines.push("wfd_enable_slice: 0".to_string());
                }
                "wfd_prefer_gamut" => {
                    lines.push("wfd_prefer_gamut: 0".to_string());
                }
                "wfd_data_encrypt" => {
                    let enc = if self.negotiated.aes_key.is_some() && self.negotiated.aes_iv.is_some() {
                        1
                    } else {
                        0
                    };
                    lines.push(format!("wfd_data_encrypt: {enc}"));
                }
                "wfd_idr_request_to_source_by_rtsp" => {
                    lines.push("wfd_idr_request_to_source_by_rtsp: 1".to_string());
                }
                _ => {}
            }
        }
        let mut out = lines.join("\r\n");
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        out
    }

    fn parse_set_parameter_body(&mut self, body: &str, trigger_method: &mut Option<String>) {
        for raw_line in body.lines() {
            let line = raw_line.trim();
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "wfd_trigger_method" => {
                    *trigger_method = Some(val.to_uppercase());
                }
                "wfd_presentation_URL" => {
                    if let Some(url) = val.split_whitespace().next() {
                        if url != "none" && !url.is_empty() {
                            self.negotiated.stream_url = url.replace(
                                "localhost",
                                &self.source_ip,
                            );
                        }
                    }
                }
                "wfd_video_enctype" | "xiaomi_codec_type" => {
                    if let Some(first) = val.split_whitespace().next() {
                        if first == "1" || first.eq_ignore_ascii_case("hevc") || first.eq_ignore_ascii_case("h265") {
                            self.negotiated.video_codec = VideoCodec::Hevc;
                        } else if first == "0" || first.eq_ignore_ascii_case("avc") || first.eq_ignore_ascii_case("h264") {
                            self.negotiated.video_codec = VideoCodec::H264;
                        }
                    }
                }
                "wfd_video_bitrate" | "xiaomi_Video_MaxBitrate" => {
                    if let Ok(br) = val.split_whitespace().next().unwrap_or("").parse::<u32>() {
                        if br > 0 {
                            self.negotiated.video_bitrate = br;
                        }
                    }
                }
                "xiaomi_Screen_Width" => {
                    if let Ok(w) = val.split_whitespace().next().unwrap_or("").parse::<u32>() {
                        if w > 0 {
                            self.negotiated.video_width = w;
                        }
                    }
                }
                "xiaomi_Screen_Height" => {
                    if let Ok(h) = val.split_whitespace().next().unwrap_or("").parse::<u32>() {
                        if h > 0 {
                            self.negotiated.video_height = h;
                        }
                    }
                }
                "xiaomi_Framerate" => {
                    if let Ok(fps) = val.split_whitespace().next().unwrap_or("").parse::<u32>() {
                        if fps > 0 {
                            self.negotiated.video_fps = fps;
                        }
                    }
                }
                "wfd_video_gamuttype" => {
                    if let Ok(g) = val.split_whitespace().next().unwrap_or("").parse::<u32>() {
                        self.negotiated.video_gamut = g;
                    }
                }
                "wfd_audio_codecs" => {
                    if let Some(first) = val.split_whitespace().next() {
                        if first.eq_ignore_ascii_case("LPCM") {
                            self.negotiated.audio_codec = "LPCM".to_string();
                        } else if first.eq_ignore_ascii_case("AAC") {
                            self.negotiated.audio_codec = "AAC".to_string();
                        }
                    }
                }
                "wfd_audio_codecs_v2" => {
                    // 小米扩展音频协商头：首字段 `0` = LPCM，`1` = AAC-LC
                    if let Some(first) = val.split_whitespace().next() {
                        if first == "0" || first.eq_ignore_ascii_case("LPCM") {
                            self.negotiated.audio_codec = "LPCM".to_string();
                        } else if first == "1" || first.eq_ignore_ascii_case("AAC") {
                            self.negotiated.audio_codec = "AAC".to_string();
                        }
                    }
                }
                "wfd_type_encryp" => {
                    let first = val.split_whitespace().next().unwrap_or("0");
                    self.negotiated.encrypted = first != "0" && first != "none";
                }
                "wfd_encry_key" => {
                    if let Some(bytes) = parse_hex_16_bytes(val) {
                        self.negotiated.aes_key = Some(bytes);
                        self.negotiated.encrypted = true;
                    }
                }
                "wfd_encry_iv" => {
                    if let Some(bytes) = parse_hex_16_bytes(val) {
                        self.negotiated.aes_iv = Some(bytes);
                    }
                }
                _ => {}
            }
        }
    }

    /// 构造 M6 `SETUP` 请求。
    pub fn build_setup_request(&mut self) -> Vec<u8> {
        let cseq = self.alloc_cseq("SETUP");
        let transport = self.setup_transport_header();
        let url = &self.negotiated.stream_url;
        format!(
            "SETUP {url} RTSP/1.0\r\nCSeq: {cseq}\r\nTransport: {transport}\r\n\r\n"
        )
        .into_bytes()
    }

    /// 构造 M7 `PLAY` 请求。
    pub fn build_play_request(&mut self) -> Vec<u8> {
        let cseq = self.alloc_cseq("PLAY");
        let url = &self.negotiated.stream_url;
        let session_hdr = self
            .session_id
            .as_ref()
            .map(|s| format!("Session: {s}\r\n"))
            .unwrap_or_default();
        format!("PLAY {url} RTSP/1.0\r\nCSeq: {cseq}\r\n{session_hdr}\r\n").into_bytes()
    }

    /// 构造 `PAUSE` 请求。
    pub fn build_pause_request(&mut self) -> Vec<u8> {
        let cseq = self.alloc_cseq("PAUSE");
        let url = &self.negotiated.stream_url;
        let session_hdr = self
            .session_id
            .as_ref()
            .map(|s| format!("Session: {s}\r\n"))
            .unwrap_or_default();
        format!("PAUSE {url} RTSP/1.0\r\nCSeq: {cseq}\r\n{session_hdr}\r\n").into_bytes()
    }

    /// 构造带 `wfd_idr_request` 的 `SET_PARAMETER` 请求，向手机请求立即发送 IDR 关键帧。
    pub fn build_idr_request(&mut self) -> Vec<u8> {
        let cseq = self.alloc_cseq("SET_PARAMETER");
        let body = "wfd_idr_request\r\n";
        let session_hdr = self
            .session_id
            .as_ref()
            .map(|s| format!("Session: {s}\r\n"))
            .unwrap_or_default();
        format!(
            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {cseq}\r\n{session_hdr}Content-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// 构造 `TEARDOWN` 请求。
    pub fn build_teardown_request(&mut self) -> Vec<u8> {
        let cseq = self.alloc_cseq("TEARDOWN");
        let url = &self.negotiated.stream_url;
        let session_hdr = self
            .session_id
            .as_ref()
            .map(|s| format!("Session: {s}\r\n"))
            .unwrap_or_default();
        format!("TEARDOWN {url} RTSP/1.0\r\nCSeq: {cseq}\r\n{session_hdr}\r\n").into_bytes()
    }
}

fn parse_hex_16_bytes(val: &str) -> Option<[u8; 16]> {
    let parts: Vec<&str> = val.split_whitespace().collect();
    if parts.len() == 16 {
        let mut out = [0u8; 16];
        for (i, part) in parts.iter().enumerate() {
            out[i] = u8::from_str_radix(part, 16).ok()?;
        }
        return Some(out);
    }
    if val.len() == 32 {
        let decoded = hex::decode(val).ok()?;
        if decoded.len() == 16 {
            let mut out = [0u8; 16];
            out.copy_from_slice(&decoded);
            return Some(out);
        }
    }
    None
}


/// MiPlay 类型 1 按 RTSP 服务端、客户端的顺序拼接地址和十进制端口。
/// 桌面 Sink 主动连接手机，故先写远端。参见 Android `libmirror-jni` 的
/// `TCPSession::writeMore` 与 `WifiDisplaySink::genAuthKey(1)`。
/// 将 ASCII 数字偏移 `+0x31` 后返回 32 位小写 MD5 十六进制摘要。
pub fn gen_ip_port_auth_key(
    local_ip: &str,
    local_port: u16,
    remote_ip: &str,
    remote_port: u16,
) -> String {
    let raw = format!("{remote_ip}{remote_port}{local_ip}{local_port}");
    let shifted: Vec<u8> = raw
        .bytes()
        .map(|b| if b.is_ascii_digit() { b + 0x31 } else { b })
        .collect();
    md5_hex_lower(&shifted)
}

/// 对应 `OAuth::hmac<SHA256 / SHA1 / MD5>`（`0xb4284c..0xb42d50`）：
/// 使用 `key` 计算 `message` 的小写十六进制 HMAC。
pub fn compute_rtsp_hmac_hex(alg: u32, message: &str, key: &[u8]) -> Option<String> {
    use hmac::{Hmac, KeyInit, Mac};
    match alg {
        4 => {
            type HmacSha256 = Hmac<sha2::Sha256>;
            let mut mac = HmacSha256::new_from_slice(key).ok()?;
            mac.update(message.as_bytes());
            Some(hex::encode(mac.finalize().into_bytes()))
        }
        2 => {
            type HmacSha1 = Hmac<sha1::Sha1>;
            let mut mac = HmacSha1::new_from_slice(key).ok()?;
            mac.update(message.as_bytes());
            Some(hex::encode(mac.finalize().into_bytes()))
        }
        1 => Some(hmac_md5_hex_lower(message.as_bytes(), key)),
        _ => None,
    }
}

fn hmac_md5_hex_lower(message: &[u8], key: &[u8]) -> String {
    let mut block_key = [0u8; 64];
    if key.len() > 64 {
        let hashed = md5_raw(key);
        block_key[..16].copy_from_slice(&hashed);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block_key[i];
        opad[i] ^= block_key[i];
    }
    let mut inner = Vec::with_capacity(64 + message.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(message);
    let inner_hash = md5_raw(&inner);

    let mut outer = Vec::with_capacity(64 + 16);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    hex::encode(md5_raw(&outer))
}

fn md5_hex_lower(input: &[u8]) -> String {
    hex::encode(md5_raw(input))
}

fn md5_raw(input: &[u8]) -> [u8; 16] {
    crate::host::legacy_digest::md5_raw(input)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wfd_rtsp_m1_to_m7_handshake_and_interleaved_deframing() {
        let mut deframer = RtspStreamDeframer::new();
        let mut session = WfdRtspSession::new("192.168.1.50", RtpTransportMode::TcpInterleaved);

        // M1：服务端发送 OPTIONS * RTSP/1.0
        deframer.push_bytes(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n",
        );
        let Some(RtspStreamFrame::Message(m1)) = deframer.next_frame().unwrap() else {
            panic!("expected M1 message");
        };
        let m1_out = session.handle_message(&m1).unwrap();
        assert_eq!(m1_out.len(), 2); // M1 200 OK + M2 OPTIONS
        assert_eq!(session.phase(), RtspPhase::OptionsExchanged);

        // M3：服务端发送 GET_PARAMETER
        let m3_body = "wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_video_enctype\r\nwfd_client_rtp_ports\r\n";
        let m3_raw = format!(
            "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            m3_body.len(),
            m3_body
        );
        deframer.push_bytes(m3_raw.as_bytes());
        let Some(RtspStreamFrame::Message(m3)) = deframer.next_frame().unwrap() else {
            panic!("expected M3 message");
        };
        let m3_out = session.handle_message(&m3).unwrap();
        assert_eq!(m3_out.len(), 1);
        let m3_reply_str = String::from_utf8_lossy(&m3_out[0]);
        assert!(m3_reply_str.contains("wfd_client_rtp_ports: RTP/AVP/TCP;interleaved mode=play"));
        assert!(m3_reply_str.contains("wfd_video_enctype: 0"));

        // M4：服务端发送 SET_PARAMETER，指定编解码器与码率
        let m4_body = "wfd_video_enctype: 1\r\nwfd_video_bitrate: 15000000\r\nwfd_presentation_URL: rtsp://192.168.1.50/wfd1.0/streamid=0 none\r\n";
        let m4_raw = format!(
            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 3\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            m4_body.len(),
            m4_body
        );
        deframer.push_bytes(m4_raw.as_bytes());
        let Some(RtspStreamFrame::Message(m4)) = deframer.next_frame().unwrap() else {
            panic!("expected M4 message");
        };
        let m4_out = session.handle_message(&m4).unwrap();
        assert_eq!(m4_out.len(), 1);
        assert_eq!(session.negotiated().video_codec, VideoCodec::Hevc);
        assert_eq!(session.negotiated().video_bitrate, 15_000_000);

        // M5：服务端发送 SET_PARAMETER（wfd_trigger_method: SETUP）
        let m5_body = "wfd_trigger_method: SETUP\r\n";
        let m5_raw = format!(
            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 4\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            m5_body.len(),
            m5_body
        );
        deframer.push_bytes(m5_raw.as_bytes());
        let Some(RtspStreamFrame::Message(m5)) = deframer.next_frame().unwrap() else {
            panic!("expected M5 message");
        };
        let m5_out = session.handle_message(&m5).unwrap();
        assert_eq!(m5_out.len(), 2); // M5 200 OK + M6 SETUP 请求
        assert_eq!(session.phase(), RtspPhase::AwaitingSetupResponse);
        let setup_str = String::from_utf8_lossy(&m5_out[1]);
        assert!(setup_str.starts_with("SETUP rtsp://192.168.1.50/wfd1.0/streamid=0 RTSP/1.0"));
        assert!(setup_str.contains("Transport: RTP/AVP/TCP;interleaved=0-1"));

        // M6 响应：服务端返回 200 OK 与 Session ID -> 触发 M7 PLAY
        deframer.push_bytes(
            b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: 987654321;timeout=30\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n",
        );
        let Some(RtspStreamFrame::Message(m6_resp)) = deframer.next_frame().unwrap() else {
            panic!("expected M6 response");
        };
        let m6_out = session.handle_message(&m6_resp).unwrap();
        assert_eq!(m6_out.len(), 1); // M7 PLAY 请求
        assert_eq!(session.session_id(), Some("987654321"));
        assert_eq!(session.phase(), RtspPhase::AwaitingPlayResponse);

        // M7 响应与交织 RTP 帧紧邻到达
        deframer.push_bytes(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: 987654321\r\n\r\n");
        deframer.push_bytes(&[b'$', 0, 0x00, 0x04, 0xDE, 0xAD, 0xBE, 0xEF]);

        let Some(RtspStreamFrame::Message(m7_resp)) = deframer.next_frame().unwrap() else {
            panic!("expected M7 response");
        };
        session.handle_message(&m7_resp).unwrap();
        assert_eq!(session.phase(), RtspPhase::Playing);

        let Some(RtspStreamFrame::Interleaved { channel, payload }) =
            deframer.next_frame().unwrap()
        else {
            panic!("expected interleaved RTP frame");
        };
        assert_eq!(channel, 0);
        assert_eq!(payload, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn m1_endpoint_auth_uses_server_then_client_even_with_signaled_key() {
        let mut session = WfdRtspSession::new("192.0.2.44", RtpTransportMode::TcpInterleaved);
        session.set_socket_endpoints("198.51.100.7", 53671, 8123);
        session.set_auth_params(Some(MiPlayCallKey {
            auth_key: b"fixture-unused-signaled-key".to_vec(),
            ..Default::default()
        }));
        let mut frames = RtspStreamDeframer::new();
        frames.push_bytes(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 17\r\nauthMsg:fixture-rtsp-challenge\r\nauthKeyType:1\r\nauthAlgorithmTypes:7\r\n\r\n",
        );
        let Some(RtspStreamFrame::Message(options)) = frames.next_frame().unwrap() else {
            panic!("缺少 M1 请求");
        };
        let replies = session.handle_message(&options).unwrap();
        frames.push_bytes(&replies[0]);
        let Some(RtspStreamFrame::Message(ack)) = frames.next_frame().unwrap() else {
            panic!("缺少 M1 应答");
        };
        assert_eq!(ack.cseq(), Some(17));
        assert_eq!(ack.header("authKeyType"), Some("1"));
        assert_eq!(ack.header("authAlgorithmVal"), Some("4"));
        // 使用两个不同的虚构端点和非默认服务端口，由 OpenSSL 独立计算期望值。
        assert_eq!(
            ack.header("authMsgAck"),
            Some("d253c65f7ba251e9e71c38bcc8d3a5fcbe5c26259d649eb8a9365d09b5c34d2b")
        );
    }

    #[test]
    fn wfd_rtsp_uses_binary_signaled_key_without_conversion_and_honors_rejection() {
        let signal = serde_json::json!({"keyBytes": [
            -2, -128, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0,
            0, -1, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0,
        ]});
        let key = MiPlayCallKey::from_json_str(&signal.to_string()).unwrap();
        let mut session = WfdRtspSession::new("192.0.2.50", RtpTransportMode::TcpInterleaved);
        session.set_auth_params(Some(key));
        assert_eq!(session.negotiated().aes_iv.unwrap()[..2], [0, 0xff]);
        let options = RtspMessage {
            start_line: "OPTIONS * RTSP/1.0".into(),
            headers: vec![
                ("CSeq".into(), "1".into()),
                ("authMsg".into(), "fixture-rtsp-challenge".into()),
                ("authKeyType".into(), "2".into()),
                ("authAlgorithmTypes".into(), "4".into()),
            ],
            body: String::new(),
        };
        let replies = session.handle_message(&options).unwrap();
        let response = std::str::from_utf8(&replies[0]).unwrap();
        // 使用 OpenSSL 对虚构输入计算的独立校验值，不能与被测签名实现共用计算路径。
        assert!(response.contains("authMsgAck:6d709f8112310e8de6907c1815f5150f1cac431a6f11d35b8f9695a316932f24\r\n"));
        let denied = RtspMessage {
            start_line: "RTSP/1.0 401 Unauthorized".into(),
            headers: vec![("CSeq".into(), "1".into())],
            body: String::new(),
        };
        assert!(session.handle_message(&denied).is_err());
        assert_ne!(session.phase(), RtspPhase::Playing);
        session.set_auth_params(None);
        assert_eq!(session.negotiated().aes_key, None);
        assert_eq!(session.negotiated().aes_iv, None);
    }

    #[test]
    fn wfd_rtsp_m1_auth_and_m3_buffer_capability() {
        let mut deframer = RtspStreamDeframer::new();
        let mut session = WfdRtspSession::new("192.168.1.50", RtpTransportMode::TcpInterleaved);
        session.set_socket_endpoints("192.168.1.10", 54321, 7236);
        session.set_auth_params(Some(MiPlayCallKey {
            aes_key: b"0123456789abcdef".to_vec(),
            aes_iv: b"fedcba9876543210".to_vec(),
            auth_key: b"0123456789abcdef".to_vec(),
        }));

        // M1 携带 authMsg、authKeyType: 3、authAlgorithmTypes: 4 (HMAC-SHA256)
        deframer.push_bytes(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\nauthMsg: challenge_123\r\nauthKeyType: 3\r\nauthAlgorithmTypes: 4\r\n\r\n",
        );
        let Some(RtspStreamFrame::Message(m1)) = deframer.next_frame().unwrap() else {
            panic!("expected M1");
        };
        let m1_out = session.handle_message(&m1).unwrap();
        assert_eq!(m1_out.len(), 2);
        let m1_resp = String::from_utf8_lossy(&m1_out[0]);
        let expected_hmac =
            compute_rtsp_hmac_hex(4, "challenge_123", b"0123456789abcdef").unwrap();
        assert!(m1_resp.contains("authKeyType:2\r\n"));
        assert!(m1_resp.contains("authAlgorithmVal:4\r\n"));
        assert!(m1_resp.contains(&format!("authMsgAck:{expected_hmac}\r\n")));
        let m2_req = String::from_utf8_lossy(&m1_out[1]);
        assert!(m2_req.contains("lib_version: 4.0.6101515 20241212\r\n"));
        assert!(m2_req.contains("authMsg:"));

        // M3 GET_PARAMETER 查询 wfd_buffer_capabity 与 wfd_data_encrypt
        let m3_body = "wfd_buffer_capabity\r\nwfd_data_encrypt\r\nlib_version\r\n";
        let m3_raw = format!(
            "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            m3_body.len(),
            m3_body
        );
        deframer.push_bytes(m3_raw.as_bytes());
        let Some(RtspStreamFrame::Message(m3)) = deframer.next_frame().unwrap() else {
            panic!("expected M3");
        };
        let m3_out = session.handle_message(&m3).unwrap();
        let m3_resp = String::from_utf8_lossy(&m3_out[0]);
        assert!(m3_resp.contains("wfd_buffer_capabity: 102\r\n"));
        assert!(m3_resp.contains("wfd_data_encrypt: 1\r\n"));
        assert!(m3_resp.contains("lib_version: 0_\r\n"));
    }

    #[test]
    fn m3_xiaomi_codec_type_tracks_reported_hevc_capability() {
        let mut deframer = RtspStreamDeframer::new();
        let mut session = WfdRtspSession::new("192.0.2.60", RtpTransportMode::TcpInterleaved);

        deframer.push_bytes(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n",
        );
        let Some(RtspStreamFrame::Message(m1)) = deframer.next_frame().unwrap() else {
            panic!("expected M1");
        };
        session.handle_message(&m1).unwrap();

        let m3_body = "xiaomi_codec_type\r\n";
        let m3_raw = format!(
            "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            m3_body.len(),
            m3_body
        );
        deframer.push_bytes(m3_raw.as_bytes());
        let Some(RtspStreamFrame::Message(m3)) = deframer.next_frame().unwrap() else {
            panic!("expected M3");
        };

        let h264_only = session.handle_message(&m3).unwrap();
        let h264_only_str = String::from_utf8_lossy(&h264_only[0]);
        assert!(h264_only_str.contains("xiaomi_codec_type: 0\r\n"));
        assert!(!h264_only_str.contains("xiaomi_codec_type: 0 1"));

        session.set_hevc_supported(true);
        let with_hevc = session.handle_message(&m3).unwrap();
        let with_hevc_str = String::from_utf8_lossy(&with_hevc[0]);
        assert!(with_hevc_str.contains("xiaomi_codec_type: 0 1\r\n"));
    }
}
