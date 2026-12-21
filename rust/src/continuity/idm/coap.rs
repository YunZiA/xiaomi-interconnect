//! Minimal CoAP (RFC 7252) codec and transport for the IDM RPC channel.
//!
//! `com.xiaomi.idm.constant.AppRpcChannel` selects TCP (1), MPP (2) or CoAP
//! (3); the APK embeds the Californium CoAP stack for the third case. This
//! module implements the subset that channel needs: confirmable requests with
//! `Uri-Path`/`Content-Format` options, ACK responses and a small server.
//!
//! Only non-observe traffic is implemented — the IDM channel uses CoAP as a
//! request/response carrier, not for resource observation.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{bail, Context};
use tokio::net::UdpSocket;

/// CoAP version this codec speaks.
pub const COAP_VERSION: u8 = 1;

/// Message type (`T` field).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    Confirmable,
    NonConfirmable,
    Acknowledgement,
    Reset,
}

impl MessageType {
    fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0 => Self::Confirmable,
            1 => Self::NonConfirmable,
            2 => Self::Acknowledgement,
            _ => Self::Reset,
        }
    }

    fn bits(self) -> u8 {
        match self {
            Self::Confirmable => 0,
            Self::NonConfirmable => 1,
            Self::Acknowledgement => 2,
            Self::Reset => 3,
        }
    }
}

/// CoAP request codes used by the IDM channel.
pub mod code {
    pub const EMPTY: u8 = 0;
    pub const GET: u8 = 1;
    pub const POST: u8 = 2;
    pub const PUT: u8 = 3;
    pub const DELETE: u8 = 4;
    pub const RESPONSE_CONTENT: u8 = 0x45; // 2.05 Content
    pub const RESPONSE_CHANGED: u8 = 0x44; // 2.04 Changed
    pub const RESPONSE_BAD_REQUEST: u8 = 0x80; // 4.00
    pub const RESPONSE_NOT_FOUND: u8 = 0x84; // 4.04
    pub const RESPONSE_INTERNAL_ERROR: u8 = 0xA0; // 5.00
}

/// Option numbers used by this codec.
pub mod option {
    pub const CONTENT_FORMAT: u16 = 12;
    pub const URI_PATH: u16 = 11;
    pub const URI_QUERY: u16 = 15;
}

/// Plain-text content format (RFC 7252 §12.3).
pub const CONTENT_FORMAT_TEXT: u16 = 0;
/// `application/octet-stream`.
pub const CONTENT_FORMAT_OCTETS: u16 = 42;

/// One CoAP message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoapMessage {
    pub message_type: MessageType,
    pub code: u8,
    pub message_id: u16,
    pub token: Vec<u8>,
    pub options: Vec<(u16, Vec<u8>)>,
    pub payload: Vec<u8>,
}


