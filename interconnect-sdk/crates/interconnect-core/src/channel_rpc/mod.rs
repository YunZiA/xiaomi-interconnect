//! 通用 Channel SDK 协商、代理及加密 Socket 传输。业务语义由注册后的 Handler 解释。

use crate::wire::kcp::{XiaomiKcpListener, XiaomiKcpSession};
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use anyhow::{bail, Context};
use prost::Message;
use rand::Rng;
use std::sync::Arc;
use std::{
    io::Write,
    net::{IpAddr, SocketAddr},
    thread,
    time::Duration,
};

pub const FILE_PACKET_TYPE: u16 = 2;
pub const FILE_PACKET_SECURITY_ENABLED: u32 = 1;
pub const CHANNEL_PROTOCOL_EXTERNAL_DATA: u8 = 1;
pub const CHANNEL_PROTOCOL_REQUEST_PEER_PORT: u8 = 2;
pub const CHANNEL_PROTOCOL_RESPONSE_PEER_PORT: u8 = 3;
pub const CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL: u8 = 5;
pub const CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL: u8 = 6;
pub const CHANNEL_PROTOCOL_HEADER_LEN: usize = 16;
pub const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(20);
// 已验证的正常业务观察窗口，短 RPC 超时不能替代延迟读取数据的流超时。
pub const BUSINESS_PACKET_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const CHANNEL_PACKET_HEADER_LEN: usize = 8;
pub const AES_GCM_NONCE_LEN: usize = 12;
pub const AES_GCM_TAG_LEN: usize = 16;
/// 原生 `micontinuity_sdk` 默认单分片总长度上限（65280 字节）。
pub const DEFAULT_CHANNEL_MTU: u16 = 0xff00;
/// 加密分片固定开销：8 字节分片头 + 12 字节 Nonce + 16 字节 AES-GCM Tag。
pub const CHANNEL_ENCRYPTED_OVERHEAD: usize =
    CHANNEL_PACKET_HEADER_LEN + AES_GCM_NONCE_LEN + AES_GCM_TAG_LEN;
// ClientChannelListener 协商 65280 字节；扣除 8 字节帧头、12 字节 Nonce 及 16 字节 Tag，
// 明文上限为 65244。UDP 分段由 KCP 完成，不再切成小业务帧避免接收队列溢出。
pub const CHANNEL_FRAGMENT_PLAINTEXT_LEN: usize =
    DEFAULT_CHANNEL_MTU as usize - CHANNEL_ENCRYPTED_OVERHEAD;
// 原生 ChannelImplBase::ContinueSend 的读块长度，带 type-3 TLV 开销仍低于 65280 字节。
pub const CHANNEL_FILE_DATA_CHUNK_LEN: usize = 64_592;
// 原生发送端每块传输等待上限为 30 秒；KCP 确认沿用该上限。
pub const CHANNEL_FILE_BLOCK_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_CHANNEL_FRAGMENT_COUNT: usize = 1024;
pub const MAX_CHANNEL_BUSINESS_PACKET_LEN: usize = 1024 * 1024;
pub const MAX_CHANNEL_FILE_LEN: usize = 64 * 1024 * 1024;
/// 流式文件单次最大长度 64 GiB，避免异常元数据消耗无界存储。
pub const MAX_STREAM_FILE_LEN: u64 = 64 * 1024 * 1024 * 1024;
pub const CHANNEL_PACKET_FLAGS: u16 = 0x5882;

struct ArcBytesCursor(Arc<[u8]>);

impl AsRef<[u8]> for ArcBytesCursor {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// 绑定快照生命周期守卫的文件流读取器。
///
/// 字段顺序不变量：`reader` 必须声明在 `_keep_alive` 之前，
/// 确保析构时先关闭底层文件描述符，再释放快照守卫删除暂存文件（兼容 Windows 共享锁语义）。
struct GuardedFileReader {
    reader: std::io::Take<std::fs::File>,
    _keep_alive: Option<Arc<dyn Send + Sync>>,
}

impl std::io::Read for GuardedFileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buf)
    }
}

