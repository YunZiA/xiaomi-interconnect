//! 通用 Channel SDK 服务端协商、加密 Socket 及可靠发送循环。

use super::*;

/// 已认证逻辑会话显式通告物理数据端点。租约由 KCP 监听器及连接持有。
fn bind_channel_kcp_listener() -> anyhow::Result<XiaomiKcpListener> {
    XiaomiKcpListener::bind_channel().context("bind Xiaomi Channel socket")
}

/// 代理通道多分片重组缓冲；仅在单条 `ChannelRpcServer` 生命周期内使用。
struct ProxyFragmentAssembler {
    count: usize,
    fragments: Vec<Option<Vec<u8>>>,
    total_len: usize,
}

impl ProxyFragmentAssembler {
    fn feed(
        slot: &mut Option<Self>,
        index: usize,
        count: usize,
        chunk: Vec<u8>,
    ) -> Option<Vec<u8>> {
        if count == 0 || count > MAX_CHANNEL_FRAGMENT_COUNT || index >= count {
            *slot = None;
            return None;
        }
        if count == 1 {
            *slot = None;
            return Some(chunk);
        }
        let reset = slot.as_ref().is_none_or(|state| state.count != count);
        if reset {
            *slot = Some(Self {
                count,
                fragments: vec![None; count],
                total_len: 0,
            });
        }
        let state = slot.as_mut().expect("分片缓冲已初始化");
        if state.fragments[index].is_none() {
            let next_len = state.total_len.checked_add(chunk.len())?;
            if next_len > MAX_CHANNEL_BUSINESS_PACKET_LEN + 26 {
                *slot = None;
                return None;
            }
            state.total_len = next_len;
            state.fragments[index] = Some(chunk);
        }
        if state.fragments.iter().all(Option::is_some) {
            let done = slot.take().expect("分片缓冲存在");
            let mut out = Vec::with_capacity(done.total_len);
            for frag in done.fragments {
                out.extend_from_slice(&frag.expect("全部分片已就绪"));
            }
            Some(out)
        } else {
            None
        }
    }
}

/// Channel SDK 服务端协商状态。已认证逻辑连接协商端口和密钥，业务 RPC 通过代理通道或独立 KCP 连接传输。
pub struct ChannelRpcServer {
    pub(crate) client_channel_id: u32,
    pub(crate) server_channel_id: u32,
    pub(crate) socket_port: u16,
    pub(crate) transport_key: [u8; 32],
    pub(crate) response_user_security_key: [u8; 32],
    pub(crate) proxy_secret_key: Option<[u8; 32]>,
    pub(crate) listener: Option<XiaomiKcpListener>,
    proxy_assembler: std::sync::Mutex<Option<ProxyFragmentAssembler>>,
}

pub struct ChannelSocketEndpoint {
    pub address: SocketAddr,
    pub channel_id: u32,
}

impl ChannelRpcServer {
    pub fn from_connection_private_data(bytes: &[u8]) -> anyhow::Result<Self> {
        let user_info = ChannelUserInfo::decode(bytes)
            .context("decode Xiaomi Channel UserInfo private data")?;
        Self::from_user_info(user_info)
    }

    /// 专用路由允许首包仅携带业务数据。识别出通道请求后，参数和监听失败必须交给调用方处理。
    pub(crate) fn from_optional_private_data(bytes: &[u8]) -> anyhow::Result<Option<Self>> {
        let Ok(info) = ChannelUserInfo::decode(bytes) else { return Ok(None) };
        if info.peer_port_request.is_empty() && info.proxy_channel_request.is_empty() {
            return Ok(None);
        }
        Self::from_user_info(info).map(Some)
    }