/// Alias matching `CoapPacket` references.
pub type CoapPacket = CoapMessage;
impl CoapMessage {
    pub fn request(message_type: MessageType, code: u8, message_id: u16, path: &str) -> Self {
        let mut message = Self {
            message_type,
            code,
            message_id,
            token: Vec::new(),
            options: Vec::new(),
            payload: Vec::new(),
        };
        for segment in path.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
            message
                .options
                .push((option::URI_PATH, segment.as_bytes().to_vec()));
        }
        message
    }

    /// Build an RFC 7252 §4.2 Empty Reset (`RST`, `code = 0.00`) reply to a CoAP ping.
    pub fn empty_reset(message_id: u16) -> Self {
        Self {
            message_type: MessageType::Reset,
            code: code::EMPTY,
            message_id,
            token: Vec::new(),
            options: Vec::new(),
            payload: Vec::new(),
        }
    }

    pub fn with_token(mut self, token: impl Into<Vec<u8>>) -> Self {
        self.token = token.into();
        self
    }

    pub fn with_payload(mut self, payload: impl Into<Vec<u8>>, content_format: u16) -> Self {
        self.payload = payload.into();
        self.options
            .push((option::CONTENT_FORMAT, encode_uint(content_format as u64)));
        self
    }

    /// Reconstructed `Uri-Path` (`/a/b`).
    pub fn uri_path(&self) -> String {
        let mut path = String::new();
        for (number, value) in &self.options {
            if *number == option::URI_PATH {
                path.push('/');
                path.push_str(&String::from_utf8_lossy(value));
            }
        }
        if path.is_empty() {
            "/".to_owned()
        } else {
            path
        }
    }

    pub fn content_format(&self) -> Option<u16> {
        self.options
            .iter()
            .find(|(number, _)| *number == option::CONTENT_FORMAT)
            .and_then(|(_, value)| decode_uint(value).ok())
            .map(|value| value as u16)
    }

    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        if self.token.len() > 8 {
            bail!("CoAP token exceeds 8 bytes");
        }
        let mut bytes = Vec::with_capacity(16 + self.payload.len());
        let first = (COAP_VERSION << 6)
            | (self.message_type.bits() << 4)
            | (self.token.len() as u8 & 0x0F);
        bytes.push(first);
        bytes.push(self.code);
        bytes.extend_from_slice(&self.message_id.to_be_bytes());
        bytes.extend_from_slice(&self.token);

        let mut options = self.options.clone();
        options.sort_by_key(|(number, _)| *number);
        let mut previous = 0u16;
        for (number, value) in options {
            let delta = number
                .checked_sub(previous)
                .context("CoAP options must be sorted with increasing numbers")?;
            previous = number;
            let (delta_nibble, delta_ext) = nibble_for(delta);
            let (length_nibble, length_ext) = nibble_for(value.len() as u16);
            bytes.push((delta_nibble << 4) | length_nibble);
            bytes.extend_from_slice(&delta_ext);
            bytes.extend_from_slice(&length_ext);
            bytes.extend_from_slice(&value);
        }

        if !self.payload.is_empty() {
            bytes.push(0xFF);
            bytes.extend_from_slice(&self.payload);
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        if bytes.len() < 4 {
            bail!("truncated CoAP header");
        }
        let version = bytes[0] >> 6;
        if version != COAP_VERSION {
            bail!("unsupported CoAP version {version}");
        }
        let message_type = MessageType::from_bits(bytes[0] >> 4);
        let token_len = (bytes[0] & 0x0F) as usize;
        if token_len > 8 {
            bail!("CoAP token length {token_len} is invalid");
        }
        let code = bytes[1];
        let message_id = u16::from_be_bytes([bytes[2], bytes[3]]);
        let mut offset = 4;
        if bytes.len() < offset + token_len {
            bail!("truncated CoAP token");
        }
        let token = bytes[offset..offset + token_len].to_vec();
        offset += token_len;

        let mut options = Vec::new();
        let mut number = 0u16;
        let mut payload = Vec::new();
        while offset < bytes.len() {
            if bytes[offset] == 0xFF {
                payload = bytes[offset + 1..].to_vec();
                break;
            }
            let header = bytes[offset];
            offset += 1;
            let delta = decode_nibble(header >> 4, bytes, &mut offset)?;
            let length = decode_nibble(header & 0x0F, bytes, &mut offset)?;
            number = number
                .checked_add(delta as u16)
                .context("CoAP option number overflow")?;
            let end = offset + length;
            if end > bytes.len() {
                bail!("truncated CoAP option value");
            }
            options.push((number, bytes[offset..end].to_vec()));
            offset = end;
        }

        Ok(Self {
            message_type,
            code,
            message_id,
            token,
            options,
            payload,
        })
    }
}

fn nibble_for(value: u16) -> (u8, Vec<u8>) {
    match value {
        0..=12 => (value as u8, Vec::new()),
        13..=268 => (13, vec![(value - 13) as u8]),
        _ => (14, ((value - 269) as u16).to_be_bytes().to_vec()),
    }
}

