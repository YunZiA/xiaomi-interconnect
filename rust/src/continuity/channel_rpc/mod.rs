//! Xiaomi `pcmanager:universalClipboard` business-channel protocol.
//!
//! A normal `universalClipboard` MessageCenter publication only updates the
//! phone's current clipboard. HyperOS then asks for a dedicated UDP port,
//! opens a second KCP session, and requests thumbnail/history metadata over an
//! AES-256-GCM protected socket channel. Without those responses the text is
//! usable, but it never appears in the input method's cross-device clipboard
//! list.

use crate::continuity::wire::kcp::{XiaomiKcpListener, XiaomiKcpSession};
use crate::services::clipboard::topic_payload::MimeCode;
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use anyhow::{bail, Context};
use prost::{Message, Oneof};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::{HashMap, VecDeque},
    fs::OpenOptions,
    io::Write,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub(crate) const TEXT_MIME_CODE: i32 = MimeCode::Text as i32;
pub(crate) const HTML_MIME_CODE: i32 = MimeCode::Html as i32;
pub(crate) const FILE_PACKET_TYPE: u16 = 2;
pub(crate) const FILE_PACKET_SECURITY_ENABLED: u32 = 1;
pub(crate) const MAX_HISTORY_ITEMS: usize = 50;
pub(crate) const MAX_OUTBOUND_HISTORY_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const THUMBNAIL_TEXT_CHARS: usize = 26;
pub const CHANNEL_PROTOCOL_EXTERNAL_DATA: u8 = 1;
pub const CHANNEL_PROTOCOL_REQUEST_PEER_PORT: u8 = 2;
pub const CHANNEL_PROTOCOL_RESPONSE_PEER_PORT: u8 = 3;
pub const CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL: u8 = 5;
pub const CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL: u8 = 6;
pub const CHANNEL_PROTOCOL_HEADER_LEN: usize = 16;
pub(crate) const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(20);
// A clipboard file can be pasted minutes after its thumbnail was persisted.
// Keep the SDK stream alive for the whole normal service observation window;
// a short RPC-style timeout makes delayed provider URI reads silently fail.
pub(crate) const BUSINESS_PACKET_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(crate) const CHANNEL_PACKET_HEADER_LEN: usize = 8;
pub(crate) const AES_GCM_NONCE_LEN: usize = 12;
pub(crate) const AES_GCM_TAG_LEN: usize = 16;
// ClientChannelListener negotiates 65280 bytes for this socket channel. One
// encrypted FragmentUtils frame adds 8 bytes of header, a 12-byte nonce, and
// a 16-byte GCM tag, leaving 65244 bytes of plaintext. KCP performs the UDP
// segmentation underneath; slicing this again into ~1200-byte business
// messages overruns HyperOS's receive-message queue on medium-sized images.
pub const CHANNEL_FRAGMENT_PLAINTEXT_LEN: usize = 65_244;
// Exact read buffer size used by ChannelImplBase::ContinueSend in Xiaomi's
// native SDK. With the type-3 TLV overhead this stays below the negotiated
// 65280-byte Channel message limit.
pub const CHANNEL_FILE_DATA_CHUNK_LEN: usize = 64_592;
// The native sender gives every stream block up to 30 seconds to reach the
// transport. We use the same bound while draining KCP acknowledgements.
pub(crate) const CHANNEL_FILE_BLOCK_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_CHANNEL_FRAGMENT_COUNT: usize = 1024;
pub(crate) const MAX_CHANNEL_BUSINESS_PACKET_LEN: usize = 1024 * 1024;
pub(crate) const MAX_CHANNEL_FILE_LEN: usize = 64 * 1024 * 1024;
pub(crate) const CHANNEL_PACKET_FLAGS: u16 = 0x5882;


mod client;
pub mod lock;
mod proto;
mod mishare_inbound;
mod server;
mod wire_packet;

#[cfg(test)]
mod tests;

pub use client::*;
pub use crate::services::clipboard::history::*;
pub use crate::services::clipboard::{paste_event, thumbnail_sync};
pub use lock::{ChannelLock, LockError, ResourceLockManager};
pub use crate::services::clipboard::paste_event::{SyncProgress, VirtualPasteEvent, VIRTUAL_PASTE_TIMEOUT};
pub use crate::services::clipboard::thumbnail_sync::{ThumbnailSyncController, ThumbnailSyncPendingManager, ThumbnailSyncResult};
pub(crate) use proto::*;
pub use mishare_inbound::*;
pub use server::*;
pub use wire_packet::*;
