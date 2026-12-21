use super::*;

static NEXT_CHANNEL_UDP_PORT: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(52118);
fn bind_channel_kcp_listener() -> anyhow::Result<XiaomiKcpListener> {
    for _ in 0..43 {
        let port = NEXT_CHANNEL_UDP_PORT
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |cur| Some(if cur >= 52160 { 52118 } else { cur + 1 }),
            )
            .unwrap_or(52118);
        if let Ok(listener) = XiaomiKcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
        {
            return Ok(listener);
        }
    }
    XiaomiKcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
        .context("bind Xiaomi universalClipboard socket")
}

/// Server-side state for Xiaomi's Channel SDK wrapper around the clipboard
/// business protobufs.
///
/// The authenticated logical connection only negotiates the peer port and
/// keys. Clipboard RPCs are carried by a separate phone-initiated KCP session
/// on [`socket_port`], never by logical MessageCenter payload frames.
pub struct UniversalClipboardChannelServer {
    pub(crate) client_channel_id: u32,
    pub(crate) server_channel_id: u32,
    pub(crate) socket_port: u16,
    pub(crate) transport_key: [u8; 32],
    pub(crate) response_user_security_key: [u8; 32],
    pub(crate) proxy_secret_key: Option<[u8; 32]>,
    pub(crate) listener: Option<XiaomiKcpListener>,
    pub(crate) is_mishare: bool,
}


pub(crate) struct ChannelSocketEndpoint {
    pub(crate) address: SocketAddr,
    pub(crate) channel_id: u32,
}

impl UniversalClipboardChannelServer {

    pub fn from_connection_private_data_for_service(
        bytes: &[u8],
        is_mishare: bool,
    ) -> anyhow::Result<Self> {
        let user_info = ChannelUserInfo::decode(bytes)
            .context("decode Xiaomi Channel UserInfo private data")?;
        if !user_info.peer_port_request.is_empty() {
            let request = RequestOfPeerPort::decode(user_info.peer_port_request.as_slice())
                .context("decode Xiaomi Channel peer-port request")?;
            return Self::from_peer_port_request(request, is_mishare);
        }
        if !user_info.proxy_channel_request.is_empty() {
            let request =
                RequestOfCreateProxyChannel::decode(user_info.proxy_channel_request.as_slice())
                    .context("decode Xiaomi Channel proxy-channel request")?;
            return Self::from_proxy_channel_request(request, is_mishare);
        }
        bail!("Xiaomi Channel UserInfo has neither peer-port nor proxy-channel request");
    }

    pub(crate) fn from_peer_port_request(
        request: RequestOfPeerPort,
        is_mishare: bool,
    ) -> anyhow::Result<Self> {
        if request.client_channel_id == 0 {
            bail!("Xiaomi Channel peer-port request has no client channel id");
        }
        if request.trans_key.len() != 32 {
            bail!("invalid Xiaomi Channel transport key length");
        }
        if !request.user_security_key.is_empty() && request.user_security_key.len() != 32 {
            bail!("invalid Xiaomi Channel user-security-key length");
        }

        let mut random = [0_u8; 36];
        rand::rng().fill_bytes(&mut random);
        let server_channel_id =
            (u32::from_le_bytes(random[..4].try_into().expect("four bytes")) & 0x7fff_ffff).max(1);
        let listener = bind_channel_kcp_listener()?;
        let socket_port = listener
            .local_addr()
            .context("read Xiaomi universalClipboard socket port")?
            .port();
        // SocketPacket is constructed once per channel and uses the client's
        // `transKey` in both directions. ResponseOfPeerPort field 7 is the
        // server-side user security key; it is not the SocketPacket AES key.
        let transport_key = request
            .trans_key
            .as_slice()
            .try_into()
            .expect("transport key length checked above");
        let response_user_security_key = random[4..]
            .try_into()
            .expect("random response key is 32 bytes");

        Ok(Self {
            client_channel_id: request.client_channel_id,
            server_channel_id,
            socket_port,
            transport_key,
            response_user_security_key,
            proxy_secret_key: None,
            listener: Some(listener),
            is_mishare,
        })
    }

    fn from_proxy_channel_request(
        request: RequestOfCreateProxyChannel,
        is_mishare: bool,
    ) -> anyhow::Result<Self> {
        if request.client_channel_id == 0 {
            bail!("Xiaomi Channel proxy-channel request has no client channel id");
        }
        if request.user_security_key.len() != 32 {
            bail!("invalid Xiaomi Channel proxy user-security-key length");
        }
        let mut random = [0_u8; 36];
        rand::rng().fill_bytes(&mut random);
        let server_channel_id =
            (u32::from_le_bytes(random[..4].try_into().expect("four bytes")) & 0x7fff_ffff).max(1);
        let response_user_security_key: [u8; 32] = random[4..]
            .try_into()
            .expect("random response key is 32 bytes");
        let client_random: [u8; 32] = request
            .user_security_key
            .as_slice()
            .try_into()
            .expect("client random length checked above");
        let proxy_key = derive_proxy_channel_secret_key(&client_random, &response_user_security_key);
        Ok(Self {
            client_channel_id: request.client_channel_id,
            server_channel_id,
            socket_port: 0,
            transport_key: proxy_key,
            response_user_security_key,
            proxy_secret_key: Some(proxy_key),
            listener: None,
            is_mishare,
        })
    }