fn decode_nibble(nibble: u8, bytes: &[u8], offset: &mut usize) -> anyhow::Result<usize> {
    match nibble {
        value @ 0..=12 => Ok(value as usize),
        13 => {
            let byte = *bytes.get(*offset).context("truncated CoAP extended option")?;
            *offset += 1;
            Ok(13 + byte as usize)
        }
        14 => {
            if bytes.len() < *offset + 2 {
                bail!("truncated CoAP extended option");
            }
            let value = u16::from_be_bytes([bytes[*offset], bytes[*offset + 1]]);
            *offset += 2;
            Ok(269 + value as usize)
        }
        _ => bail!("CoAP option nibble 15 is reserved"),
    }
}

fn encode_uint(value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len() - 1);
    bytes[start..].to_vec()
}

fn decode_uint(bytes: &[u8]) -> anyhow::Result<u64> {
    if bytes.len() > 8 {
        bail!("CoAP uint option is too long");
    }
    Ok(bytes
        .iter()
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte)))
}

/// Handler for inbound CoAP requests: returns `(code, payload)`.
pub type CoapHandler = Arc<dyn Fn(&CoapMessage, SocketAddr) -> (u8, Vec<u8>) + Send + Sync>;

/// CoAP client bound to one peer address.
pub struct CoapClient {
    socket: UdpSocket,
    peer: SocketAddr,
    next_id: std::sync::atomic::AtomicU16,
}

impl CoapClient {
    pub async fn connect(peer: SocketAddr) -> anyhow::Result<Self> {
        let bind = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(peer).await?;
        Ok(Self {
            socket,
            peer,
            next_id: std::sync::atomic::AtomicU16::new(1),
        })
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Send a confirmable request and wait for the ACK response.
    pub async fn request(
        &self,
        path: &str,
        payload: &[u8],
        content_format: u16,
    ) -> anyhow::Result<CoapMessage> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = id.to_be_bytes().to_vec();
        let message = CoapMessage::request(MessageType::Confirmable, code::POST, id, path)
            .with_token(token)
            .with_payload(payload, content_format);
        self.socket.send(&message.encode()?).await?;

        let mut buffer = vec![0u8; 65_535];
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), self.socket.recv(&mut buffer))
            .await
            .context("CoAP request timed out")??;
        let response = CoapMessage::decode(&buffer[..read])?;
        if response.message_id != id {
            bail!("CoAP response message id mismatch");
        }
        if !matches!(response.message_type, MessageType::Acknowledgement | MessageType::NonConfirmable) {
            bail!("unexpected CoAP response type {:?}", response.message_type);
        }
        Ok(response)
    }
}

/// Small CoAP server used by the IDM RPC channel listener.
pub struct CoapServer {
    socket: Arc<UdpSocket>,
    handler: CoapHandler,
}

