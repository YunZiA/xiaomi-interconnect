//! 应用 Channel RPC 业务适配；通用协议实现由 SDK 提供。

#[cfg(test)]
use interconnect_core::sdk::protocol::kcp::XiaomiKcpSession;
#[cfg(test)]
pub(crate) use interconnect_core::sdk::protocol::channel_rpc::send_encrypted_packet;
use anyhow::{bail, Context};
use prost::{Message, Oneof};
use rand::Rng;
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

// 过渡剪贴板 RPC 只使用三个固定的伪 MIME 线路编号；完整 MIME 表由业务持有。
pub(crate) const TEXT_MIME_CODE: i32 = 0xec;
pub(crate) const HTML_MIME_CODE: i32 = 0xed;
pub(crate) const TEXT_AND_HTML_MIME_CODE: i32 = 0xef;
pub(crate) const MAX_OUTBOUND_HISTORY_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const THUMBNAIL_TEXT_CHARS: usize = 26;

pub use interconnect_core::sdk::protocol::channel_rpc::wire_packet::*;
pub use interconnect_core::sdk::protocol::channel_rpc::{
    EncryptedChannelStream,
    is_kcp_timeout, ChannelResponse,
    ChannelStreamPayload, ChannelStreamSource, SocketPoll, SocketRpcHandler,
    BUSINESS_PACKET_TIMEOUT, CHANNEL_FILE_BLOCK_TIMEOUT, CHANNEL_FILE_DATA_CHUNK_LEN,
    CHANNEL_PROTOCOL_EXTERNAL_DATA,
    CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    MAX_CHANNEL_FILE_LEN,
    MAX_STREAM_FILE_LEN as MAX_MISHARE_STREAM_FILE_LEN,
};

mod business;
mod client;
mod proto;
mod wire_packet;

pub(crate) use business::*;
pub use business::{ClipboardFetchTarget, ClipboardFileOffer};
pub use client::*;
pub(crate) use proto::*;
pub(crate) use interconnect_core::sdk::protocol::p2p::P2pSocket;
pub(crate) use wire_packet::*;