    /// 纯校验可选 `Request.private_data`（不绑定临时 Socket）：
    /// - 空载荷或合法 UTF-8 JSON 对象（如 `NfcShareClientInfo`）放行进入延迟协商；
    /// - `ChannelUserInfo` 若携带端口/代理请求则严格校验字段长度与服务类型限制（仅 `Rpc` 允许代理）；
    /// - 损坏字节或仅含未知 tag 的噪声数据直接拒绝。
    pub(crate) fn validate_optional_private_data(
        bytes: &[u8],
        allow_proxy: bool,
    ) -> anyhow::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if std::str::from_utf8(bytes).ok().map(str::trim).is_some_and(|text| {
            text.starts_with('{')
                && text.ends_with('}')
                && serde_json::from_str::<serde_json::Value>(text).is_ok()
        }) {
            return Ok(());
        }
        let info = ChannelUserInfo::decode(bytes)
            .context("decode Xiaomi Channel UserInfo private data")?;
        if !info.peer_port_request.is_empty() {
            let request = RequestOfPeerPort::decode(info.peer_port_request.as_slice())
                .context("decode Xiaomi Channel peer-port request")?;
            anyhow::ensure!(
                request.client_channel_id != 0
                    && request.trans_key.len() == 32
                    && (request.user_security_key.is_empty()
                        || request.user_security_key.len() == 32),
                "Xiaomi Channel peer-port request parameters are invalid"
            );
            return Ok(());
        }
        if !info.proxy_channel_request.is_empty() {
            anyhow::ensure!(allow_proxy, "非 RPC 服务不支持代理数据通道");
            let request =
                RequestOfCreateProxyChannel::decode(info.proxy_channel_request.as_slice())
                    .context("decode Xiaomi Channel proxy-channel request")?;
            anyhow::ensure!(
                request.client_channel_id != 0 && request.user_security_key.len() == 32,
                "Xiaomi Channel proxy-channel request parameters are invalid"
            );
            return Ok(());
        }
        anyhow::ensure!(
            info != ChannelUserInfo::default(),
            "Xiaomi Channel private_data contains unknown or malformed bytes"
        );
        Ok(())
    }

    fn from_user_info(user_info: ChannelUserInfo) -> anyhow::Result<Self> {
        if !user_info.peer_port_request.is_empty() {
            let request = RequestOfPeerPort::decode(user_info.peer_port_request.as_slice())
                .context("decode Xiaomi Channel peer-port request")?;
            return Self::from_peer_port_request(request);
        }
        if !user_info.proxy_channel_request.is_empty() {
            let request =
                RequestOfCreateProxyChannel::decode(user_info.proxy_channel_request.as_slice())
                    .context("decode Xiaomi Channel proxy-channel request")?;
            return Self::from_proxy_channel_request(request);
        }
        bail!("Xiaomi Channel UserInfo has neither peer-port nor proxy-channel request");
    }

    pub(crate) fn from_peer_port_request(request: RequestOfPeerPort) -> anyhow::Result<Self> {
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
            .context("read Xiaomi Channel socket port")?
            .port();
        // SocketPacket 双向使用客户端 transKey；ResponseOfPeerPort 的字段 7 为服务端用户密钥，不是 SocketPacket AES 密钥。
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
            proxy_assembler: std::sync::Mutex::new(None),
        })
    }

    fn from_proxy_channel_request(request: RequestOfCreateProxyChannel) -> anyhow::Result<Self> {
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
        let proxy_key =
            derive_proxy_channel_secret_key(&client_random, &response_user_security_key);
        Ok(Self {
            client_channel_id: request.client_channel_id,
            server_channel_id,
            socket_port: 0,
            transport_key: proxy_key,
            response_user_security_key,
            proxy_secret_key: Some(proxy_key),
            listener: None,
            proxy_assembler: std::sync::Mutex::new(None),
        })
    }

    /// 从已认证逻辑载荷解析普通端口请求（2）或代理通道请求（5）。
    pub fn from_channel_protocol_request(plaintext: &[u8]) -> anyhow::Result<Option<Self>> {
        let Ok(proto) = decode_channel_protocol(plaintext) else {
            return Ok(None);
        };
        match proto.protocol_type {
            CHANNEL_PROTOCOL_REQUEST_PEER_PORT => {
                let req = RequestOfPeerPort::decode(proto.payload)
                    .context("decode Xiaomi Channel peer-port request")?;
                Ok(Some(Self::from_peer_port_request(req)?))
            }
            CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL => {
                let req = RequestOfCreateProxyChannel::decode(proto.payload)
                    .context("decode Xiaomi Channel proxy-channel request")?;
                Ok(Some(Self::from_proxy_channel_request(req)?))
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

    /// 判断重复到达的代理协商请求是否与当前已建立的代理通道一致。
    pub fn matches_proxy_request(&self, other: &Self) -> bool {
        self.proxy_secret_key.is_some()
            && other.proxy_secret_key.is_some()
            && self.client_channel_id == other.client_channel_id
    }

    /// 解码已认证逻辑路由上的代理外部数据帧，校验目标通道号并支持加密/明文多分片重组。
    pub fn decode_external_data(&self, plaintext: &[u8]) -> Option<Vec<u8>> {
        let proto = decode_channel_protocol(plaintext).ok()?;
        if proto.protocol_type != CHANNEL_PROTOCOL_EXTERNAL_DATA || proto.payload.len() <= 4 {
            return None;
        }
        let target_id = u32::from_be_bytes(proto.payload[..4].try_into().ok()?);
        if target_id != 0
            && target_id != self.server_channel_id
            && target_id != self.client_channel_id
        {
            return None;
        }
        let body = &proto.payload[4..];
        let key = self
            .proxy_secret_key
            .as_ref()
            .unwrap_or(&self.transport_key);
        if let Ok(decoded) = decode_encrypted_fragment(body, key) {
            let assembled = if decoded.count == 1 {
                decoded.plaintext
            } else {
                let mut guard = self
                    .proxy_assembler
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                ProxyFragmentAssembler::feed(
                    &mut guard,
                    decoded.index,
                    decoded.count,
                    decoded.plaintext,
                )?
            };
            if let Ok(inner) = unwrap_packet_bytes(&assembled) {
                return Some(inner.to_vec());
            }
            return Some(assembled);
        }
        if body.len() >= CHANNEL_PACKET_HEADER_LEN {
            let flags = u16::from_le_bytes([body[0], body[1]]);
            let header_len = usize::from((flags >> 8) & 0x0f);
            let total_len = usize::from(u16::from_be_bytes([body[2], body[3]]));
            let frag_index = usize::from(u16::from_be_bytes([body[4], body[5]]));
            let frag_count = usize::from(u16::from_be_bytes([body[6], body[7]]));
            if header_len == CHANNEL_PACKET_HEADER_LEN && total_len == body.len() && frag_count >= 1 {
                let chunk = body[CHANNEL_PACKET_HEADER_LEN..].to_vec();
                let assembled = if frag_count == 1 {
                    chunk
                } else {
                    let mut guard = self
                        .proxy_assembler
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    ProxyFragmentAssembler::feed(&mut guard, frag_index, frag_count, chunk)?
                };
                if let Ok(inner) = unwrap_packet_bytes(&assembled) {
                    return Some(inner.to_vec());
                }
                return Some(assembled);
            }
        }
        decode_proxy_channel_business_packet(body, key)
    }

    /// 将业务应答封装为发往对应客户端通道 ID 的外部数据帧。
    pub fn encode_external_data_packets(
        &self,
        business_payload: &[u8],
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let key = self
            .proxy_secret_key
            .as_ref()
            .unwrap_or(&self.transport_key);
        encode_proxy_channel_business_packets(self.client_channel_id, key, business_payload)
    }

    /// 构造端口协商应答（3）或代理通道协商应答（6）。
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
            "Building ChannelProtocol ResponseOfPeerPort"
        );
        encode_channel_protocol(
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
            0,
            &response.encode_to_vec(),
        )
    }

    /// 取得一次性 Socket 协商任务；调用方发送协商应答后方可启动任务。
    pub fn take_socket_job(&mut self) -> Option<ChannelSocketJob> {
        if self.proxy_secret_key.is_some() {
            return None;
        }
        self.listener.take().map(|listener| ChannelSocketJob {
            listener,
            server_channel_id: self.server_channel_id,
            transport_key: self.transport_key,
        })
    }

    /// 返回实际线程句柄以便引擎追踪任务生命周期。
    pub fn start_socket_worker(
        &mut self,
        worker: ChannelSocketWorker,
    ) -> anyhow::Result<Option<thread::JoinHandle<()>>> {
        let Some(job) = self.take_socket_job() else {
            return Ok(None);
        };
        let server_channel_id = self.server_channel_id;
        let handle = thread::Builder::new()
            .name("xiaomi-channel-rpc".into())
            .spawn(move || match worker(job) {
                Ok(()) => tracing::info!(server_channel_id, "RPC socket completed"),
                Err(error) => tracing::error!(server_channel_id, "RPC socket error: {error:#}"),
            })
            .context("start Xiaomi socket worker")?;
        Ok(Some(handle))
    }
}

