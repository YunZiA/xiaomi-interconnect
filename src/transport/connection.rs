//! Unified asynchronous transport connection abstraction.
//!
//! Provides `TransportConnection` (`AsyncRead + AsyncWrite + Send + Sync + Unpin`),
//! abstracting across physical links:
//! - WLAN: KCP (UDP) & TCP
//! - Bluetooth: BLE GATT characteristic streams
//! - Wi-Fi Direct: P2P high-throughput socket

use tokio::io::{AsyncRead, AsyncReadExt};



/// Read one `[len: u32 BE][payload]` frame from a length-prefixed stream.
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
