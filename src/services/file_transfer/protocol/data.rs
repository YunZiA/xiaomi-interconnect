//! 兼容高速数据流的元数据、分块消息及带长度前缀的 TCP 封装。

use anyhow::{Context, Result, bail};
use prost::Message;
use sha2::{Digest, Sha256};

/// 发送端在数据流开始前发送的文件元数据通告请求。
#[derive(Clone, PartialEq, Message)]
pub struct FileTransferMetaRequest {
    #[prost(string, tag = "1")]
    pub transfer_id: String,
    #[prost(string, tag = "2")]
    pub file_name: String,
    #[prost(int64, tag = "3")]
    pub file_size: i64,
    #[prost(string, tag = "4")]
    pub mime_type: String,
    #[prost(string, tag = "5")]
    pub sha256_hash: String,
    #[prost(int32, tag = "6")]
    pub total_chunks: i32,
    #[prost(int32, tag = "7")]
    pub chunk_size: i32,
}

/// 接收端应答，指示是否接收及监听的 TCP 端口。
#[derive(Clone, PartialEq, Message)]
pub struct FileTransferMetaResponse {
    #[prost(string, tag = "1")]
    pub transfer_id: String,
    #[prost(bool, tag = "2")]
    pub accepted: bool,
    #[prost(int32, tag = "3")]
    pub listen_port: i32,
    #[prost(string, tag = "4")]
    pub reject_reason: String,
}

/// 通过高速数据流传输的单个分块数据包。
#[derive(Clone, PartialEq, Message)]
pub struct FileChunkPacket {
    #[prost(string, tag = "1")]
    pub transfer_id: String,
    #[prost(int32, tag = "2")]
    pub chunk_index: i32,
    #[prost(bytes = "vec", tag = "3")]
    pub chunk_data: Vec<u8>,
    #[prost(string, tag = "4")]
    pub chunk_hash: String,
    #[prost(bool, tag = "5")]
    pub is_last_chunk: bool,
}

/// 单个分块的接收确认。
#[derive(Clone, PartialEq, Message)]
pub struct FileChunkAck {
    #[prost(string, tag = "1")]
    pub transfer_id: String,
    #[prost(int32, tag = "2")]
    pub chunk_index: i32,
    #[prost(bool, tag = "3")]
    pub success: bool,
}

impl FileTransferMetaRequest {
    /// 校验请求字段合法性。
    pub fn validate(&self) -> Result<()> {
        if self.transfer_id.is_empty() {
            bail!("transfer_id is required");
        }
        if self.file_name.is_empty() || self.file_name.len() > 1024 {
            bail!("invalid file_name length");
        }
        if self.file_size <= 0 {
            bail!("file_size must be positive");
        }
        if self.total_chunks <= 0 {
            bail!("total_chunks must be positive");
        }
        if self.chunk_size <= 0 || self.chunk_size > 4 * 1024 * 1024 {
            bail!("chunk_size outside valid range (0, 4MB]");
        }
        Ok(())
    }

    /// 编码为标准 Protobuf 字节。
    #[cfg(target_os = "linux")]
    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    /// 从标准 Protobuf 字节解码并校验字段。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let msg =
            <Self as Message>::decode(bytes).context("Failed to decode FileTransferMetaRequest")?;
        msg.validate()?;
        Ok(msg)
    }
}

impl FileTransferMetaResponse {
    pub fn accept(transfer_id: impl Into<String>, listen_port: i32) -> Self {
        Self {
            transfer_id: transfer_id.into(),
            accepted: true,
            listen_port,
            reject_reason: String::new(),
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    #[cfg(target_os = "linux")]
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("Failed to decode FileTransferMetaResponse")
    }
}

impl FileChunkPacket {
    /// 计算分块数据的 SHA-256 十六进制摘要。
    pub fn compute_hash(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    /// 校验分块数据是否与内嵌摘要一致（摘要为空时直接通过）。
    pub fn verify_hash(&self) -> bool {
        if self.chunk_hash.is_empty() {
            return true;
        }
        let computed = Self::compute_hash(&self.chunk_data);
        computed.eq_ignore_ascii_case(&self.chunk_hash)
    }

    #[cfg(target_os = "linux")]
    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("Failed to decode FileChunkPacket")
    }
}

impl FileChunkAck {
    pub fn ok(transfer_id: impl Into<String>, chunk_index: i32) -> Self {
        Self {
            transfer_id: transfer_id.into(),
            chunk_index,
            success: true,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    #[cfg(target_os = "linux")]
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("Failed to decode FileChunkAck")
    }
}

pub const MSG_TYPE_META_REQUEST: u8 = 1;
pub const MSG_TYPE_META_RESPONSE: u8 = 2;
pub const MSG_TYPE_CHUNK_PACKET: u8 = 3;
pub const MSG_TYPE_CHUNK_ACK: u8 = 4;

/// MiShare / CrossFileShare 高速数据流默认 TCP 端口。
pub const DEFAULT_FILE_TRANSFER_PORT: u16 = 14930;

/// 写入带帧头的消息：`[msg_type: u8][length: u32 BE][data...]`。
pub async fn write_framed_message<W: tokio::io::AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg_type: u8,
    data: &[u8],
) -> Result<()> {
    writer.write_u8(msg_type).await?;
    writer.write_u32(data.len() as u32).await?;
    writer.write_all(data).await?;
    writer.flush().await?;
    Ok(())
}

/// 读取带帧头的消息：`[msg_type: u8][length: u32 BE][data...]`。
pub async fn read_framed_message<R: tokio::io::AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<(u8, Vec<u8>)> {
    let msg_type = reader.read_u8().await?;
    let len = reader.read_u32().await? as usize;
    if len > 16 * 1024 * 1024 {
        bail!("Frame payload too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok((msg_type, buf))
}
