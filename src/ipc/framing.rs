//! IPC 长度前缀帧编解码。
//!
//! 线路格式为 `[len: u32 大端][UTF-8 JSON 载荷]`，单帧上限为 64 MiB。
//! 所有编解码直接绑定强类型 `Serialize` / `DeserializeOwned`，不经过动态 JSON AST。

use std::io;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 单条 IPC 帧允许的最大载荷字节数（64 MiB）。
pub(crate) const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// 将强类型消息编码为 4 字节大端长度前缀帧并刷新写入目标流。
///
/// 序列化失败或编码后载荷超过 [`MAX_FRAME_BYTES`] 时返回 `io::ErrorKind::InvalidData`。
pub(crate) async fn write_frame<W, T>(writer: &mut W, value: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    write_frame_with_limit(writer, value, MAX_FRAME_BYTES).await
}

async fn write_frame_with_limit<W, T>(
    writer: &mut W,
    value: &T,
    max_frame_bytes: usize,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if payload.len() > max_frame_bytes || payload.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "IPC 帧载荷超出最大长度限制: {} > {}",
                payload.len(),
                max_frame_bytes
            ),
        ));
    }

    let len_header = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len_header).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

/// 从输入流读取一条 4 字节大端长度前缀帧并反序列化为强类型消息。
///
/// - 在帧边界遇到正常 EOF（0 字节可读）时返回 `Ok(None)`。
/// - 帧长度头或载荷读到一半遇到 EOF 时返回 `io::ErrorKind::UnexpectedEof`。
/// - 声明长度超过 [`MAX_FRAME_BYTES`] 或 JSON 解析失败时返回 `io::ErrorKind::InvalidData`。
pub(crate) async fn read_frame<R, T>(reader: &mut R) -> io::Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    let mut read = 0usize;
    while read < len_buf.len() {
        let n = reader.read(&mut len_buf[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "IPC 帧长度头未读取完整即遇到 EOF",
            ));
        }
        read += n;
    }

    let payload_len = u32::from_be_bytes(len_buf) as usize;
    if payload_len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "IPC 帧声明长度超出上限: {} > {}",
                payload_len, MAX_FRAME_BYTES
            ),
        ));
    }

    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).await?;

    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests {
    use std::io;

    use serde::{Deserialize, Serialize};
    use tokio::io::AsyncWriteExt;

    use super::{MAX_FRAME_BYTES, read_frame, write_frame, write_frame_with_limit};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SampleMessage {
        id: u64,
        text: String,
        items: Vec<i32>,
    }

    #[tokio::test]
    async fn roundtrip_multiple_frames_and_clean_eof() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let first = SampleMessage {
            id: 1,
            text: "hello".to_string(),
            items: vec![1, 2, 3],
        };
        let second = SampleMessage {
            id: 2,
            text: "中文内容".to_string(),
            items: Vec::new(),
        };

        write_frame(&mut client, &first).await.expect("写入首帧");
        write_frame(&mut client, &second).await.expect("写入次帧");
        client.shutdown().await.expect("关闭写端");

        let got_first: Option<SampleMessage> = read_frame(&mut server).await.expect("读取首帧");
        let got_second: Option<SampleMessage> = read_frame(&mut server).await.expect("读取次帧");
        let got_eof: Option<SampleMessage> = read_frame(&mut server).await.expect("读取 EOF");

        assert_eq!(got_first, Some(first));
        assert_eq!(got_second, Some(second));
        assert_eq!(got_eof, None);
    }

    #[tokio::test]
    async fn read_frame_rejects_oversized_header_without_allocating() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let oversized = (MAX_FRAME_BYTES as u32) + 1;
        writer
            .write_all(&oversized.to_be_bytes())
            .await
            .expect("写入超限长度头");
        writer.shutdown().await.expect("关闭写端");

        let err = read_frame::<_, SampleMessage>(&mut reader)
            .await
            .expect_err("超限帧应返回错误");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn write_frame_rejects_payload_exceeding_limit() {
        let (mut writer, _reader) = tokio::io::duplex(64);
        let msg = SampleMessage {
            id: 7,
            text: "0123456789abcdef".to_string(),
            items: vec![1, 2, 3],
        };

        let err = write_frame_with_limit(&mut writer, &msg, 16)
            .await
            .expect_err("超限写入应返回 InvalidData");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn read_frame_detects_truncated_header_and_payload() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&[0x00, 0x01]).await.expect("写入半截长度头");
        writer.shutdown().await.expect("关闭写端");
        let err = read_frame::<_, SampleMessage>(&mut reader)
            .await
            .expect_err("截断长度头应返回 UnexpectedEof");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer
            .write_all(&10u32.to_be_bytes())
            .await
            .expect("写入长度头");
        writer.write_all(b"{\"id\"").await.expect("写入半截载荷");
        writer.shutdown().await.expect("关闭写端");
        let err = read_frame::<_, SampleMessage>(&mut reader)
            .await
            .expect_err("截断载荷应返回 UnexpectedEof");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn read_frame_rejects_invalid_json_payload() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let bad = b"not-json";
        writer
            .write_all(&(bad.len() as u32).to_be_bytes())
            .await
            .expect("写入长度头");
        writer.write_all(bad).await.expect("写入非法 JSON");
        writer.shutdown().await.expect("关闭写端");

        let err = read_frame::<_, SampleMessage>(&mut reader)
            .await
            .expect_err("非法 JSON 应返回 InvalidData");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
