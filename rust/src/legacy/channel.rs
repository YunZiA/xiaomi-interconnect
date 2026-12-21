//! # EXPERIMENTAL: NetBus Channel Transport
//!
//! **WARNING:** The SignalingHeader/TransHeader framing, NetBus `data_type`
//! constants, and the message send/receive path are NOT confirmed against
//! real Xiaomi NetBus wire captures.  This module is a working prototype
//! for local testing; do not use for production device communication.
//!
//! ## What IS confirmed
//!
//! * `send_raw_frame` / `receive_raw_frame` — used by the handshake chain
//!   (KeyAgree → Auth → AccountPair) in integration tests.
//! * `run_same_account_client_handshake` / `run_same_account_server_handshake` —
//!   drive the confirmed handshake chain over raw frames.
//!
//! ## What is NOT confirmed
//!
//! * `send_message` / `receive_message` — use an unconfirmed
//!   `[base_len][base][extend]` envelope; real Xiaomi devices use a
//!   `[payload_module: u8][body]` format instead.
//! * `set_encrypt_key` — takes an AccountPair session key and creates an
//!   `AdvertisingEncryptor`, but AccountPair key ≠ adv_key.
//! * `data_type` constants (1, 5, 3, 7) — working hypotheses from protocol
//!   analysis, not confirmed against the real NetBus dispatcher.
//!
//! ## Handshake chain (confirmed)
//!
//! 1. mDNS 发现 → TCP connect（TCP 前导仍需运行时确认）
//! 2. 首次连接：AccountPairType4
//! 3. 已信任连接：AuthType4 → AccountPairType4
//! 4. 最后一个 AccountPair 的会话密钥保护后续 SyncFrame
//! 5. SyncFrame/ReplySyncFrame 分发独立的 MessageCenter `adv_key`

use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::continuity::{
    auth::{
        chain::{
            SameAccountClientHandshake, SameAccountClientPhase, SameAccountServerHandshake,
            SameAccountServerPhase,
        },
        trusted_auth::TrustedPeerCredential,
    },
    identity::cert_enrol::DeviceIdentity,
    wire::adv_crypto::{
        self as wire, AdvertisingEncryptor, Fragmenter, MessageData, ReceivePipeline,
        SignalingHeader, TransHeader, ENCRYPT_OVERHEAD, SIGNALING_HEADER_LEN, TRANS_HEADER_LEN,
    },
};

/// 握手 / 应用消息类型 (对应 TransHeader.data_type)
///
/// These values are working hypotheses from protocol analysis —
/// NOT confirmed against real Xiaomi NetBus dispatcher.
pub mod data_type {
    pub const HANDSHAKE: u8 = 1;
    pub const DATA: u8 = 5;
    pub const SYNC: u8 = 3;
    pub const HEARTBEAT: u8 = 7;
}

/// NetBus TCP 连接
///
/// 处理一个 TCP 连接: 读取 SignalingHeader 帧 → 重组 → 解密 → 分发。
pub struct NetBusConnection {
    stream: TcpStream,
    peer_addr: SocketAddr,
    peer_device_id: Option<String>,
    peer_device_name: Option<String>,

    /// 接收管道 (重组 + 解密)
    receive_pipeline: Option<ReceivePipeline>,

    /// 发送分片器
    fragmenter: Fragmenter,

    /// 发送加密器 (握手完成后设置)
    encryptor: Option<AdvertisingEncryptor>,
}

impl NetBusConnection {
    /// 从已建立的 TCP 连接创建
    pub fn new(stream: TcpStream, peer_addr: SocketAddr) -> Self {
        Self {
            stream,
            peer_addr,
            peer_device_id: None,
            peer_device_name: None,
            receive_pipeline: None,
            fragmenter: Fragmenter::new(),
            encryptor: None,
        }
    }

