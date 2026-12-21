//! Unified asynchronous transport connection abstraction.
//!
//! Provides `TransportConnection` (`AsyncRead + AsyncWrite + Send + Sync + Unpin`),
//! abstracting across physical links:
//! - WLAN: KCP (UDP) & TCP
//! - Bluetooth: BLE GATT characteristic streams & RFCOMM
//! - Wi-Fi Direct: P2P high-throughput socket

use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// `ConnectMediumType` constants — aliases onto `netbus_medium` so transport
/// code and NetBus frames share one numbering scheme.
pub mod medium_type {
    use crate::bluetooth::constants::netbus_medium;

    pub const NONE: u32 = netbus_medium::NONE;
    pub const BLUETOOTH: u32 = netbus_medium::BLUETOOTH;
    pub const BLE: u32 = netbus_medium::BLE;
    pub const P2P: u32 = netbus_medium::WIFI_P2P;
    pub const WLAN: u32 = netbus_medium::WIFI_LAN;
    pub const WIFI_AWARE: u32 = netbus_medium::WIFI_AWARE;
    pub const REMOTE: u32 = netbus_medium::REMOTE;
}

/// `request_conn_type` bitmask accepted by `LogiConnRequestFrame` — a
/// `netbus_medium` mask describing which medium families may satisfy the
/// logical connection request.
pub mod request_conn_type {
    use crate::bluetooth::constants::netbus_medium;

    /// Any WLAN-family medium (LAN/Hotspot/Ethernet + P2P/aware tunnels).
    pub const WLAN_GROUP: u32 = netbus_medium::WIFI_P2P
        | netbus_medium::WIFI_HOTSPOT
        | netbus_medium::WIFI_LAN
        | netbus_medium::WIFI_LAN_ALT1
        | netbus_medium::WIFI_LAN_ALT2
        | netbus_medium::ETHERNET
        | netbus_medium::WLAN_ON_P2P
        | netbus_medium::WLAN_ON_WIFI_AWARE;
    /// Plain WIFI_LAN only (used by local clipboard sync requests, `0x80`).
    pub const WIFI_LAN: u32 = netbus_medium::WIFI_LAN;
    /// BLE only.
    pub const BLE: u32 = netbus_medium::BLE;
    /// Wi-Fi Direct only.
    pub const WIFI_P2P: u32 = netbus_medium::WIFI_P2P;
    /// Remote/cloud fallback group: REMOTE | WLAN | P2P | BLE | BT (0x400a3).
    pub const REMOTE_CAPABLE: u32 = netbus_medium::REMOTE
        | netbus_medium::WIFI_LAN
        | netbus_medium::WIFI_P2P
        | netbus_medium::BLE
        | netbus_medium::BLUETOOTH;
}

/// Unified bidirectional transport connection trait.
pub trait TransportConnection: AsyncRead + AsyncWrite + Send + Sync + Unpin {
    /// HyperOS medium type (e.g. WLAN = 128, BLE = 2, P2P = 32)
    fn medium_type(&self) -> u32;

    /// Human-readable remote peer address or endpoint descriptor
    fn peer_addr(&self) -> &str;

    /// Whether the underlying connection is still open and operational
    fn is_alive(&self) -> bool;
}

pub type DynTransportConnection = Box<dyn TransportConnection>;

/// Wrapper implementing `TransportConnection` for `tokio::net::TcpStream`.
pub struct TcpTransportConnection {
    stream: tokio::net::TcpStream,
    peer_addr_str: String,
    medium: u32,
}

impl TcpTransportConnection {
    pub fn new(stream: tokio::net::TcpStream, medium: u32) -> Self {
        let peer_addr_str = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "unknown_tcp".to_string());
        Self {
            stream,
            peer_addr_str,
            medium,
        }
    }

    pub fn wlan(stream: tokio::net::TcpStream) -> Self {
        Self::new(stream, medium_type::WLAN)
    }

    pub fn p2p(stream: tokio::net::TcpStream) -> Self {
        Self::new(stream, medium_type::P2P)
    }
}

impl AsyncRead for TcpTransportConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for TcpTransportConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl TransportConnection for TcpTransportConnection {
    fn medium_type(&self) -> u32 {
        self.medium
    }

    fn peer_addr(&self) -> &str {
        &self.peer_addr_str
    }

    fn is_alive(&self) -> bool {
        self.stream.peer_addr().is_ok()
    }
}

/// In-memory bidirectional duplex transport connection, useful for testing and local channels.
pub struct DuplexTransportConnection {
    stream: tokio::io::DuplexStream,
    peer_addr_str: String,
    medium: u32,
    alive: std::sync::atomic::AtomicBool,
}

impl DuplexTransportConnection {
    pub fn new(stream: tokio::io::DuplexStream, peer_addr: impl Into<String>, medium: u32) -> Self {
        Self {
            stream,
            peer_addr_str: peer_addr.into(),
            medium,
            alive: std::sync::atomic::AtomicBool::new(true),
        }
    }

    pub fn create_pair(max_buf_size: usize, medium: u32) -> (Self, Self) {
        let (s1, s2) = tokio::io::duplex(max_buf_size);
        (
            Self::new(s1, "client_duplex", medium),
            Self::new(s2, "server_duplex", medium),
        )
    }
}

impl AsyncRead for DuplexTransportConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for DuplexTransportConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl TransportConnection for DuplexTransportConnection {
    fn medium_type(&self) -> u32 {
        self.medium
    }

    fn peer_addr(&self) -> &str {
        &self.peer_addr_str
    }

    fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Helper methods for length-prefixed framing on any `TransportConnection`.
pub async fn send_length_prefixed(
    conn: &mut (impl AsyncWrite + Unpin),
    data: &[u8],
) -> std::io::Result<()> {
    let len = data.len() as u32;
    conn.write_all(&len.to_be_bytes()).await?;
    conn.write_all(data).await?;
    conn.flush().await
}

pub async fn read_length_prefixed(
    conn: &mut (impl AsyncRead + Unpin),
    max_len: usize,
) -> std::io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    conn.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Frame length {len} exceeds maximum allowed {max_len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    conn.read_exact(&mut buf).await?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn duplex_transport_roundtrip() {
        let (mut client, mut server) =
            DuplexTransportConnection::create_pair(1024, medium_type::WLAN);
        assert_eq!(client.medium_type(), medium_type::WLAN);
        assert_eq!(server.medium_type(), medium_type::WLAN);
        assert!(client.is_alive());
        assert!(server.is_alive());

        let payload = b"Hello Unified Transport!";
        let client_task = tokio::spawn(async move {
            send_length_prefixed(&mut client, payload).await.unwrap();
        });

        let received = read_length_prefixed(&mut server, 1024).await.unwrap();
        client_task.await.unwrap();
        assert_eq!(received, payload);
    }
}