/// 已绑定的 Socket 任务，只能消费一次。accept 完成数据通道协商，不代替逻辑路由身份认证。
pub type ChannelSocketWorker =
    std::sync::Arc<dyn Fn(ChannelSocketJob) -> anyhow::Result<()> + Send + Sync>;

pub struct ChannelSocketJob {
    listener: XiaomiKcpListener,
    server_channel_id: u32,
    transport_key: [u8; 32],
}

pub struct ChannelSocketConnection {
    pub session: XiaomiKcpSession,
    pub server_channel_id: u32,
    pub transport_key: [u8; 32],
    /// 协商后的加密分片最大明文长度（`min(peer_mtu, 0xff00) - 36`），默认 `CHANNEL_FRAGMENT_PLAINTEXT_LEN`。
    pub max_fragment_plaintext_len: usize,
}

impl ChannelSocketJob {
    pub fn accept(self) -> anyhow::Result<ChannelSocketConnection> {
        let mut session = self.listener.accept(NEGOTIATION_TIMEOUT)?;
        let request = session.receive_message(NEGOTIATION_TIMEOUT)?;
        let negotiated = parse_negotiation_request_info(&request, self.server_channel_id)?;
        if negotiated.version >= 1 {
            session.send_message(&build_negotiation_response(self.server_channel_id))?;
        } else {
            // 对齐原生 ServerChannelListener::OnDataReceived：旧版客户端（version < 1）回显原请求帧。
            session.send_message(&request)?;
        }
        Ok(ChannelSocketConnection {
            session,
            server_channel_id: self.server_channel_id,
            transport_key: self.transport_key,
            max_fragment_plaintext_len: negotiated.max_fragment_plaintext_len(),
        })
    }