    /// 作为 Client 连接到远程
    pub async fn connect(addr: SocketAddr) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(addr).await?;
        let peer_addr = stream.peer_addr()?;
        tracing::info!("NetBus: connected to {}", peer_addr);
        Ok(Self::new(stream, peer_addr))
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }
    pub fn peer_device_id(&self) -> Option<&str> {
        self.peer_device_id.as_deref()
    }
    pub fn peer_device_name(&self) -> Option<&str> {
        self.peer_device_name.as_deref()
    }

    /// WARNING: This sets an `AdvertisingEncryptor` using a key that may
    /// NOT be an adv_key (AccountPair session key ≠ MessageCenter adv_key).
    /// Only for test fixtures.  Do not use for production.
    pub fn set_encrypt_key(&mut self, key: &[u8; 32]) {
        self.encryptor = Some(AdvertisingEncryptor::new(key, 1));
        self.receive_pipeline = Some(ReceivePipeline::new(AdvertisingEncryptor::new(key, 1)));
    }

    /// EXPERIMENTAL: Uses unconfirmed `[base_len][base][extend]` envelope.
    /// Do not use for production.  Real Xiaomi devices use `[module][body]`.
    ///
    /// 自动完成: MessageData → 加密 → TransHeader → 分片 → TCP 发送
    pub async fn send_message(&mut self, data_type: u8, msg: &MessageData) -> anyhow::Result<()> {
        let enc = self
            .encryptor
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("encryptor not set (handshake not complete)"))?;

        let frames = wire::build_send_frames(&mut self.fragmenter, enc, data_type, msg)?;

        for frame in &frames {
            self.stream.write_all(frame).await?;
        }
        self.stream.flush().await?;
        Ok(())
    }

    // ============================================================
    // CONFIRMED: Raw frame send/receive used by handshake chain
    // ============================================================

    /// 发送原始帧 (用于握手阶段, 不加密)
    ///
    /// Used only by handshake test fixtures; real NetBus transport will
    /// use a different framing layer.  data 为 TransHeader + payload 的完整字节
    pub async fn send_raw_frame(&mut self, data_type: u8, payload: &[u8]) -> anyhow::Result<()> {
        // 构建 TransHeader + payload
        let mut inner = Vec::with_capacity(TRANS_HEADER_LEN + payload.len());
        let th = TransHeader::new(data_type, payload.len() as u16);
        inner.extend_from_slice(&th.to_bytes());
        inner.extend_from_slice(payload);

        // 不加密, 直接分片发送
        let frames = self.fragmenter.fragment(&inner, wire::FRAGMENT_MAX);
        for frame in &frames {
            self.stream.write_all(frame).await?;
        }
        self.stream.flush().await?;
        Ok(())
    }

    /// 读取一帧 (SignalingHeader + payload)
    async fn read_signaling_frame(&mut self) -> anyhow::Result<Vec<u8>> {
        // 先读 16 字节头
        let mut header = [0u8; SIGNALING_HEADER_LEN];
        self.stream.read_exact(&mut header).await?;

        let sig = SignalingHeader::parse_header(&header)
            .ok_or_else(|| anyhow::anyhow!("bad signaling header: {:02x?}", &header[..4]))?;

        let total_len = SIGNALING_HEADER_LEN + sig.payload_len as usize;
        let mut frame = Vec::with_capacity(total_len);
        frame.extend_from_slice(&header);

        if sig.payload_len > 0 {
            let mut payload = vec![0u8; sig.payload_len as usize];
            self.stream.read_exact(&mut payload).await?;
            frame.extend_from_slice(&payload);
        }

        Ok(frame)
    }

    /// EXPERIMENTAL: Uses unconfirmed `[base_len][base][extend]` envelope.
    /// See `send_message` warning.  Do not use for production.
    ///
    /// 返回 `Ok(Some((data_type, MessageData)))` 当收到完整的应用层消息
    /// 返回 `Ok(None)` 当收到分片但未重组完成
    /// 返回 `Err(...)` 当协议错误
    pub async fn receive_message(&mut self) -> anyhow::Result<Option<(u8, MessageData)>> {
        loop {
            let frame = self.read_signaling_frame().await?;
            let sig = SignalingHeader::parse(&frame).unwrap();

            // 单帧消息: 直接处理
            if sig.total_fragments == 1 && sig.fragment_index == 1 {
                let wire_data =
                    &frame[SIGNALING_HEADER_LEN..SIGNALING_HEADER_LEN + sig.payload_len as usize];

                // 尝试用加密器解密
                if wire_data.len() > ENCRYPT_OVERHEAD {
                    if let Some(ref enc) = self.encryptor {
                        if let Some(plaintext) = enc.decrypt(wire_data) {
                            let inner = &plaintext[ENCRYPT_OVERHEAD..];
                            if let Some(th) = TransHeader::parse(inner) {
                                let payload = &inner[TRANS_HEADER_LEN
                                    ..TRANS_HEADER_LEN + th.payload_len() as usize];
                                if payload.len() >= 2 {
                                    let base_len =
                                        u16::from_le_bytes([payload[0], payload[1]]) as usize;
                                    if payload.len() >= 2 + base_len {
                                        let base = &payload[2..2 + base_len];
                                        let extend = &payload[2 + base_len..];
                                        if let Ok(msg) =
                                            MessageData::from_message_bytes(base, extend)
                                        {
                                            return Ok(Some((th.data_type, msg)));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // 未加密或解密失败 → 作为原始 TransHeader 帧处理
                if let Some(th) = TransHeader::parse(wire_data) {
                    let payload =
                        &wire_data[TRANS_HEADER_LEN..TRANS_HEADER_LEN + th.payload_len() as usize];
                    anyhow::bail!(
                        "received an unauthenticated raw NetBus frame on the established data path (type={}, payload_len={})",
                        th.data_type,
                        payload.len()
                    );
                }

                tracing::warn!(
                    "NetBus: unparseable frame, skipping {} bytes",
                    wire_data.len()
                );
                continue;
            }

            // 多帧: 用 pipeline 重组
            let result = {
                let pipeline = self
                    .receive_pipeline
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("receive pipeline not set"))?;
                pipeline.feed(&frame)?
            };

            if let Some(result) = result {
                return Ok(Some(result));
            }
        }
    }

    /// 接收原始帧 (不经过解密管道, 用于握手阶段)
    pub async fn receive_raw_frame(&mut self) -> anyhow::Result<(u8, Vec<u8>)> {
        use crate::continuity::wire::adv_crypto::Reassembler;

        let mut reassembler = Reassembler::new();
        loop {
            let frame = self.read_signaling_frame().await?;
            let sig = SignalingHeader::parse(&frame).unwrap();

            // 单帧
            if sig.total_fragments == 1 {
                let payload = frame
                    [SIGNALING_HEADER_LEN..SIGNALING_HEADER_LEN + sig.payload_len as usize]
                    .to_vec();
                if let Some(th) = TransHeader::parse(&payload) {
                    let inner_payload = payload
                        [TRANS_HEADER_LEN..TRANS_HEADER_LEN + th.payload_len() as usize]
                        .to_vec();
                    return Ok((th.data_type, inner_payload));
                }
                return Ok((0, payload));
            }

            // 多帧重组
            if let Some(data) = reassembler.feed(&frame)? {
                if let Some(th) = TransHeader::parse(&data) {
                    let payload = data
                        [TRANS_HEADER_LEN..TRANS_HEADER_LEN + th.payload_len() as usize]
                        .to_vec();
                    return Ok((th.data_type, payload));
                }
                return Ok((0, data));
            }
        }
    }
}

// ── NetBus 服务端 ──

/// NetBus TCP 服务端 — 监听来自 Xiaomi 设备的连接
pub struct NetBusServer {
    listener: TcpListener,
}

impl NetBusServer {
    pub async fn bind(port: u16) -> anyhow::Result<Self> {
        let addr = format!("0.0.0.0:{}", port);
        let listener = TcpListener::bind(&addr).await?;
        tracing::info!("NetBus server listening on {}", addr);
        Ok(Self { listener })
    }

    pub async fn accept(&mut self) -> anyhow::Result<NetBusConnection> {
        let (stream, peer_addr) = self.listener.accept().await?;
        tracing::info!("NetBus: accepted connection from {}", peer_addr);
        Ok(NetBusConnection::new(stream, peer_addr))
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }
}

// ── Certificate-authenticated same-account handshake chain ──

impl NetBusConnection {
    /// Run the client side of the confirmed Auth4 → AccountPair4 chain over an
    /// already-established NetBus stream.
    ///
    /// This does not guess or send the still-unconfirmed TCP connection preface
    /// and does not install the returned session key as MessageCenter's
    /// independent `adv_key`.
    pub async fn run_same_account_client_handshake(
        &mut self,
        handshake: &mut SameAccountClientHandshake,
    ) -> anyhow::Result<()> {
        let first = handshake.start()?;
        self.send_raw_frame(data_type::HANDSHAKE, &first).await?;

        while handshake.phase() != SameAccountClientPhase::Complete {
            let (received_type, payload) = self.receive_raw_frame().await?;
            if received_type != data_type::HANDSHAKE {
                anyhow::bail!("unexpected NetBus data type during Xiaomi client handshake");
            }
            if let Some(next) = handshake.handle_server_payload(&payload)? {
                self.send_raw_frame(data_type::HANDSHAKE, &next).await?;
            }
        }
        let peer = handshake
            .peer()
            .ok_or_else(|| anyhow::anyhow!("Xiaomi client handshake completed without a peer"))?;
        self.peer_device_id = Some(peer.subject.did.clone());
        Ok(())
    }

    /// Run the reactive server side of the confirmed same-account chain over
    /// an already-established NetBus stream.
    pub async fn run_same_account_server_handshake(
        &mut self,
        handshake: &mut SameAccountHandshakeHandler,
    ) -> anyhow::Result<()> {
        while handshake.phase() != SameAccountServerPhase::Complete {
            let (received_type, payload) = self.receive_raw_frame().await?;
            let response = handshake.handle_frame(received_type, &payload)?;
            if let Some(response) = response {
                self.send_raw_frame(data_type::HANDSHAKE, &response).await?;
            }
        }
        let peer = handshake
            .peer()
            .ok_or_else(|| anyhow::anyhow!("Xiaomi server handshake completed without a peer"))?;
        self.peer_device_id = Some(peer.subject.did.clone());
        Ok(())
    }
}

/// Fail-closed inbound handler for Xiaomi's complete same-account handshake
/// chain. It accepts first-contact AccountPair directly, or Auth followed by a
/// final AccountPair when an expected trusted credential is supplied.
pub struct SameAccountHandshakeHandler {
    server: SameAccountServerHandshake,
    rejected: bool,
}

impl SameAccountHandshakeHandler {
    pub fn new(identity: DeviceIdentity, private_data: Vec<u8>) -> anyhow::Result<Self> {
        Self::with_trusted_peer(identity, private_data, None)
    }

    pub fn with_trusted_peer(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        trusted_peer: Option<TrustedPeerCredential>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            server: SameAccountServerHandshake::new(identity, private_data, trusted_peer)?,
            rejected: false,
        })
    }

    pub fn phase(&self) -> SameAccountServerPhase {
        if self.rejected {
            SameAccountServerPhase::Failed
        } else {
            self.server.phase()
        }
    }

    /// Process one authenticated-handshake transport payload and return the
    /// exact Xiaomi response to wrap in the confirmed NetBus transport frame.
    pub fn handle_frame(
        &mut self,
        received_type: u8,
        payload: &[u8],
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if self.rejected || self.server.phase() == SameAccountServerPhase::Failed {
            anyhow::bail!("Xiaomi same-account handler is in a failed state");
        }
        if received_type != data_type::HANDSHAKE {
            self.rejected = true;
            anyhow::bail!("unexpected NetBus data type during Xiaomi handshake");
        }

        match self.server.handle_client_payload(payload) {
            Ok(response) => Ok(Some(response)),
            Err(error) => {
                self.rejected = true;
                Err(error)
            }
        }
    }

    /// The final AccountPair session key. This is not MessageCenter's
    /// independently exchanged advertising key.
    pub fn session_key(&self) -> Option<&[u8; 32]> {
        (!self.rejected)
            .then_some(self.server.session_key())
            .flatten()
    }

    pub fn peer(&self) -> Option<&crate::continuity::identity::x509::VerifiedXiaomiPeer> {
        (!self.rejected).then_some(self.server.peer()).flatten()
    }

    pub fn trusted_peer(&self) -> Option<TrustedPeerCredential> {
        (!self.rejected)
            .then(|| self.server.trusted_peer())
            .flatten()
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (!self.rejected)
            .then_some(self.server.peer_private_data())
            .flatten()
    }
}

/// Compatibility alias for code that used the earlier placeholder name.
pub type HandshakeHandler = SameAccountHandshakeHandler;

// ── 兼容旧接口的别名 (过渡期) ──

/// 兼容旧代码的 WlanChannel 类型别名
pub use NetBusConnection as WlanChannel;

/// 兼容旧代码的 ChannelServer 类型别名
pub use NetBusServer as ChannelServer;

// 旧的 frame types (保留常量以供参考, 新代码不应使用)
#[deprecated]
pub const OLD_HELLO_TYPE: u8 = 0x01;
#[deprecated]
pub const OLD_HELLO_ACK_TYPE: u8 = 0x02;
