//! 通用长度前缀字节流读取。

use tokio::io::{AsyncRead, AsyncReadExt};

/// 从字节流读取 `[len: u32 BE][payload]` 帧，在分配前校验长度上限。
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
