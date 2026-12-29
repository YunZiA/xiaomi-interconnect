//! RTSP 媒体接收循环、UDP/TCP 传输及解复用调度。

use super::*;
use crate::services::mirror::wgpu_window::MirrorSessionContext;

/// 在 Linux 单向高帧率 TCP 媒体接收套接字上启用 `TCP_QUICKACK`，
/// 防止内核进入 40ms 延迟确认（Delayed ACK）模式阻塞手机端发送窗口。
#[inline]
pub(super) fn enable_tcp_quickack(stream: &TcpStream) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let one: libc::c_int = 1;
        // SAFETY: `stream.as_raw_fd()` 为当前存活 TCP 套接字描述符，`&one` 指向有效 `c_int` 选项值。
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

fn configure_udp_socket(
    sock: UdpSocket,
    recv_buf_bytes: usize,
    timeout: Option<Duration>,
) -> UdpSocket {
    let sock2 = socket2::Socket::from(sock);
    let _ = sock2.set_recv_buffer_size(recv_buf_bytes);
    let sock: UdpSocket = sock2.into();
    let _ = sock.set_read_timeout(timeout);
    sock
}

fn bind_even_udp_socket_pair() -> Option<(UdpSocket, Option<UdpSocket>, u16)> {
    // RTP 使用 52130..52158 的偶数端口，RTCP 使用其后奇数端口，匹配防火墙允许范围。
    for candidate_port in (52130u16..=52158u16).step_by(2) {
        if let Ok(rtp_sock) = UdpSocket::bind(("0.0.0.0", candidate_port)) {
            let rtp_sock =
                configure_udp_socket(rtp_sock, 8 * 1024 * 1024, Some(Duration::from_millis(2)));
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
            let rtp_sock =
                configure_udp_socket(rtp_sock, 8 * 1024 * 1024, Some(Duration::from_millis(2)));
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

/// RTSP 套接字读取终止原因分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RtspReadTermination {
    /// 本端已进入停止或 RTSP Teardown 阶段，对端随会话结束关闭连接。
    ExpectedTeardown,
    /// 对端主动关闭媒体流连接（例如手机端结束投屏或 `ON_HIDE` 后断开）。
    PeerClosed,
    /// 非预期的底层 I/O 读取错误。
    AbnormalError,
}

/// 区分正常结束、对端主动断开与异常 I/O 中断（`kind == None` 表示 EOF `Ok(0)`）。
fn classify_rtsp_read_termination(
    stopping: bool,
    in_teardown: bool,
    kind: Option<std::io::ErrorKind>,
) -> RtspReadTermination {
    use std::io::ErrorKind;
    let is_teardown_close = matches!(
        kind,
        None | Some(
            ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
        )
    );
    if (stopping || in_teardown) && is_teardown_close {
        return RtspReadTermination::ExpectedTeardown;
    }
    if matches!(
        kind,
        None | Some(ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted)
    ) {
        return RtspReadTermination::PeerClosed;
    }
    RtspReadTermination::AbnormalError
}

/// 手机确认 PLAY 后还要等本地输出就绪。失败时保留媒体凭据，由接收循环统一通知手机销毁该屏幕。
fn apply_media_phase(
    phase: RtspPhase,
    ticket: Option<&MediaTicket>,
    stop: &AtomicBool,
    ensure_output: impl FnOnce() -> bool,
) -> bool {
    let cancelled = || stop.load(Ordering::Acquire) || ticket.is_some_and(|t| !t.is_current());
    if cancelled() {
        return false;
    }
    if phase == RtspPhase::Teardown {
        stop.store(true, Ordering::Release);
        return false;
    }
    if phase == RtspPhase::Playing {
        let ready = ensure_output();
        // 子进程完成握手前，用户可能已停止投屏或切换了端点。
        if cancelled() {
            return false;
        }
        if !ready {
            warn!("投屏渲染窗口未能启动，结束本次投屏");
            stop.store(true, Ordering::Release);
            return false;
        }
    }
    if let Some(ticket) = ticket {
        ticket.report_rtsp(phase);
    }
    true
}

fn feed_video_frame_to_player(
    context: &Arc<MirrorSessionContext>,
    codec: VideoCodec,
    annex_b: &[u8],
    is_keyframe: bool,
    source_ip: &str,
    video_window_enabled: bool,
    video_player: &mut Option<VideoWindowProcess>,
    stop_flag: &Arc<AtomicBool>,
) {
    if !video_window_enabled || annex_b.is_empty() || stop_flag.load(Ordering::Acquire) {
        return;
    }
    if video_player.as_ref().is_some_and(|p| p.codec() != codec) {
        *video_player = None;
    }
    if video_player.is_none() {
        *video_player = VideoWindowProcess::spawn_annex_b(
            source_ip,
            codec,
            Arc::clone(stop_flag),
            context.clone(),
        );
    }
    let Some(player) = video_player.as_mut() else {
        warn!("投屏视频帧没有可用的渲染窗口，结束本次投屏");
        stop_flag.store(true, Ordering::Release);
        return;
    };
    if !player.write_video_frame(annex_b, is_keyframe) {
        info!("投屏窗口已关闭，停止接收当前视频流");
        stop_flag.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
fn process_demuxed_frames(
    context: &Arc<MirrorSessionContext>,
    demuxed: Vec<DemuxedMediaFrame>,
    source_ip: &str,
    video_window_enabled: bool,
    video_player: &mut Option<VideoWindowProcess>,
    audio_player: Option<&crate::services::mirror::audio_sink::MirrorAudioPlayer>,
    stop_flag: &Arc<AtomicBool>,
    video_frames: &AtomicU64,
    audio_frames: &AtomicU64,
    keyframes: &AtomicU64,
    frame_cb: &Option<MediaFrameCallback>,
) {
    for media_frame in demuxed {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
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
                    context,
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
pub(super) fn run_rtsp_sink_loop(
    mut stream: TcpStream,
    source_ip: String,
    streaming: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    idr_requested: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    metadata: Arc<CriticalRwLock<super::miplay_sink::StreamMetadata>>,
    video_frames: Arc<AtomicU64>,
    audio_frames: Arc<AtomicU64>,
    keyframes: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
    packet_loss_count: Arc<AtomicU64>,
    frame_cb: Option<MediaFrameCallback>,
    video_window_enabled: bool,
    auth_params: Option<crate::services::mirror::protocol::MiPlayCallKey>,
    context: Arc<MirrorSessionContext>,
    media_ticket: Option<&super::operation::MediaTicket>,
) {
    let _heavy = crate::host::memory::begin_heavy_work("mirror_rtsp_session_ended");
    let mut deframer = RtspStreamDeframer::new();
    let udp_pair: Option<(UdpSocket, Option<UdpSocket>, u16)> = None;
    let transport_mode = RtpTransportMode::TcpInterleaved;
    let mut rtsp = WfdRtspSession::new(source_ip.clone(), transport_mode);
    rtsp.set_hevc_supported(
        crate::services::mirror::media::MirrorVideoDecoder::supports_native(VideoCodec::Hevc),
    );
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
    let has_signaled_auth = auth_params
        .as_ref()
        .is_some_and(|params| !params.auth_key.is_empty());
    rtsp.set_auth_params(auth_params);
    let mut ts_demux = MpegTsDemuxer::new();
    let mut reorder = RtpReorderBuffer::new();
    let mut read_buf = vec![0u8; 128 * 1024];
    let mut udp_buf = [0u8; 65536];
    let mut video_player: Option<VideoWindowProcess> = None;
    let audio_player = crate::services::mirror::audio_sink::MirrorAudioPlayer::spawn(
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

    let connecting = std::time::Instant::now();
    let mut played = false;
    info!(screen_id=?media_ticket.and_then(|t|t.screen()).map(|s|s.screen_id), ?transport_mode, "投屏 RTSP 接收线程启动");
    while !stop_flag.load(Ordering::Acquire)
        && media_ticket.is_none_or(super::operation::MediaTicket::is_current)
    {
        if !played && connecting.elapsed() > Duration::from_secs(25) {
            warn!("投屏 RTSP 协商超时");
            break;
        }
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
                                        &context,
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
                            if let (Some(rtcp), Some(target_rtcp)) =
                                (rtcp_sock.as_ref(), peer_rtcp_addr)
                            {
                                for nack in reorder.pending_nacks() {
                                    let _ = rtcp.send_to(&nack, target_rtcp);
                                }
                            }
                        }
                        _ => {
                            if let (Some(rtcp), Some(target_rtcp)) =
                                (rtcp_sock.as_ref(), peer_rtcp_addr)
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
                                        &context,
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
                let stopping = stop_flag.load(Ordering::Acquire)
                    || media_ticket.is_some_and(|t| !t.is_current());
                let in_teardown = rtsp.phase() == RtspPhase::Teardown;
                match classify_rtsp_read_termination(stopping, in_teardown, None) {
                    RtspReadTermination::ExpectedTeardown => {
                        debug!("RTSP 对端连接已随投屏结束关闭");
                    }
                    RtspReadTermination::PeerClosed => {
                        info!("手机端已关闭 RTSP 媒体流连接");
                    }
                    RtspReadTermination::AbnormalError => {
                        warn!("RTSP 媒体流读取异常中断");
                    }
                }
                break;
            }
            Ok(n) => {
                enable_tcp_quickack(&stream);
                bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                deframer.push_bytes(&read_buf[..n]);
                while !stop_flag.load(Ordering::Acquire) {
                    match deframer.next_frame() {
                        Ok(Some(RtspStreamFrame::Message(msg))) => {
                            info!(
                                start_line = %msg.start_line,
                                body_len = msg.body.len(),
                                "RTSP message received"
                            );
                            match rtsp.handle_message(&msg) {
                                Ok(replies) => {
                                    let mut stats_params = rtsp.negotiated().clone();
                                    // 统计快照不持有实际解密所需的密钥或 IV。
                                    stats_params.aes_key = None;
                                    stats_params.aes_iv = None;
                                    if let Ok(mut meta) = metadata.write() {
                                        meta.negotiated = Some(stats_params);
                                    }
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
                                        rtsp.negotiated().aes_key.zip(rtsp.negotiated().aes_iv)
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
                                        // 鉴权头及媒体参数可能携带敏感材料，只记录消息首行。
                                        let reply = String::from_utf8_lossy(&pkt);
                                        info!(reply = %reply.lines().next().unwrap_or_default(), "RTSP message sent");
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
                                            let _ = stream
                                                .set_read_timeout(Some(Duration::from_millis(2)));
                                            playing_fast_timeout_set = true;
                                        }
                                    }
                                    if !apply_media_phase(rtsp.phase(), media_ticket, &stop_flag, || {
                                        if !video_window_enabled {
                                            return true;
                                        }
                                        if video_player.is_none() {
                                            video_player = VideoWindowProcess::spawn_annex_b(
                                                &source_ip,
                                                rtsp.negotiated().video_codec,
                                                Arc::clone(&stop_flag),
                                                context.clone(),
                                            );
                                        }
                                        video_player.as_ref().is_some_and(VideoWindowProcess::is_alive)
                                    }) {
                                        break;
                                    }
                                    if let Ok(mut meta) = metadata.write() {
                                        meta.rtsp_phase = Some(rtsp.phase());
                                    }
                                    played |= rtsp.phase() == RtspPhase::Playing;
                                }
                                Err(err) => {
                                    warn!(?err, phase = ?rtsp.phase(), status = ?msg.status_code(), has_signaled_auth,
                                        has_standard_challenge = msg.header("WWW-Authenticate").is_some(),
                                        "RTSP handshake error");
                                    stop_flag.store(true, Ordering::Release);
                                    break;
                                }
                            }
                        }
                        Ok(Some(RtspStreamFrame::Interleaved { channel, payload })) => {
                            // 通道 0 为 MPEG-TS RTP 媒体流，通道 1 为 RTCP。
                            if channel == 0 {
                                match ts_demux.ingest_rtp_packet(&payload) {
                                    Ok(demuxed) => {
                                        packet_loss_count
                                            .store(ts_demux.packet_loss_count(), Ordering::Relaxed);
                                        process_demuxed_frames(
                                            &context,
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
                let stopping = stop_flag.load(Ordering::Acquire)
                    || media_ticket.is_some_and(|t| !t.is_current());
                let in_teardown = rtsp.phase() == RtspPhase::Teardown;
                match classify_rtsp_read_termination(stopping, in_teardown, Some(err.kind())) {
                    RtspReadTermination::ExpectedTeardown => {
                        debug!(kind = ?err.kind(), "RTSP 对端连接已随投屏结束关闭");
                    }
                    RtspReadTermination::PeerClosed => {
                        info!(kind = ?err.kind(), "手机端已关闭 RTSP 媒体流连接");
                    }
                    RtspReadTermination::AbnormalError => {
                        warn!(?err, "RTSP 媒体流读取异常中断");
                    }
                }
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
    if let Ok(mut meta) = metadata.write() {
        meta.rtsp_phase = Some(RtspPhase::Teardown);
    }
    streaming.store(false, Ordering::Release);
    crate::services::mirror::wgpu_window::notify_mirror_window_closed(
        &context, &source_ip, &stop_flag,
    );
    info!(%source_ip, "MiPlay WFD RTSP sink worker stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::StopToken;

    #[test]
    fn window_failure_keeps_ticket_for_remote_cleanup_without_reporting_playback() {
        let operation = CastOperation::new(&StopToken::default(), None);
        let ticket = operation.attach_media("fixture-display").unwrap();
        let stop = AtomicBool::new(false);
        assert!(!apply_media_phase(RtspPhase::Playing, Some(&ticket), &stop, || false));
        assert!(stop.load(Ordering::Acquire));
        assert_eq!(ticket.phase(), CastSessionState::Negotiating);
        assert!(ticket.finish_with(|| {}));
        assert_eq!(ticket.phase(), CastSessionState::Terminated);
    }

    #[test]
    fn only_current_media_can_start_playback_after_window_handshake() {
        let operation = CastOperation::new(&StopToken::default(), None);
        let old = operation.attach_media("fixture-old").unwrap();
        let stop = AtomicBool::new(false);
        let mut replacement = None;
        assert!(!apply_media_phase(RtspPhase::Playing, Some(&old), &stop, || {
            replacement = operation.attach_media("fixture-new");
            true
        }));
        assert!(!old.finish_with(|| panic!("旧窗口不能关闭新屏幕")));
        let current = replacement.unwrap();
        assert!(apply_media_phase(RtspPhase::Playing, Some(&current), &stop, || {
            assert_eq!(current.phase(), CastSessionState::Negotiating);
            true
        }));
        assert_eq!(current.phase(), CastSessionState::Streaming);
        assert!(!apply_media_phase(RtspPhase::Teardown, Some(&current), &stop, || {
            panic!("结束投屏时不应创建窗口")
        }));
        assert!(current.finish_with(|| {}));
    }

    #[test]
    fn rtsp_read_termination_classifies_teardown_peer_close_and_abnormal_io() {
        use std::io::ErrorKind;

        for kind in [
            None,
            Some(ErrorKind::ConnectionReset),
            Some(ErrorKind::ConnectionAborted),
            Some(ErrorKind::BrokenPipe),
            Some(ErrorKind::UnexpectedEof),
        ] {
            assert_eq!(
                classify_rtsp_read_termination(true, false, kind),
                RtspReadTermination::ExpectedTeardown
            );
            assert_eq!(
                classify_rtsp_read_termination(false, true, kind),
                RtspReadTermination::ExpectedTeardown
            );
        }

        for kind in [
            None,
            Some(ErrorKind::ConnectionReset),
            Some(ErrorKind::ConnectionAborted),
        ] {
            assert_eq!(
                classify_rtsp_read_termination(false, false, kind),
                RtspReadTermination::PeerClosed
            );
        }

        for kind in [
            Some(ErrorKind::BrokenPipe),
            Some(ErrorKind::UnexpectedEof),
            Some(ErrorKind::PermissionDenied),
            Some(ErrorKind::Other),
        ] {
            assert_eq!(
                classify_rtsp_read_termination(false, false, kind),
                RtspReadTermination::AbnormalError
            );
        }

        assert_eq!(
            classify_rtsp_read_termination(true, true, Some(ErrorKind::PermissionDenied)),
            RtspReadTermination::AbnormalError
        );
    }
}
