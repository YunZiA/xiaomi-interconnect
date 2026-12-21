//! 应用 Channel RPC 业务适配；通用协议实现由 SDK 提供。

use crate::continuity::wire::kcp::XiaomiKcpSession;
use anyhow::{bail, Context};
use prost::{Message, Oneof};
use rand::Rng;
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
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
    ChannelStreamCancelled, EncryptedChannelStream,
    is_kcp_timeout, send_encrypted_packet, send_file_after_control, ChannelResponse,
    ChannelStreamPayload, SocketPoll, SocketRpcHandler, AES_GCM_NONCE_LEN, AES_GCM_TAG_LEN,
    BUSINESS_PACKET_TIMEOUT, CHANNEL_FILE_BLOCK_TIMEOUT, CHANNEL_FILE_DATA_CHUNK_LEN,
    CHANNEL_FRAGMENT_PLAINTEXT_LEN, CHANNEL_PACKET_FLAGS, CHANNEL_PACKET_HEADER_LEN,
    CHANNEL_PROTOCOL_EXTERNAL_DATA, CHANNEL_PROTOCOL_HEADER_LEN,
    CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_REQUEST_PEER_PORT,
    CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    FILE_PACKET_SECURITY_ENABLED, FILE_PACKET_TYPE, MAX_CHANNEL_BUSINESS_PACKET_LEN,
    MAX_CHANNEL_FILE_LEN, MAX_CHANNEL_FRAGMENT_COUNT,
    MAX_STREAM_FILE_LEN as MAX_MISHARE_STREAM_FILE_LEN, NEGOTIATION_TIMEOUT,
};

mod business;
mod client;
mod plugin_channel;
mod proto;
mod server;
mod wire_packet;

pub(crate) use business::*;
pub use business::{ClipboardFetchTarget, ClipboardFileOffer};
pub use client::*;
pub(crate) use plugin_channel::{finish_plugin_channel, run_plugin_channel};
pub(crate) use proto::*;
pub use server::*;
pub use wire_packet::*;