    /// Parses a connected logical payload containing `ChannelProtocol` type 2
    /// (`RequestOfPeerPort`) or type 5 (`RequestOfCreateProxyChannel`).
    pub fn from_channel_protocol_request(
        plaintext: &[u8],
        is_mishare: bool,
    ) -> anyhow::Result<Option<Self>> {
        let Ok(proto) = decode_channel_protocol(plaintext) else {
            return Ok(None);
        };
        match proto.protocol_type {
            CHANNEL_PROTOCOL_REQUEST_PEER_PORT => {
                let req = RequestOfPeerPort::decode(proto.payload)
                    .context("decode Xiaomi Channel peer-port request")?;
                Ok(Some(Self::from_peer_port_request(req, is_mishare)?))
            }
            CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL => {
                let req = RequestOfCreateProxyChannel::decode(proto.payload)
                    .context("decode Xiaomi Channel proxy-channel request")?;
                Ok(Some(Self::from_proxy_channel_request(req, is_mishare)?))
            }
            _ => Ok(None),
        }
    }

    pub fn matches_socket_request(&self, other: &Self) -> bool {
        self.proxy_secret_key.is_none()
            && other.proxy_secret_key.is_none()
            && self.client_channel_id == other.client_channel_id
            && self.transport_key == other.transport_key
    }

    /// Decodes a `CHANNEL_PROTOCOL_EXTERNAL_DATA` (`1`) frame sent over a proxy channel.
    pub fn decode_external_data(&self, plaintext: &[u8]) -> Option<Vec<u8>> {
        let proto = decode_channel_protocol(plaintext).ok()?;
        if proto.protocol_type != CHANNEL_PROTOCOL_EXTERNAL_DATA || proto.payload.len() <= 4 {
            return None;
        }
        let key = self.proxy_secret_key.as_ref().unwrap_or(&self.transport_key);
        decode_proxy_channel_business_packet(&proto.payload[4..], key)
    }

    /// Encodes a business reply into `CHANNEL_PROTOCOL_EXTERNAL_DATA` (`1`) frames
    /// addressed to `self.client_channel_id`.
    pub fn encode_external_data_packets(
        &self,
        business_payload: &[u8],
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let key = self.proxy_secret_key.as_ref().unwrap_or(&self.transport_key);
        encode_proxy_channel_business_packets(self.client_channel_id, key, business_payload)
    }

    /// Builds ChannelProtocol type 3 (`ResponseOfPeerPort`) or type 6 (`ResponseOfCreateProxyChannel`).
    pub fn open_response(&self) -> anyhow::Result<Vec<u8>> {
        if self.proxy_secret_key.is_some() {
            let response = ResponseOfCreateProxyChannel {
                client_channel_id: self.client_channel_id,
                server_channel_id: self.server_channel_id,
                status: 0,
                user_security_key: self.response_user_security_key.to_vec(),
            };
            tracing::info!(
                client_channel_id = self.client_channel_id,
                server_channel_id = self.server_channel_id,
                is_mishare = self.is_mishare,
                "Building ChannelProtocol ResponseOfCreateProxyChannel"
            );
            return encode_channel_protocol(
                CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
                0,
                &response.encode_to_vec(),
            );
        }
        let response = ResponseOfPeerPort {
            client_channel_id: self.client_channel_id,
            server_channel_id: self.server_channel_id,
            port: u32::from(self.socket_port),
            field4_unknown: 0,
            sdk_socket: 1,
            status: 0,
            user_security_key: self.response_user_security_key.to_vec(),
        };
        tracing::info!(
            client_channel_id = self.client_channel_id,
            server_channel_id = self.server_channel_id,
            socket_port = self.socket_port,
            is_mishare = self.is_mishare,
            "Building ChannelProtocol ResponseOfPeerPort"
        );
        encode_channel_protocol(
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
            0,
            &response.encode_to_vec(),
        )
    }

    /// Starts the one-shot socket worker after the logical peer-port response
    /// has been sent. The listener is already bound, so packets arriving in
    /// the short interval between those operations remain queued by UDP.
    pub fn start_socket_worker(&mut self, history: OutboundClipboardHistory) -> anyhow::Result<()> {
        if self.proxy_secret_key.is_some() {
            return Ok(());
        }
        let Some(listener) = self.listener.take() else {
            return Ok(());
        };
        let server_channel_id = self.server_channel_id;
        let transport_key = self.transport_key;
        let is_mishare = self.is_mishare;
        thread::Builder::new()
            .name("xiaomi-clipboard-channel".into())
            .spawn(move || {
                match serve_socket_channel(listener, server_channel_id, transport_key, history, is_mishare) {
                    Ok(()) => tracing::info!(server_channel_id, "serve_socket_channel completed normally"),
                    Err(error) => tracing::error!(server_channel_id, "serve_socket_channel error: {error:#}"),
                }
            })
            .context("start Xiaomi universalClipboard socket worker")?;
        Ok(())
    }
}


/// Check whether cross-device clipboard sync is enabled (defaults to `true`).
pub fn is_cross_device_clipboard_sync_enabled() -> bool {
    let path = crate::paths::default_data_directory().join("clipboard_sync_enabled.txt");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    true
}

/// Persist whether cross-device clipboard sync is enabled.
pub fn set_cross_device_clipboard_sync_enabled(enabled: bool) -> anyhow::Result<()> {
    let dir = crate::paths::default_data_directory();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("clipboard_sync_enabled.txt");
    std::fs::write(path, if enabled { "1" } else { "0" })?;
    Ok(())
}


/// 对端中途取消发送时 TCP 同样会 EOF，因此「传输结束」必须用字节数判定：
/// 只有收到声明长度才算收完，否则半个文件会被当成成功接收。
fn inbound_stream_complete(expected: usize, received: usize) -> bool {
    expected == 0 || received >= expected
}

pub(crate) fn is_kcp_timeout(err: &anyhow::Error) -> bool {
    err.to_string().contains("timed out waiting for a Xiaomi KCP message")
}