/// 数据流载荷来源：支持纯内存切片（无数据目录的单测兼容）与带生命周期守卫的不可变磁盘快照。
#[derive(Clone)]
pub enum ChannelStreamSource {
    Bytes(Arc<[u8]>),
    File {
        path: std::path::PathBuf,
        len: usize,
        keep_alive: Option<Arc<dyn Send + Sync>>,
    },
}

impl ChannelStreamSource {
    /// 返回快照承诺的精确字节长度。
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::File { len, .. } => *len,
        }
    }

    /// 按需打开严格定长的只读流；文件来源在读取完毕并释放读取器前持续保活快照守卫。
    pub fn open_reader(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        match self {
            Self::Bytes(bytes) => Ok(Box::new(std::io::Cursor::new(ArcBytesCursor(Arc::clone(
                bytes,
            ))))),
            Self::File {
                path,
                len,
                keep_alive,
            } => {
                use std::io::Read;
                let file = std::fs::File::open(path)?;
                let meta = file.metadata()?;
                if !meta.is_file() || meta.len() < *len as u64 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "暂存流文件已被截断或类型无效",
                    ));
                }
                Ok(Box::new(GuardedFileReader {
                    reader: file.take(*len as u64),
                    _keep_alive: keep_alive.clone(),
                }))
            }
        }
    }
}

/// 通用数据流响应。关联标识由应用解释，SDK 只处理元数据和可靠传输。
pub struct ChannelStreamPayload {
    pub item_id: i32,
    pub mime_type: String,
    pub file_name: String,
    pub source: ChannelStreamSource,
}

impl ChannelStreamPayload {
    /// 返回流载荷总字节长度。
    pub fn byte_len(&self) -> usize {
        self.source.byte_len()
    }

    /// 打开按需流式读取器。
    pub fn open_reader(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.source.open_reader()
    }
}

pub enum ChannelResponse {
    Bytes(Vec<u8>),
    File(ChannelStreamPayload),
}

/// Handler 本轮主动发送数据以及接收等待窗口。停止或路由失效时返回 None。
pub struct SocketPoll {
    pub outbound: Vec<Vec<u8>>,
    pub deliveries: Vec<crate::delivery::ClaimedDelivery>,
    pub receive_timeout: Duration,
}

pub trait SocketRpcHandler {
    fn poll(&mut self) -> Option<SocketPoll>;
    fn handle_request(&mut self, bytes: &[u8]) -> anyhow::Result<Vec<ChannelResponse>>;
}

mod client;
mod rpc_worker;
mod server;
mod stream;
pub use stream::{
    ChannelStreamCancelled, ChannelStreamLiveness, EncryptedChannelStream,
    OutboundStreamControlAction, read_full_chunk,
};
pub use rpc_worker::{finish_rpc_channel, run_rpc_channel};
pub(crate) use rpc_worker::{finish_rpc_channel_with_mtu, run_rpc_channel_with_poll};
pub mod wire_packet;

pub use client::ChannelRpcClient;
pub use server::*;
pub use wire_packet::*;

fn check_negotiation_running(
    stop: &crate::driver_api::StopToken,
    alive: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<()> {
    stop.check()?;
    anyhow::ensure!(alive.load(std::sync::atomic::Ordering::Acquire), "RPC 逻辑路由已关闭");
    Ok(())
}

fn receive_negotiation_until(
    session: &mut XiaomiKcpSession,
    deadline: std::time::Instant,
    stop: &crate::driver_api::StopToken,
    alive: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<Vec<u8>> {
    loop {
        check_negotiation_running(stop, alive)?;
        anyhow::ensure!(std::time::Instant::now() < deadline, "RPC 数据通道协商超时");
        match session.receive_message(Duration::from_millis(50)) {
            Ok(message) => return Ok(message),
            Err(error) if is_kcp_timeout(&error) => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