    /// 数据通道只接收与已认证物理连接地址一致的对端，等待由运行代次和逻辑路由共同取消。
    pub(crate) fn accept_until(
        self,
        expected_peer_ip: IpAddr,
        stop: &crate::driver_api::StopToken,
        alive: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<ChannelSocketConnection> {
        self.accept_with_liveness(Some(expected_peer_ip), stop, alive)
    }

    /// 已认证逻辑通道可限定对端地址，并在逻辑通道或运行代次失效时取消。
    /// 不指定地址不等价于认证；旧通道的业务准入仍由上游负责。
    pub fn accept_with_liveness(
        mut self,
        expected_peer_ip: Option<IpAddr>,
        stop: &crate::driver_api::StopToken,
        alive: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<ChannelSocketConnection> {
        let deadline = std::time::Instant::now() + NEGOTIATION_TIMEOUT;
        let mut session = loop {
            super::check_negotiation_running(stop, alive)?;
            anyhow::ensure!(std::time::Instant::now() < deadline, "RPC 数据通道接收超时");
            match self.listener.accept_next(Duration::from_millis(50)) {
                Ok(session) if expected_peer_ip.is_none() || Some(session.peer_addr()?.ip()) == expected_peer_ip => break session,
                Ok(_) => continue,
                Err(error) if error.downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut) => continue,
                Err(error) => return Err(error),
            }
        };
        let request = super::receive_negotiation_until(&mut session, deadline, stop, alive)?;
        let negotiated = parse_negotiation_request_info(&request, self.server_channel_id)?;
        super::check_negotiation_running(stop, alive)?;
        if negotiated.version >= 1 {
            session.send_message(&build_negotiation_response(self.server_channel_id))?;
        } else {
            session.send_message(&request)?;
        }
        Ok(ChannelSocketConnection {
            session,
            server_channel_id: self.server_channel_id,
            transport_key: self.transport_key,
            max_fragment_plaintext_len: negotiated.max_fragment_plaintext_len(),
        })
    }
}

pub fn is_kcp_timeout(err: &anyhow::Error) -> bool {
    err.to_string()
        .contains("timed out waiting for a Xiaomi KCP message")
}

/// 运行通用 RPC 接收与主动发送循环，业务决定如何分派请求和轮询时序。
pub fn serve_rpc_socket(
    connection: ChannelSocketConnection,
    handler: impl SocketRpcHandler,
) -> anyhow::Result<()> {
    serve_rpc_socket_while(connection, handler, || true)
}

/// 路由失效时终止业务读取、应答和流发送。
pub fn serve_rpc_socket_while(
    mut connection: ChannelSocketConnection,
    mut handler: impl SocketRpcHandler,
    mut alive: impl FnMut() -> bool,
) -> anyhow::Result<()> {
    let cipher = new_channel_cipher(&connection.transport_key);
    let max_fragment_plaintext_len = connection.max_fragment_plaintext_len;
    loop {
        if !alive() { return Ok(()); }
        let deadline = std::time::Instant::now() + BUSINESS_PACKET_TIMEOUT;
        let request = loop {
            if !alive() { return Ok(()); }
            if std::time::Instant::now() >= deadline {
                bail!("timed out waiting for business packet");
            }
            let Some(poll) = handler.poll() else {
                return Ok(());
            };
            // 主动消息原先采用尽力发送；应答及文件流出错则关闭本次任务。
            for outbound in poll.outbound {
                if !alive() { return Ok(()); }
                if let Ok(wrapped) = wrap_packet_bytes(&outbound) {
                    let _ = send_encrypted_packet_with_cipher_and_mtu(
                        &mut connection.session,
                        &cipher,
                        &wrapped,
                        max_fragment_plaintext_len,
                    );
                }
            }
            for delivery in poll.deliveries {
                if !alive() { return Ok(()); }
                delivery.submit_with(|bytes| {
                    send_encrypted_packet_with_cipher_and_mtu(
                        &mut connection.session,
                        &cipher,
                        &wrap_packet_bytes(bytes)?,
                        max_fragment_plaintext_len,
                    )
                })?;
            }
            match receive_encrypted_business_packet_with_cipher_while(
                &mut connection.session,
                &cipher,
                None,
                poll.receive_timeout,
                &mut alive,
            ) {
                Ok(packet) => break packet,
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            }
        };
        if !alive() { return Ok(()); }
        let payload = match unwrap_packet_bytes(&request) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(
                    server_channel_id = connection.server_channel_id,
                    "RPC packet ignored: {error:#}"
                );
                continue;
            }
        };
        let responses = match handler.handle_request(payload) {
            Ok(responses) => responses,
            Err(error) => {
                tracing::warn!(
                    server_channel_id = connection.server_channel_id,
                    "RPC request ignored: {error:#}"
                );
                continue;
            }
        };
        for response in responses {
            if !alive() { return Ok(()); }
            match response {
                ChannelResponse::Bytes(bytes) => send_encrypted_packet_with_cipher_and_mtu(
                    &mut connection.session,
                    &cipher,
                    &wrap_packet_bytes(&bytes)?,
                    max_fragment_plaintext_len,
                )?,
                ChannelResponse::File(file) => {
                    let byte_len = file.byte_len();
                    let metadata = wrap_packet_file_metadata(
                        byte_len,
                        &file.mime_type,
                        &file.file_name,
                    )?;
                    send_encrypted_packet_with_cipher_and_mtu(
                        &mut connection.session,
                        &cipher,
                        &metadata,
                        max_fragment_plaintext_len,
                    )?;
                    let control = receive_encrypted_business_packet_with_cipher_while(
                        &mut connection.session,
                        &cipher,
                        None,
                        BUSINESS_PACKET_TIMEOUT,
                        &mut alive,
                    )?;
                    let mut reader = file.open_reader().context("打开剪贴板出站文件流")?;
                    EncryptedChannelStream::new(&mut connection.session, connection.transport_key)
                        .with_max_fragment_plaintext_len(max_fragment_plaintext_len)
                        .send_from_reader(
                            &mut reader,
                            byte_len,
                            &control,
                            CHANNEL_FILE_BLOCK_TIMEOUT,
                            |_, _| alive(),
                        )?;
                }
            }
        }
    }
}

pub fn send_encrypted_packet(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    plaintext: &[u8],
) -> anyhow::Result<()> {
    let cipher = new_channel_cipher(key);
    send_encrypted_packet_with_cipher(session, &cipher, plaintext)
}

pub fn send_file_after_control(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    file: &ChannelStreamPayload,
    control: &[u8],
) -> anyhow::Result<()> {
    let mut reader = file.open_reader().context("打开出站数据流")?;
    EncryptedChannelStream::new(session, *transport_key).send_from_reader(
        &mut reader,
        file.byte_len(),
        control,
        CHANNEL_FILE_BLOCK_TIMEOUT,
        |_, _| true,
    )?;
    Ok(())
}