pub(crate) fn serve_socket_channel(
    listener: XiaomiKcpListener,
    server_channel_id: u32,
    transport_key: [u8; 32],
    history: OutboundClipboardHistory,
    is_mishare: bool,
) -> anyhow::Result<()> {
    let mut session = listener.accept(NEGOTIATION_TIMEOUT)?;
    tracing::info!(server_channel_id, "serve_socket_channel accepted! receiving negotiation request...");
    let request = session.receive_message(NEGOTIATION_TIMEOUT)?;
    tracing::info!(server_channel_id, request_len = request.len(), "serve_socket_channel received negotiation request");
    parse_negotiation_request(&request, server_channel_id)?;
    session.send_message(&build_negotiation_response(server_channel_id))?;
    tracing::info!(server_channel_id, "serve_socket_channel sent negotiation response! Channel connected!");

    let channel_cipher = new_channel_cipher(&transport_key);
    let stream_id_store = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let eof_reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let received_bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shared_meta = std::sync::Arc::new(std::sync::Mutex::new((
        format!("inbound-ch-{server_channel_id}"),
        String::from("mishare_received_file.bin"),
        0usize,
    )));

    let temp_file_path = prepare_inbound_part_path(&format!("express_{server_channel_id}"));
    let inbound_finalizer = is_mishare.then(|| MishareInboundFinalizer {
        shared_meta: std::sync::Arc::clone(&shared_meta),
        received_bytes: std::sync::Arc::clone(&received_bytes),
        temp_file_path: temp_file_path.clone(),
        active: std::sync::atomic::AtomicBool::new(false),
    });
    let mut data_port = 0u16;
    if is_mishare {
        let tcp_listener = bind_express_tcp_listener()?;
        data_port = tcp_listener.local_addr()?.port();
        tracing::info!(server_channel_id, data_port, "Bound ExpressDataSocket TCP listener!");
        spawn_express_data_socket_receiver(
            tcp_listener,
            data_port,
            transport_key,
            temp_file_path.clone(),
            std::sync::Arc::clone(&shared_meta),
            std::sync::Arc::clone(&stream_id_store),
            std::sync::Arc::clone(&eof_reached),
            std::sync::Arc::clone(&received_bytes),
        )?;
    }

    let mut rcv_end_sent = false;
    let mut handshake_sent = false;
    // 手机在本通道上用的是 TLV 包装（ExpressChannel）还是裸协议，取消帧要按同一形态回。
    let mut express_tlv_mode = false;
    let channel_connected_at = std::time::Instant::now();
    let mut saved_filename = String::from("mishare_received_file.bin");
    let mut pending_default_size: usize = 0;
    let mut pending_mishare_files: HashMap<String, (String, usize)> = HashMap::new();
    let mut express_bytes_reassembly: Vec<u8> = Vec::new();
    let same_account_peer =
        crate::services::file_transfer::protocol::is_same_account_enrolled();
    let mut session_user_decision: Option<bool> = None;
    let peer_ip_str = session
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "xiaomi-peer".to_string());
    if let Some(host) = crate::runtime::plugins::plugin_host() {
        host.mirror_cast.set_peer_ip(&peer_ip_str, peer_ip_str.clone());
        host.mirror_cast.set_peer_ip("xiaomi-peer", peer_ip_str.clone());
    }
    let mut is_mirror_cast_channel = false;
    let mut last_mirror_hb = std::time::Instant::now();
    loop {
        tracing::debug!(server_channel_id, "serve_socket_channel waiting for business packet...");
        let request = {
            let mut req = None;
            let loop_deadline = std::time::Instant::now() + BUSINESS_PACKET_TIMEOUT;
            while std::time::Instant::now() < loop_deadline {
                if is_mishare
                    && !handshake_sent
                    && channel_connected_at.elapsed() >= Duration::from_millis(120)
                {
                    handshake_sent = true;
                    let handshake_frame = build_tlv_handshake_frame(data_port, &transport_key);
                    if let Ok(wrapped_handshake) = wrap_packet_bytes(&handshake_frame) {
                        tracing::info!(
                            server_channel_id,
                            data_port,
                            "Proactively sending ExpressChannel TlvHandshake to phone..."
                        );
                        let _ = send_encrypted_packet_with_cipher(
                            &mut session,
                            &channel_cipher,
                            &wrapped_handshake,
                        );
                    }
                }
                if is_mishare && !rcv_end_sent && eof_reached.load(std::sync::atomic::Ordering::SeqCst) {
                    let stream_id = stream_id_store.load(std::sync::atomic::Ordering::SeqCst);
                    rcv_end_sent = true;
                    let (tid, fname, expected) = shared_meta
                        .lock()
                        .map(|guard| (guard.0.clone(), guard.1.clone(), guard.2))
                        .unwrap_or_else(|_| {
                            (
                                format!("inbound-ch-{server_channel_id}"),
                                saved_filename.clone(),
                                pending_default_size,
                            )
                        });
                    let received = received_bytes.load(std::sync::atomic::Ordering::SeqCst);
                    let cancelled = crate::services::file_transfer::protocol::mishare_transfer_cancelled(&tid);
                    // 对端中途取消发送时 TCP 同样会 EOF：只有收到的字节数达到声明长度才算成功，
                    // 否则半个文件会被当成「传输完成」提交进下载目录。
                    let complete = inbound_stream_complete(expected, received);
                    if cancelled || !complete {
                        let _ = std::fs::remove_file(&temp_file_path);
                        if !cancelled {
                            crate::services::file_transfer::protocol::report_mishare_progress_failure(
                                &tid,
                                &fname,
                                received as i64,
                                expected.max(1) as i64,
                                "对方取消发送，传输未完成",
                            );
                        }
                        tracing::info!(
                            server_channel_id,
                            stream_id,
                            received,
                            expected,
                            cancelled,
                            "MiShare inbound transfer interrupted; partial file discarded"
                        );
                        if let Some(finalizer) = inbound_finalizer.as_ref() {
                            finalizer.finish();
                        }
                        let rcv_end = build_stream_rcv_end(stream_id, -1);
                        if let Ok(wrapped_end) = wrap_packet_bytes(&rcv_end) {
                            let _ = send_encrypted_packet_with_cipher(
                                &mut session,
                                &channel_cipher,
                                &wrapped_end,
                            );
                        }
                    } else {
                        tracing::info!(server_channel_id, stream_id, "Detected EOF in TCP stream! Sending STREAM_RCV_END to phone...");
                        let rcv_end = build_stream_rcv_end(stream_id, 1);
                        let wrapped_end = wrap_packet_bytes(&rcv_end)?;
                        send_encrypted_packet_with_cipher(&mut session, &channel_cipher, &wrapped_end)?;
                        tracing::info!(server_channel_id, stream_id, "Sent STREAM_RCV_END with result_code=1 (SUCCESS) to phone! Waiting for FileSendComplete...");
                        if temp_file_path.exists() {
                            match finalize_inbound_part_file(&temp_file_path, &saved_filename) {
                                Ok((target, final_sz)) => {
                                    let _ = crate::services::file_transfer::postprocess_received_file(&target);
                                    crate::services::file_transfer::protocol::report_mishare_progress(
                                        &tid,
                                        &saved_filename,
                                        final_sz,
                                        final_sz.max(1),
                                        true,
                                    );
                                    tracing::info!(
                                        target = %target.display(),
                                        bytes = final_sz,
                                        "Finalized received file to Downloads folder on STREAM_RCV_END!"
                                    );
                                    crate::host::notify::mishare_received(&saved_filename, None);
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        server_channel_id,
                                        "Failed to finalize received MiShare part file on STREAM_RCV_END: {err:#}"
                                    );
                                }
                            }
                            if let Some(finalizer) = inbound_finalizer.as_ref() {
                                finalizer.finish();
                            }
                        }
                    }
                }
                // 用户在本机取消：直接查进程级取消集合，这样即使一个字节都还没来到也能通知手机。
                let cancel_tid = shared_meta
                    .lock()
                    .map(|guard| guard.0.clone())
                    .unwrap_or_else(|_| format!("inbound-ch-{server_channel_id}"));
                if is_mishare
                    && !rcv_end_sent
                    && crate::services::file_transfer::protocol::mishare_transfer_cancelled(&cancel_tid)
                {
                    rcv_end_sent = true;
                    let tid = cancel_tid;
                    let stream_id = stream_id_store.load(std::sync::atomic::Ordering::SeqCst);
                    let rcv_end = build_stream_rcv_end(stream_id, -1);
                    if let Ok(wrapped_end) = wrap_packet_bytes(&rcv_end) {
                        let _ = send_encrypted_packet_with_cipher(
                            &mut session,
                            &channel_cipher,
                            &wrapped_end,
                        );
                    }
                    let cancel_bytes =
                        crate::services::file_transfer::protocol::encode_mishare_cancel_frame(&tid);
                    let payload = if express_tlv_mode {
                        wrap_tlv_tag2_frame(&cancel_bytes)
                    } else {
                        cancel_bytes
                    };
                    if let Ok(wrapped_cancel) = wrap_packet_bytes(&payload) {
                        let _ = send_encrypted_packet_with_cipher(
                            &mut session,
                            &channel_cipher,
                            &wrapped_cancel,
                        );
                        let _ = session.wait_send_drained(Duration::from_millis(500));
                    }
                    tracing::info!(
                        server_channel_id,
                        %tid,
                        "Sent MiShare cancel to phone after user cancelled the inbound transfer"
                    );
                    if let Some(finalizer) = inbound_finalizer.as_ref() {
                        finalizer.finish();
                    }
                }
                if is_mirror_cast_channel {
                    if last_mirror_hb.elapsed() >= Duration::from_secs(2) {
                        last_mirror_hb = std::time::Instant::now();
                        let hb =
                            crate::services::mirror::protocol::MirrorCastMessage::Heartbeat.encode();
                        if let Ok(wrapped) = wrap_packet_bytes(&hb) {
                            let _ = send_encrypted_packet_with_cipher(
                                &mut session,
                                &channel_cipher,
                                &wrapped,
                            );
                        }
                    }
                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                        for out_pkt in host.mirror_cast.drain_outbound_for(&peer_ip_str) {
                            if let Ok(wrapped) = wrap_packet_bytes(&out_pkt) {
                                let _ = send_encrypted_packet_with_cipher(
                                    &mut session,
                                    &channel_cipher,
                                    &wrapped,
                                );
                            }
                        }
                    }
                }
                // 投屏反控通道需在 2ms 内快速轮询出站触控/导航指令队列，避免 50ms 接收等待拖慢操控跟手度。
                let recv_poll_timeout = if is_mirror_cast_channel {
                    Duration::from_millis(2)
                } else {
                    Duration::from_millis(50)
                };
                match receive_encrypted_business_packet_with_cipher(
                    &mut session,
                    &channel_cipher,
                    None,
                    recv_poll_timeout,
                ) {
                    Ok(packet) => {
                        if tracing::enabled!(tracing::Level::TRACE) {
                            tracing::trace!(
                                server_channel_id,
                                packet_len = packet.len(),
                                packet_hex = %hex::encode(&packet),
                                "serve_socket_channel decrypted business packet"
                            );
                        } else {
                            tracing::debug!(
                                server_channel_id,
                                packet_len = packet.len(),
                                "serve_socket_channel decrypted business packet"
                            );
                        }
                        req = Some(packet);
                        break;
                    }
                    Err(e) if is_kcp_timeout(&e) => {
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(server_channel_id, "serve_socket_channel receive_encrypted_business_packet: {err:#}");
                        return Err(err);
                    }
                }
            }
            req.context("timed out waiting for business packet")?
        };
        if is_mishare
            && request.starts_with(&[0x01, 0x01, 0xff, 0xff])
            && request.len() < 128
            && (request.len() < 22 || request[18..22] != [0, 5, 0, 0])
        {
            if !handshake_sent {
                tracing::info!(server_channel_id, "serve_socket_channel received TlvHandshake from phone! Replying with TlvHandshake...");
                handshake_sent = true;
                let handshake_frame = build_tlv_handshake_frame(data_port, &transport_key);
                if let Ok(wrapped_handshake) = wrap_packet_bytes(&handshake_frame) {
                    let _ = send_encrypted_packet_with_cipher(
                        &mut session,
                        &channel_cipher,
                        &wrapped_handshake,
                    );
                }
            } else {
                tracing::info!(server_channel_id, "serve_socket_channel received TlvHandshake response from phone! Handshake complete!");
            }
            continue;
        }
        let request_payload = match unwrap_packet_bytes(&request) {
            Ok(payload) => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(
                        server_channel_id,
                        payload_len = payload.len(),
                        payload_hex = %hex::encode(payload),
                        "serve_socket_channel unwrapped payload"
                    );
                } else {
                    tracing::debug!(
                        server_channel_id,
                        payload_len = payload.len(),
                        "serve_socket_channel unwrapped payload"
                    );
                }
                payload
            }
            Err(err) => {
                if is_mishare {
                    match parse_mishare_packet_file_metadata(
                        &request,
                        (pending_default_size > 0).then_some(pending_default_size),
                    ) {
                        Ok(meta) => {
                            let (file_name, expected_len) = pending_mishare_files
                                .get(&meta.tag)
                                .cloned()
                                .unwrap_or_else(|| {
                                    let name = if !meta.file_name.is_empty() {
                                        meta.file_name.clone()
                                    } else {
                                        saved_filename.clone()
                                    } ;
                                    (name, meta.content_len)
                                });
                            let accepted = match session_user_decision {
                                Some(d) => d,
                                None => {
                                    let d = if same_account_peer {
                                        crate::services::file_transfer::protocol::show_mishare_inbound_receiving_window(
                                            &file_name,
                                            expected_len as i64,
                                            "小米设备",
                                        );
                                        true
                                    } else {
                                        crate::services::file_transfer::protocol::prompt_mishare_inbound_confirmation(
                                            &file_name,
                                            expected_len as i64,
                                            "小米设备",
                                        )
                                    };
                                    session_user_decision = Some(d);
                                    d
                                }
                            };
                            if !accepted {
                                let _ = send_encrypted_packet_with_cipher(
                                    &mut session,
                                    &channel_cipher,
                                    &wrap_file_stream_state(meta.packet_id, 4, 0xffff),
                                );
                                continue;
                            }
                            let transfer_id = format!("inbound-ch-{server_channel_id}-{}", meta.packet_id);
                            crate::services::file_transfer::protocol::report_mishare_progress(
                                &transfer_id,
                                &file_name,
                                0,
                                expected_len as i64,
                                false,
                            );
                            tracing::info!(
                                server_channel_id,
                                packet_id = meta.packet_id,
                                %file_name,
                                expected_len,
                                tag = %meta.tag,
                                "Receiving MiShare Packet::FromFile stream over Continuity Channel"
                            );
                            send_encrypted_packet_with_cipher(
                                &mut session,
                                &channel_cipher,
                                &wrap_file_stream_state(0, 2, 0xffff),
                            )?;
                            let part_path = prepare_inbound_part_path(&format!(
                                "kcp_{server_channel_id}_{}",
                                meta.packet_id
                            ));
                            let part_file = std::fs::OpenOptions::new()
                                .create(true)
                                .write(true)
                                .truncate(true)
                                .open(&part_path)
                                .context("open MiShare KCP inbound temporary file")?;
                            let mut part_writer =
                                std::io::BufWriter::with_capacity(1024 * 1024, part_file);
                            let tid_prog = transfer_id.clone();
                            let fname_prog = file_name.clone();
                            let mut last_prog_at = std::time::Instant::now();
                            let stream_res = receive_file_stream_to_writer(
                                &mut session,
                                &transport_key,
                                meta.packet_id,
                                expected_len,
                                &mut part_writer,
                                |done, total| {
                                    if done == 0
                                        || done >= total
                                        || last_prog_at.elapsed() >= Duration::from_millis(50)
                                    {
                                        last_prog_at = std::time::Instant::now();
                                        crate::services::file_transfer::protocol::report_mishare_progress(
                                            &tid_prog,
                                            &fname_prog,
                                            done as i64,
                                            total as i64,
                                            false,
                                        );
                                    }
                                    // 返回 false 让接收循环立刻中止，不再等到传完。
                                    !crate::services::file_transfer::protocol::mishare_transfer_cancelled(&tid_prog)
                                },
                            );
                            let flush_res = part_writer.flush();
                            // 先释放临时文件句柄，确保在 Windows NTFS 上执行 rename 或清理时不发生共享冲突。
                            drop(part_writer);
                            if let Err(stream_err) =
                                stream_res.and_then(|_| flush_res.map_err(Into::into))
                            {
                                let _ = std::fs::remove_file(&part_path);
                                return Err(stream_err);
                            }
                            let (dest_path, final_sz) =
                                finalize_inbound_part_file(&part_path, &file_name)?;
                            let _ = crate::services::file_transfer::postprocess_received_file(&dest_path);
                            crate::services::file_transfer::protocol::report_mishare_progress(
                                &transfer_id,
                                &file_name,
                                final_sz,
                                expected_len as i64,
                                true,
                            );
                            tracing::info!(
                                target = %dest_path.display(),
                                bytes = final_sz,
                                "Saved received MiShare file from Continuity Channel to Downloads"
                            );
                            crate::host::notify::mishare_received(&file_name, None);
                            continue;
                        }
                        Err(file_err) => {
                            tracing::warn!(
                                server_channel_id,
                                "serve_socket_channel unwrap_packet_bytes failed ({err:#}) and parse_mishare_packet_file_metadata failed ({file_err:#})"
                            );
                            continue;
                        }
                    }
                }
                tracing::warn!(server_channel_id, "serve_socket_channel unwrap_packet_bytes failed: {err:#}");
                continue;
            }
        };
        if is_mishare {
            if request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff])
                && request_payload.len() >= 10
                && request_payload[8..10] == [0, 1]
            {
                if !handshake_sent {
                    tracing::info!(
                        server_channel_id,
                        data_port,
                        "serve_socket_channel received unwrapped TlvHandshake from phone! Replying with TlvHandshake..."
                    );
                    handshake_sent = true;
                    let handshake_frame = build_tlv_handshake_frame(data_port, &transport_key);
                    if let Ok(wrapped_handshake) = wrap_packet_bytes(&handshake_frame) {
                        let _ = send_encrypted_packet_with_cipher(
                            &mut session,
                            &channel_cipher,
                            &wrapped_handshake,
                        );
                    }
                } else {
                    tracing::info!(
                        server_channel_id,
                        "serve_socket_channel received unwrapped TlvHandshake response from phone! Handshake complete!"
                    );
                }
                continue;
            }
            if request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff])
                && request_payload.len() >= 10
                && request_payload[8..10] == [0, 3]
            {
                let (stream_id, filename, task_id) = parse_tlv_stream_snd(request_payload);
                stream_id_store.store(stream_id, std::sync::atomic::Ordering::SeqCst);
                if !filename.is_empty() {
                    saved_filename = filename.clone();
                }
                let accepted = match session_user_decision {
                    Some(d) => d,
                    None => {
                        let d = if same_account_peer {
                            crate::services::file_transfer::protocol::show_mishare_inbound_receiving_window(
                                &saved_filename,
                                pending_default_size as i64,
                                "小米设备",
                            );
                            true
                        } else {
                            crate::services::file_transfer::protocol::prompt_mishare_inbound_confirmation(
                                &saved_filename,
                                pending_default_size as i64,
                                "小米设备",
                            )
                        };
                        session_user_decision = Some(d);
                        d
                    }
                };
                if !accepted {
                    let rcv_end = build_stream_rcv_end(stream_id, -1);
                    let wrapped_end = wrap_packet_bytes(&rcv_end)?;
                    let _ = send_encrypted_packet_with_cipher(
                        &mut session,
                        &channel_cipher,
                        &wrapped_end,
                    );
                    continue;
                }
                let tid = if let Ok(mut guard) = shared_meta.lock() {
                    guard.1 = saved_filename.clone();
                    if pending_default_size > 0 {
                        guard.2 = pending_default_size;
                    }
                    guard.0.clone()
                } else {
                    format!("inbound-ch-{server_channel_id}")
                };
                crate::services::file_transfer::protocol::report_mishare_progress(
                    &tid,
                    &saved_filename,
                    0,
                    pending_default_size.max(1) as i64,
                    false,
                );
                tracing::info!(server_channel_id, stream_id, %filename, %task_id, "serve_socket_channel received MiShare Tag 3 (STREAM_SND)! Sending STREAM_RCV_BEGIN...");
                tracing::info!(file = %saved_filename, "MiShare file receiving");
                rcv_end_sent = false;
                eof_reached.store(false, std::sync::atomic::Ordering::SeqCst);
                if let Some(finalizer) = inbound_finalizer.as_ref() {
                    finalizer.begin();
                }
                let rcv_begin = build_stream_rcv_begin(stream_id, 3);
                let wrapped_begin = wrap_packet_bytes(&rcv_begin)?;
                send_encrypted_packet_with_cipher(&mut session, &channel_cipher, &wrapped_begin)?;
                tracing::info!(server_channel_id, stream_id, "Sent STREAM_RCV_BEGIN to phone! Waiting for TCP stream...");
                continue;
            }

            // Extract file metadata if this is a FileSendRequest (either raw or inside TlvExpressFrame::Bytes)
            let is_express_tlv = request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff]);
            express_tlv_mode = is_express_tlv;
            let raw_proto_slice = if let Ok(
                crate::services::file_transfer::protocol::TlvExpressFrame::Bytes(tlv_b),
            ) = &crate::services::file_transfer::protocol::TlvExpressFrame::decode(request_payload)
            {
                express_bytes_reassembly.extend_from_slice(&tlv_b.data);
                let _ = session.pump_keepalive();
                if tlv_b.msg_type != 0 {
                    tracing::info!(
                        server_channel_id,
                        frag_len = tlv_b.data.len(),
                        buffered_len = express_bytes_reassembly.len(),
                        msg_type = tlv_b.msg_type,
                        "serve_socket_channel buffered ExpressChannel TlvBytes fragment, waiting for final fragment..."
                    );
                    continue;
                }
                std::mem::take(&mut express_bytes_reassembly)
            } else if is_express_tlv {
                request_payload
                    .windows(3)
                    .position(|w| w == &[0x08, 0x01, 0x12] || w == &[0x08, 0x07, 0x12])
                    .map(|pos| request_payload[pos..].to_vec())
                    .unwrap_or_else(|| request_payload.to_vec())
            } else {
                request_payload.to_vec()
            };
            if let Ok(proto) =
                crate::services::file_transfer::protocol::MiShareFileSendProtocol::decode(
                    &raw_proto_slice[..],
                )
            {
                if proto.tag
                    == crate::services::file_transfer::protocol::MISHARE_TAG_FILE_SEND_REQUEST
                {
                    if let Ok(req) =
                        crate::services::file_transfer::protocol::MiShareFileSendRequest::decode(
                            &proto.body[..],
                        )
                    {
                        let tid = if req.job_id.is_empty() {
                            format!("inbound-{}", req.request_id)
                        } else if req.job_id.starts_with("inbound-") {
                            req.job_id.clone()
                        } else {
                            format!("inbound-{}", req.job_id)
                        };
                        let sender_label = if req.device_name.trim().is_empty() {
                            "小米设备"
                        } else {
                            req.device_name.trim()
                        };
                        for f in &req.file_info {
                            let sz = usize::try_from(f.size.max(0)).unwrap_or(0);
                            if !f.name.is_empty() {
                                saved_filename = f.name.clone();
                            }
                            if sz > 0 {
                                pending_default_size = sz;
                            }
                            pending_mishare_files.insert(f.id.clone(), (f.name.clone(), sz));
                        }
                        if let Ok(mut guard) = shared_meta.lock() {
                            *guard = (tid, saved_filename.clone(), pending_default_size);
                        }
                        let accepted = if same_account_peer {
                            crate::services::file_transfer::protocol::show_mishare_inbound_receiving_window(
                                &saved_filename,
                                pending_default_size as i64,
                                sender_label,
                            );
                            true
                        } else {
                            crate::services::file_transfer::protocol::prompt_mishare_inbound_confirmation_with_pump(
                                &saved_filename,
                                pending_default_size as i64,
                                sender_label,
                                || {
                                    let _ = session.pump_keepalive();
                                },
                            )
                        };
                        session_user_decision = Some(accepted);
                        if accepted {
                            if let Some(finalizer) = inbound_finalizer.as_ref() {
                                finalizer.begin();
                            }
                        }
                    }
                } else if proto.tag
                    == crate::services::file_transfer::protocol::MISHARE_TAG_FILE_SEND_COMPLETE
                    && temp_file_path.exists()
                    && !shared_meta
                        .lock()
                        .map(|guard| {
                            crate::services::file_transfer::protocol::mishare_transfer_cancelled(&guard.0)
                        })
                        .unwrap_or(false)
                {
                    let final_sz = std::fs::metadata(&temp_file_path)
                        .map(|m| m.len() as i64)
                        .unwrap_or(pending_default_size as i64);
                    let (tid, fname) = shared_meta
                        .lock()
                        .map(|g| (g.0.clone(), g.1.clone()))
                        .unwrap_or_else(|_| {
                            (
                                format!("inbound-ch-{server_channel_id}"),
                                saved_filename.clone(),
                            )
                        });
                    let expected = pending_default_size as i64;
                    if expected > 0 && final_sz < expected {
                        let _ = std::fs::remove_file(&temp_file_path);
                        crate::services::file_transfer::protocol::report_mishare_progress_failure(
                            &tid,
                            &fname,
                            final_sz,
                            expected,
                            "对方取消发送，传输未完成",
                        );
                        tracing::info!(
                            server_channel_id,
                            final_sz,
                            expected,
                            "MiShare inbound transfer incomplete at FileSendComplete; partial file discarded"
                        );
                        if let Some(finalizer) = inbound_finalizer.as_ref() {
                            finalizer.finish();
                        }
                    } else {
                        match finalize_inbound_part_file(&temp_file_path, &saved_filename) {
                            Ok((target, finalized_sz)) => {
                                let _ = crate::services::file_transfer::postprocess_received_file(&target);
                                crate::services::file_transfer::protocol::report_mishare_progress(
                                    &tid,
                                    &saved_filename,
                                    finalized_sz,
                                    finalized_sz.max(1),
                                    true,
                                );
                                tracing::info!(
                                    target = %target.display(),
                                    bytes = finalized_sz,
                                    "Finalized received ExpressDataSocket file to Downloads folder!"
                                );
                                crate::host::notify::mishare_received(&saved_filename, None);
                            }
                            Err(err) => {
                                tracing::warn!(
                                    server_channel_id,
                                    "Failed to finalize ExpressDataSocket part file on FileSendComplete: {err:#}"
                                );
                            }
                        }
                        if let Some(finalizer) = inbound_finalizer.as_ref() {
                            finalizer.finish();
                        }
                    }
                }
            }

            if let Some(raw_resp) =
                crate::services::file_transfer::protocol::try_handle_mishare_control_frame_for_peer(
                    &raw_proto_slice,
                    same_account_peer,
                )
            {
                let resp_payload = if is_express_tlv {
                    wrap_tlv_tag2_frame(&raw_resp)
                } else {
                    raw_resp
                };
                let wrapped_resp = wrap_packet_bytes(&resp_payload)?;
                send_encrypted_packet_with_cipher(&mut session, &channel_cipher, &wrapped_resp)?;
                tracing::info!(
                    server_channel_id,
                    is_express_tlv,
                    resp_len = resp_payload.len(),
                    "Handled MiShare control frame and sent response on Continuity Channel"
                );
                continue;
            }

            tracing::info!(server_channel_id, payload_len = request_payload.len(), "serve_socket_channel ignored unhandled MiShare packet");
            continue;
        }
        let response = match history.handle_channel_request(request_payload) {
            Ok(Some(response)) => response,
            Ok(None) => {
                tracing::info!(server_channel_id, "serve_socket_channel unhandled request, continuing");
                continue;
            }
            Err(err) => {
                let mut plugin_replies = Vec::new();
                let mut handled_by_plugin = false;
                if crate::services::kv_sync::proto::Packet::decode(request_payload).is_ok() {
                    handled_by_plugin = true;
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "DistDatabaseService",
                        "xiaomi-peer",
                        request_payload,
                    );
                } else if crate::services::notify_trans::MessageEntity::decode(request_payload)
                    .is_ok()
                {
                    handled_by_plugin = true;
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "notifi_trans",
                        "xiaomi-peer",
                        request_payload,
                    );
                } else if crate::services::shared_channel::protocol::unwrap_caller_payload(
                    request_payload,
                )
                .is_some()
                {
                    handled_by_plugin = true;
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "shared_channel",
                        "xiaomi-peer",
                        request_payload,
                    );
                } else if crate::services::mirror::signaling::LyraTransMessage::decode(
                    request_payload,
                )
                .is_ok()
                {
                    handled_by_plugin = true;
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "miplayService",
                        &peer_ip_str,
                    request_payload,
                    );
                } else if crate::services::mirror::protocol::MirrorCastMessage::decode(
                    request_payload,
                )
                .is_ok()
                {
                    handled_by_plugin = true;
                    is_mirror_cast_channel = true;
                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                        host.mirror_cast
                            .set_peer_ip(&peer_ip_str, peer_ip_str.clone());
                    }
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "cast",
                        &peer_ip_str,
                        request_payload,
                    );
                }
                if !plugin_replies.is_empty() {
                    for reply in plugin_replies {
                        if let Ok(wrapped) = wrap_packet_bytes(&reply) {
                            let _ = send_encrypted_packet_with_cipher(
                                &mut session,
                                &channel_cipher,
                                &wrapped,
                            );
                        }
                    }
                    continue;
                }
                if handled_by_plugin {
                    continue;
                }
                tracing::warn!(server_channel_id, "serve_socket_channel ignoring non-RPC payload: {err:#}");
                continue;
            }
        };
        match response {
            ChannelResponse::Bytes(response) => {
                send_encrypted_packet_with_cipher(
                    &mut session,
                    &channel_cipher,
                    &wrap_packet_bytes(&response)?,
                )?;
            }
            ChannelResponse::File(file) => {
                let metadata =
                    wrap_packet_file_metadata(file.data.len(), &file.mime_type, &file.file_name)?;
                send_encrypted_packet_with_cipher(&mut session, &channel_cipher, &metadata)?;

                let control = receive_encrypted_business_packet_with_cipher(
                    &mut session,
                    &channel_cipher,
                    None,
                    BUSINESS_PACKET_TIMEOUT,
                )?;
                if std::env::var_os("XIAOMI_CHANNEL_TRACE").is_some() {
                    eprintln!(
                        "TRACE Xiaomi file control len={} hex={}",
                        control.len(),
                        hex::encode(&control)
                    );
                }
                send_file_after_control(&mut session, &transport_key, &file, &control)?;
            }
        }
    }
}

