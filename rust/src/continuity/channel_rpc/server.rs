#![allow(unused_imports)]
use super::*;

static NEXT_CHANNEL_UDP_PORT: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(52118);
fn bind_channel_kcp_listener() -> anyhow::Result<XiaomiKcpListener> {
    for _ in 0..43 {
        let port = NEXT_CHANNEL_UDP_PORT
            .fetch_update(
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
    pub fn from_connection_private_data(bytes: &[u8]) -> anyhow::Result<Self> {
        Self::from_connection_private_data_for_service(bytes, false)
    }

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

    fn from_peer_port_request(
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
        OsRng.fill_bytes(&mut random);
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
        OsRng.fill_bytes(&mut random);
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
    let path = crate::daemon::default_data_directory().join("clipboard_sync_enabled.txt");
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
    let dir = crate::daemon::default_data_directory();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("clipboard_sync_enabled.txt");
    std::fs::write(path, if enabled { "1" } else { "0" })?;
    Ok(())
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

    let stream_id_store = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let stream_id_clone = std::sync::Arc::clone(&stream_id_store);
    let eof_reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let eof_clone = std::sync::Arc::clone(&eof_reached);
    let shared_meta = std::sync::Arc::new(std::sync::Mutex::new((
        format!("inbound-ch-{server_channel_id}"),
        String::from("mishare_received_file.bin"),
        0usize,
    )));
    let shared_meta_tcp = std::sync::Arc::clone(&shared_meta);

    let temp_file_path = std::env::temp_dir().join(format!("mishare_inbound_{server_channel_id}.bin"));
    let temp_file_clone = temp_file_path.clone();
    let mut data_port = 0u16;
    if is_mishare {
        let tcp_listener = bind_express_tcp_listener()?;
        data_port = tcp_listener.local_addr()?.port();
        tracing::info!(server_channel_id, data_port, "Bound ExpressDataSocket TCP listener!");
        let tcp_transport_key = transport_key;
        std::thread::Builder::new()
            .name("xiaomi-data-socket".into())
            .spawn(move || {
                use std::io::{Read, Write};
                tracing::info!(data_port, "Waiting for phone ExpressDataSocket TCP connection...");
                match tcp_listener.accept() {
                    Ok((mut stream, peer_addr)) => {
                        tracing::info!(data_port, %peer_addr, "Phone ExpressDataSocket TCP connected!");
                        let mut extracted_file = std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(true)
                            .open(&temp_file_clone)
                            .ok();
                        let mut total_bytes = 0usize;
                        let mut extracted_bytes = 0usize;
                        let mut last_report_at = std::time::Instant::now();
                        let mut recv_buf = Vec::new();
                        let mut buf = [0u8; 65536];
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => {
                                    tracing::info!(%peer_addr, total_bytes, extracted_bytes, "Phone ExpressDataSocket TCP connection closed! File transfer completed!");
                                    if extracted_bytes > 0 {
                                        eof_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                                    }
                                    break;
                                }
                                Ok(n) => {
                                    total_bytes += n;
                                    recv_buf.extend_from_slice(&buf[..n]);
                                    if last_report_at.elapsed() >= Duration::from_millis(60) {
                                        last_report_at = std::time::Instant::now();
                                        if let Ok(guard) = shared_meta_tcp.lock() {
                                            let (tid, fname, tot) = &*guard;
                                            let target_tot = (*tot).max(total_bytes).max(1);
                                            let approx_done = total_bytes.min(target_tot.saturating_sub(1));
                                            crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
                                                tid,
                                                fname,
                                                approx_done as i64,
                                                target_tot as i64,
                                                false,
                                            );
                                        }
                                    }
                                    while recv_buf.len() >= 10 {
                                        let pl_sz = u32::from_be_bytes(recv_buf[6..10].try_into().unwrap()) as usize;
                                        if pl_sz == 0 || pl_sz > 20 * 1024 * 1024 {
                                            break;
                                        }
                                        let total_packet_sz = 10 + pl_sz;
                                        if recv_buf.len() >= total_packet_sz {
                                            let encrypted_payload = &recv_buf[10..total_packet_sz];
                                            match decrypt_express_data_payload(&tcp_transport_key, encrypted_payload) {
                                                Ok(decrypted) => {
                                                    tracing::info!(%peer_addr, decrypted_len = decrypted.len(), "Decrypted ExpressData payload frame!");
                                                    if let Some(pos) = decrypted.windows(4).rposition(|w| w == &[0x01, 0x01, 0xff, 0xff]) {
                                                        let chunk = &decrypted[..pos];
                                                        if !chunk.is_empty() {
                                                            eof_clone.store(false, std::sync::atomic::Ordering::SeqCst);
                                                            extracted_bytes += chunk.len();
                                                            if let Some(ef) = &mut extracted_file {
                                                                let _ = ef.write_all(chunk);
                                                            }
                                                            if let Ok(guard) = shared_meta_tcp.lock() {
                                                                let (tid, fname, tot) = &*guard;
                                                                crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
                                                                    tid,
                                                                    fname,
                                                                    extracted_bytes as i64,
                                                                    (*tot).max(extracted_bytes) as i64,
                                                                    false,
                                                                );
                                                            }
                                                            tracing::info!(%peer_addr, chunk_len = chunk.len(), extracted_bytes, "Decrypted and wrote streamlet chunk!");
                                                        } else {
                                                            let stream_id = stream_id_clone.load(std::sync::atomic::Ordering::SeqCst);
                                                            tracing::info!(%peer_addr, stream_id, extracted_bytes, "Received EOF streamlet! Marking EOF flag...");
                                                            eof_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                                                        }
                                                    }
                                                }
                                                Err(e) => {
                                                    tracing::warn!(%peer_addr, pl_sz, "Failed to decrypt ExpressData payload: {e}");
                                                }
                                            }
                                            recv_buf.drain(..total_packet_sz);
                                        } else {
                                            break;
                                        }
                                    }
                                    tracing::info!(%peer_addr, bytes = n, total_bytes, "Phone ExpressDataSocket received data bytes!");
                                }
                                Err(e) => {
                                    tracing::warn!(%peer_addr, total_bytes, "Phone ExpressDataSocket read error: {e}");
                                    if extracted_bytes > 0 {
                                        eof_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(data_port, "ExpressDataSocket accept error: {e}");
                    }
                }
            })
            .context("spawn ExpressDataSocket accept thread")?;
    }

    let mut rcv_end_sent = false;
    let mut handshake_sent = false;
    let channel_connected_at = std::time::Instant::now();
    let mut saved_filename = String::from("mishare_received_file.bin");
    let mut pending_default_size: usize = 0;
    let mut pending_mishare_files: HashMap<String, (String, usize)> = HashMap::new();
    let mut express_bytes_reassembly: Vec<u8> = Vec::new();
    loop {
        tracing::info!(server_channel_id, "serve_socket_channel waiting for business packet...");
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
                        let _ = send_encrypted_packet(&mut session, &transport_key, &wrapped_handshake);
                    }
                }
                if is_mishare && !rcv_end_sent && eof_reached.load(std::sync::atomic::Ordering::SeqCst) {
                    let stream_id = stream_id_store.load(std::sync::atomic::Ordering::SeqCst);
                    tracing::info!(server_channel_id, stream_id, "Detected EOF in TCP stream! Sending STREAM_RCV_END to phone...");
                    let rcv_end = build_stream_rcv_end(stream_id, 1);
                    let wrapped_end = wrap_packet_bytes(&rcv_end)?;
                    send_encrypted_packet(&mut session, &transport_key, &wrapped_end)?;
                    rcv_end_sent = true;
                    tracing::info!(server_channel_id, stream_id, "Sent STREAM_RCV_END with result_code=1 (SUCCESS) to phone! Waiting for FileSendComplete...");
                    let downloads_dir = resolve_download_dir();
                    let _ = std::fs::create_dir_all(&downloads_dir);
                    let target = crate::services::file_transfer::engine::unique_destination_path(
                        &downloads_dir.join(&saved_filename),
                    );
                    if temp_file_path.exists() {
                        let final_sz = std::fs::metadata(&temp_file_path)
                            .map(|m| m.len() as i64)
                            .unwrap_or(pending_default_size as i64);
                        let _ = std::fs::copy(&temp_file_path, &target);
                        let _ = std::fs::remove_file(&temp_file_path);
                        let tid = shared_meta
                            .lock()
                            .map(|g| g.0.clone())
                            .unwrap_or_else(|_| format!("inbound-ch-{server_channel_id}"));
                        crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
                            &tid,
                            &saved_filename,
                            final_sz,
                            final_sz.max(1),
                            true,
                        );
                        tracing::info!(target = %target.display(), "Copied received file to Downloads folder on STREAM_RCV_END!");
                        crate::host::notify::mishare_received(&saved_filename, None);
                    }
                }
                match receive_encrypted_business_packet(
                    &mut session,
                    &transport_key,
                    Duration::from_millis(50),
                ) {
                    Ok(packet) => {
                        tracing::info!(server_channel_id, packet_len = packet.len(), packet_hex = %hex::encode(&packet), "serve_socket_channel decrypted business packet");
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
                    let _ = send_encrypted_packet(&mut session, &transport_key, &wrapped_handshake);
                }
            } else {
                tracing::info!(server_channel_id, "serve_socket_channel received TlvHandshake response from phone! Handshake complete!");
            }
            continue;
        }
        let request_payload = match unwrap_packet_bytes(&request) {
            Ok(payload) => {
                tracing::info!(server_channel_id, payload_len = payload.len(), payload_hex = %hex::encode(payload), "serve_socket_channel unwrapped payload");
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
                                    };
                                    (name, meta.content_len)
                                });
                            let accepted =
                                crate::services::file_transfer::protocol::prompt_mishare_inbound_confirmation(
                                    &file_name,
                                    expected_len as i64,
                                    "小米设备",
                                );
                            if !accepted {
                                let _ = send_encrypted_packet(
                                    &mut session,
                                    &transport_key,
                                    &wrap_file_stream_state(meta.packet_id, 4, 0xffff),
                                );
                                continue;
                            }
                            let transfer_id = format!("inbound-ch-{server_channel_id}-{}", meta.packet_id);
                            crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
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
                            send_encrypted_packet(
                                &mut session,
                                &transport_key,
                                &wrap_file_stream_state(0, 2, 0xffff),
                            )?;
                            let tid_prog = transfer_id.clone();
                            let fname_prog = file_name.clone();
                            let file_bytes = receive_file_stream_with_progress(
                                &mut session,
                                &transport_key,
                                meta.packet_id,
                                expected_len,
                                |done, total| {
                                    crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
                                        &tid_prog,
                                        &fname_prog,
                                        done as i64,
                                        total as i64,
                                        false,
                                    );
                                },
                            )?;
                            let downloads_dir = resolve_download_dir();
                            let _ = std::fs::create_dir_all(&downloads_dir);
                            let dest_path =
                                crate::services::file_transfer::engine::unique_destination_path(
                                    &downloads_dir.join(&file_name),
                                );
                            std::fs::write(&dest_path, &file_bytes)
                                .context("write received MiShare file to Downloads")?;
                            crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
                                &transfer_id,
                                &file_name,
                                file_bytes.len() as i64,
                                expected_len as i64,
                                true,
                            );
                            tracing::info!(
                                target = %dest_path.display(),
                                bytes = file_bytes.len(),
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
                        let _ = send_encrypted_packet(&mut session, &transport_key, &wrapped_handshake);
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
                let accepted =
                    crate::services::file_transfer::protocol::prompt_mishare_inbound_confirmation(
                        &saved_filename,
                        pending_default_size as i64,
                        "小米设备",
                    );
                if !accepted {
                    let rcv_end = build_stream_rcv_end(stream_id, -1);
                    let wrapped_end = wrap_packet_bytes(&rcv_end)?;
                    let _ = send_encrypted_packet(&mut session, &transport_key, &wrapped_end);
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
                crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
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
                let rcv_begin = build_stream_rcv_begin(stream_id, 3);
                let wrapped_begin = wrap_packet_bytes(&rcv_begin)?;
                send_encrypted_packet(&mut session, &transport_key, &wrapped_begin)?;
                tracing::info!(server_channel_id, stream_id, "Sent STREAM_RCV_BEGIN to phone! Waiting for TCP stream...");
                continue;
            }

            // Extract file metadata if this is a FileSendRequest (either raw or inside TlvExpressFrame::Bytes)
            let is_express_tlv = request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff]);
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
                        let _ = crate::services::file_transfer::protocol::prompt_mishare_inbound_confirmation_with_pump(
                            &saved_filename,
                            pending_default_size as i64,
                            sender_label,
                            || {
                                let _ = session.pump_keepalive();
                            },
                        );
                    }
                } else if proto.tag
                    == crate::services::file_transfer::protocol::MISHARE_TAG_FILE_SEND_COMPLETE
                    && temp_file_path.exists()
                {
                    let final_sz = std::fs::metadata(&temp_file_path)
                        .map(|m| m.len() as i64)
                        .unwrap_or(pending_default_size as i64);
                    let downloads_dir = resolve_download_dir();
                    let _ = std::fs::create_dir_all(&downloads_dir);
                    let target = crate::services::file_transfer::engine::unique_destination_path(
                        &downloads_dir.join(&saved_filename),
                    );
                    let _ = std::fs::copy(&temp_file_path, &target);
                    let _ = std::fs::remove_file(&temp_file_path);
                    let tid = shared_meta
                        .lock()
                        .map(|g| g.0.clone())
                        .unwrap_or_else(|_| format!("inbound-ch-{server_channel_id}"));
                    crate::services::file_transfer::protocol::report_mishare_progress_to_daemon(
                        &tid,
                        &saved_filename,
                        final_sz,
                        final_sz.max(1),
                        true,
                    );
                    tracing::info!(target = %target.display(), "Copied received ExpressDataSocket file to Downloads folder!");
                    crate::host::notify::mishare_received(&saved_filename, None);
                }
            }

            if let Some(raw_resp) =
                crate::services::file_transfer::protocol::try_handle_mishare_control_frame(
                    &raw_proto_slice,
                )
            {
                let resp_payload = if is_express_tlv {
                    wrap_tlv_tag2_frame(&raw_resp)
                } else {
                    raw_resp
                };
                let wrapped_resp = wrap_packet_bytes(&resp_payload)?;
                send_encrypted_packet(&mut session, &transport_key, &wrapped_resp)?;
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
                if crate::services::kv_sync::proto::Packet::decode(request_payload).is_ok() {
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "DistDatabaseService",
                        "xiaomi-peer",
                        request_payload,
                    );
                } else if crate::services::notify_trans::MessageEntity::decode(request_payload)
                    .is_ok()
                {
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
                    plugin_replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "shared_channel",
                        "xiaomi-peer",
                        request_payload,
                    );
                }
                if !plugin_replies.is_empty() {
                    for reply in plugin_replies {
                        if let Ok(wrapped) = wrap_packet_bytes(&reply) {
                            let _ = send_encrypted_packet(&mut session, &transport_key, &wrapped);
                        }
                    }
                    continue;
                }
                tracing::warn!(server_channel_id, "serve_socket_channel ignoring non-RPC payload: {err:#}");
                continue;
            }
        };
        match response {
            ChannelResponse::Bytes(response) => {
                send_encrypted_packet(
                    &mut session,
                    &transport_key,
                    &wrap_packet_bytes(&response)?,
                )?;
            }
            ChannelResponse::File(file) => {
                let metadata =
                    wrap_packet_file_metadata(file.data.len(), &file.mime_type, &file.file_name)?;
                send_encrypted_packet(&mut session, &transport_key, &metadata)?;

                let control = receive_encrypted_business_packet(
                    &mut session,
                    &transport_key,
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
    for fragment in encode_encrypted_fragments(plaintext, key, CHANNEL_FRAGMENT_PLAINTEXT_LEN)? {
        session.send_message(&fragment)?;
    }
    Ok(())
}

pub(crate) fn send_file_after_control(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    file: &PublishedFileItem,
    control: &[u8],
) -> anyhow::Result<()> {
    parse_file_stream_accept(control)?;

    // The bytes following Packet::FromFile are not a raw byte stream. Every
    // block is a type-3 ChannelFrame carrying packet id, absolute offset,
    // block length, and data. RtmChannelListener uses those fields to locate
    // the active ReceivedStreamPacket and writes field 3 to its output stream.
    // Sending PNG bytes directly reaches ClientChannelListener instead, where
    // TlvItem::Deserialize rejects them and the receive task stays at 0 bytes.
    for (block_index, chunk) in file.data.chunks(CHANNEL_FILE_DATA_CHUNK_LEN).enumerate() {
        let offset = block_index
            .checked_mul(CHANNEL_FILE_DATA_CHUNK_LEN)
            .context("Xiaomi file stream offset overflow")?;
        let frame = wrap_file_stream_data(0, offset, chunk)?;
        send_encrypted_packet(session, transport_key, &frame)?;
        session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT)?;
    }

    // A complete byte count does not finish ReceivedStreamPacket by itself.
    // ChannelFrame type 2/state 3 removes the receive task and commits its
    // output file; without it HyperOS eventually cancels and flushes only the
    // prefix that happened to arrive before the provider timeout.
    let completed = wrap_file_stream_state(0, 3, 0xffff);
    send_encrypted_packet(session, transport_key, &completed)?;
    session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT)?;

    // The receiver mirrors the terminal state after it has flushed and
    // committed the file. Consume that result here so it cannot be mistaken
    // for the next universal-clipboard protobuf request.
    let result =
        receive_encrypted_business_packet(session, transport_key, CHANNEL_FILE_BLOCK_TIMEOUT)?;
    parse_file_stream_success(&result)?;
    Ok(())
}