impl CoapServer {
    pub async fn bind(addr: SocketAddr, handler: CoapHandler) -> anyhow::Result<Self> {
        Ok(Self {
            socket: Arc::new(UdpSocket::bind(addr).await?),
            handler,
        })
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Serve until the socket errors.
    pub async fn run(&self) -> anyhow::Result<()> {
        let mut buffer = vec![0u8; 65_535];
        loop {
            let (read, peer) = self.socket.recv_from(&mut buffer).await?;
            let request = match CoapMessage::decode(&buffer[..read]) {
                Ok(request) => request,
                Err(error) => {
                    tracing::debug!(%peer, %error, "invalid CoAP datagram");
                    continue;
                }
            };
            if request.code == code::EMPTY {
                if request.message_type == MessageType::Confirmable {
                    if let Ok(bytes) = CoapMessage::empty_reset(request.message_id).encode() {
                        let _ = self.socket.send_to(&bytes, peer).await;
                    }
                }
                continue;
            }
            let (response_code, payload) = (self.handler)(&request, peer);
            let response = CoapMessage {
                message_type: MessageType::Acknowledgement,
                code: response_code,
                message_id: request.message_id,
                token: request.token,
                options: vec![(
                    option::CONTENT_FORMAT,
                    encode_uint(CONTENT_FORMAT_OCTETS as u64),
                )],
                payload,
            };
            if let Ok(bytes) = response.encode() {
                let _ = self.socket.send_to(&bytes, peer).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip_preserves_path_token_and_payload() {
        let message = CoapMessage::request(MessageType::Confirmable, code::POST, 42, "/idm/rpc/aid")
            .with_token([1, 2, 3])
            .with_payload(b"hello", CONTENT_FORMAT_OCTETS);
        let bytes = message.encode().unwrap();
        let decoded = CoapMessage::decode(&bytes).unwrap();
        assert_eq!(decoded, message);
        assert_eq!(decoded.uri_path(), "/idm/rpc/aid");
        assert_eq!(decoded.content_format(), Some(CONTENT_FORMAT_OCTETS));
    }

    #[test]
    fn long_option_values_use_extended_nibbles() {
        let path = format!("/{}", "x".repeat(300));
        let message = CoapMessage::request(MessageType::NonConfirmable, code::GET, 7, &path);
        let decoded = CoapMessage::decode(&message.encode().unwrap()).unwrap();
        assert_eq!(decoded.uri_path(), path);
    }

    #[test]
    fn malformed_datagrams_fail_closed() {
        assert!(CoapMessage::decode(&[0x40]).is_err());
        assert!(CoapMessage::decode(&[0x4F, 0, 0, 1]).is_err());
        assert!(CoapMessage::decode(&[0xC0, 0, 0, 1]).is_err());
        let mut invalid_option = vec![0x40, 0x01, 0x00, 0x01, 0xF0];
        invalid_option.push(0);
        assert!(CoapMessage::decode(&invalid_option).is_err());
    }

    #[tokio::test]
    async fn server_answers_client_requests() {
        let handler: CoapHandler = Arc::new(|request: &CoapMessage, _peer| {
            (code::RESPONSE_CONTENT, request.payload.clone())
        });
        let server = CoapServer::bind("127.0.0.1:0".parse().unwrap(), handler)
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let server = Arc::new(server);
        let running = {
            let server = server.clone();
            tokio::spawn(async move { server.run().await })
        };

        let client = CoapClient::connect(addr).await.unwrap();
        let response = client
            .request("/idm/echo", b"ping", CONTENT_FORMAT_OCTETS)
            .await
            .unwrap();
        assert_eq!(response.code, code::RESPONSE_CONTENT);
        assert_eq!(response.payload, b"ping");

        running.abort();
    }

    #[tokio::test]
    async fn server_answers_confirmable_empty_ping_with_reset() {
        let handler: CoapHandler = Arc::new(|_request: &CoapMessage, _peer| {
            (code::RESPONSE_CONTENT, Vec::new())
        });
        let server = CoapServer::bind("127.0.0.1:0".parse().unwrap(), handler)
            .await
            .unwrap();
        let addr = server.local_addr().unwrap();
        let server = Arc::new(server);
        let running = {
            let server = server.clone();
            tokio::spawn(async move { server.run().await })
        };

        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ping = CoapMessage {
            message_type: MessageType::Confirmable,
            code: code::EMPTY,
            message_id: 0x1234,
            token: Vec::new(),
            options: Vec::new(),
            payload: Vec::new(),
        };
        socket.send_to(&ping.encode().unwrap(), addr).await.unwrap();
        let mut buf = [0u8; 64];
        let (n, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            socket.recv_from(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        let reply = CoapMessage::decode(&buf[..n]).unwrap();
        assert_eq!(reply.message_type, MessageType::Reset);
        assert_eq!(reply.code, code::EMPTY);
        assert_eq!(reply.message_id, 0x1234);

        running.abort();
    }
}