pub(crate) fn send_encrypted_packet(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    plaintext: &[u8],
) -> anyhow::Result<()> {
    let cipher = new_channel_cipher(key);
    send_encrypted_packet_with_cipher(session, &cipher, plaintext)
}

pub(crate) fn send_file_after_control(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    file: &PublishedFileItem,
    control: &[u8],
) -> anyhow::Result<()> {
    parse_file_stream_accept(control)?;
    session.enable_bulk_stream_mode();
    let cipher = new_channel_cipher(transport_key);

    // Packet::FromFile 后续数据不是裸字节流：每个分块必须封装为携带包 ID、绝对偏移与块长的
    // type-3 ChannelFrame，由对端 RtmChannelListener 定位活跃 ReceivedStreamPacket 并写入输出流；
    // 若直接发送原始文件字节，会落入 ClientChannelListener 并被 TlvItem::Deserialize 丢弃。
    for (block_index, chunk) in file.data.chunks(CHANNEL_FILE_DATA_CHUNK_LEN).enumerate() {
        let offset = block_index
            .checked_mul(CHANNEL_FILE_DATA_CHUNK_LEN)
            .context("Xiaomi file stream offset overflow")?;
        let frame = wrap_file_stream_data(0, offset, chunk)?;
        session.wait_for_bulk_send_slot(CHANNEL_FILE_BLOCK_TIMEOUT)?;
        send_encrypted_packet_with_cipher(session, &cipher, &frame)?;
    }

    // 仅发满字节数不会触发 ReceivedStreamPacket 提交落盘；必须显式发送 type 2 / state 3 终态帧，
    // 并在等待对端回传确认前排空 KCP 发送队列，否则 HyperOS 会在超时后取消任务。
    let completed = wrap_file_stream_state(0, 3, 0xffff);
    send_encrypted_packet_with_cipher(session, &cipher, &completed)?;
    session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT)?;

    // 对端在刷盘提交后会回传镜像终态帧；必须在此消费掉，避免被后续 RPC 循环误判为剪贴板请求。
    let result = receive_encrypted_business_packet_with_cipher(
        session,
        &cipher,
        None,
        CHANNEL_FILE_BLOCK_TIMEOUT,
    )?;
    parse_file_stream_success(&result)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::inbound_stream_complete;

    #[test]
    fn interrupted_stream_is_not_complete() {
        assert!(inbound_stream_complete(4096, 4096));
        assert!(inbound_stream_complete(4096, 5000));
        assert!(inbound_stream_complete(0, 0));
        assert!(!inbound_stream_complete(4096, 1024));
        assert!(!inbound_stream_complete(701_939_162, 25_165_824));
    }
}
