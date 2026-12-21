//! CrossFileShare (MiShare) Protobuf protocol messages and codecs.
//!
//! Service: `com.xiaomi.mirror:CrossFileShare`
//! Implements metadata negotiation, chunked streaming, and transfer confirmation.

use anyhow::{bail, Context, Result};
use prost::Message;
use sha2::{Digest, Sha256};

/// File metadata announcement request sent by sender before stream begins.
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

/// Receiver acceptance response indicating readiness and listening TCP port.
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

/// Individual chunk packet transported over the high-speed data stream.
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

/// Acknowledgement of individual chunk receipt.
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
    /// Validate request sanity.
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

    /// Encode to canonical protobuf bytes.
#[cfg(target_os = "linux")]
    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    /// Decode from canonical protobuf bytes.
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
    /// Compute SHA-256 hex digest of this chunk's data.
    pub fn compute_hash(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    /// Verify this chunk against its embedded hash.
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

/// Default TCP port for MiShare / CrossFileShare high-speed data stream.
pub const DEFAULT_FILE_TRANSFER_PORT: u16 = 14930;

/// Write a framed message: `[msg_type: u8][length: u32 BE][data...]`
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

/// Read a framed message: `[msg_type: u8][length: u32 BE][data...]`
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

/// Xiaomi MiShare outer protocol wrapper (`com.miui.mishare.message.proto.FileSendProtocol`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendProtocol {
    #[prost(int32, tag = "1")]
    pub tag: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub body: Vec<u8>,
    #[prost(int32, tag = "3")]
    pub version: i32,
}

pub const MISHARE_TAG_FILE_SEND_REQUEST: i32 = 1;
pub const MISHARE_TAG_FILE_SEND_RESPONSE: i32 = 2;
pub const MISHARE_TAG_FILE_SEND_CANCEL: i32 = 3;
pub const MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE: i32 = 4;
pub const MISHARE_TAG_FILE_SEND_ERROR: i32 = 5;
pub const MISHARE_TAG_FILE_SEND_ERROR_RESPONSE: i32 = 6;
pub const MISHARE_TAG_FILE_SEND_COMPLETE: i32 = 7;
pub const MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE: i32 = 8;
pub const MISHARE_TAG_PRE_CHECK_REQUEST: i32 = 9;
pub const MISHARE_TAG_PRE_CHECK_RESPONSE: i32 = 10;
pub const MISHARE_TAG_SEND_VERIFY_REQUEST: i32 = 11;
pub const MISHARE_TAG_SEND_VERIFY_RESPONSE: i32 = 12;
pub const MISHARE_TAG_BASIC_CHANNEL_REQUEST: i32 = 13;
pub const MISHARE_TAG_BASIC_CHANNEL_RESPONSE: i32 = 14;
pub const MISHARE_TAG_BACKGROUND_WAIT_REQUEST: i32 = 15;

/// Inbound file send request from Xiaomi phone (`tag = 1`).
/// Recovered from `com.miui.mishare.message.proto.FileSendRequestOuterClass$FileSendRequest`.
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub device_name: String,
    #[prost(string, tag = "3")]
    pub job_id: String,
    #[prost(bytes = "vec", tag = "4")]
    pub thumbnail: Vec<u8>,
    #[prost(message, repeated, tag = "5")]
    pub file_info: Vec<MiShareFileInfo>,
    #[prost(string, tag = "6")]
    pub action: String,
    #[prost(string, tag = "7")]
    pub android_action: String,
    #[prost(string, tag = "8")]
    pub extend_param: String,
    #[prost(string, tag = "9")]
    pub text: String,
    #[prost(string, tag = "10")]
    pub pkg_name: String,
    #[prost(string, tag = "11")]
    pub title: String,
    #[prost(string, tag = "12")]
    pub sub_title: String,
    #[prost(string, tag = "13")]
    pub param: String,
    #[prost(int32, tag = "14")]
    pub version: i32,
    #[prost(string, tag = "15")]
    pub action_v2: String,
    #[prost(string, tag = "16")]
    pub link: String,
}

/// Per-file metadata inside `MiShareFileSendRequest` (`FileSendRequest$FileInfo`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileInfo {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int64, tag = "2")]
    pub size: i64,
    #[prost(string, tag = "3")]
    pub id: String,
    #[prost(string, tag = "4")]
    pub hash: String,
    #[prost(string, tag = "5")]
    pub mime_type: String,
    #[prost(int64, tag = "6")]
    pub create_time: i64,
    #[prost(int64, tag = "7")]
    pub modify_time: i64,
    #[prost(bytes = "vec", tag = "8")]
    pub thumb: Vec<u8>,
    #[prost(bool, tag = "9")]
    pub is_support: bool,
    #[prost(message, repeated, tag = "10")]
    pub thumb_info: Vec<MiShareThumbInfo>,
}

/// Thumbnail entry inside `MiShareFileInfo` (`FileSendRequest$ThumbInfo`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareThumbInfo {
    #[prost(bytes = "vec", tag = "1")]
    pub thumb: Vec<u8>,
    #[prost(bool, tag = "2")]
    pub is_support: bool,
}

/// Response acknowledging inbound file send request (`tag = 2`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendRequestResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub reject_reason: i32, // 0 = accept
}

/// Cancel request (`tag = 3`, `FileSendCancel`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendCancel {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub cancel_reason: i32,
}

/// Cancel response (`tag = 4`, `FileSendCancelResponse`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendCancelResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub cancel_reason: i32,
    #[prost(int32, tag = "4")]
    pub session_count: i32,
}

/// Error report (`tag = 5`, `FileSendError`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendError {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "4")]
    pub id: String,
    #[prost(int32, tag = "5")]
    pub error_reason: i32,
}

/// Error response (`tag = 6`, `FileSendErrorResponse`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendErrorResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
}

/// File send complete notification from phone (`tag = 7`, `FileSendComplete`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendComplete {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub job_id: String,
}

/// File send complete confirmation from receiver (`tag = 8`, `FileSendCompleteResponse`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendCompleteResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(string, tag = "3")]
    pub action: String,
}

/// Pre-check request (`tag = 9`, `PreCheckMsgRequest`).
#[derive(Clone, PartialEq, Message)]
pub struct MiSharePreCheckMsgRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub content: String,
}

/// Pre-check response (`tag = 10`, `PreCheckMsgResponse`).
#[derive(Clone, PartialEq, Message)]
pub struct MiSharePreCheckMsgResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub content: String,
}

/// Send verification request (`tag = 11`, `SendVerifyRequest`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareSendVerifyRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
}

/// Send verification response (`tag = 12`, `SendVerifyResponse`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareSendVerifyResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub reject_reason: i32,
}

/// Basic channel coordination request (`tag = 13`, `BasicChannelRequest`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareBasicChannelRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub action: String,
    #[prost(int32, tag = "3")]
    pub error_code: i32,
}

/// Basic channel coordination response (`tag = 14`, `BasicChannelResponse`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareBasicChannelResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub action: String,
    #[prost(int32, tag = "3")]
    pub result: i32,
}

/// Background wait notification (`tag = 15`, `BackgroundWaitRequest`).
#[derive(Clone, PartialEq, Message)]
pub struct MiShareBackgroundWaitRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
}

/// Decision for an inbound `FileSendRequest` (`tag = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendRequestDecision {
    Accept,
}

impl SendRequestDecision {
    pub fn reject_reason(self) -> i32 {
        match self {
            Self::Accept => 0,
        }
    }
}

/// Host policy consulted by the MiShare control-frame dispatcher.
///
/// The APK gates these paths on the running `TaskSession`: a second task is
/// rejected with `127`, PreCheck reflects the current environment, SendVerify
/// asks the user before accepting, and `CancelResponse.session_count` reports
/// how many transfers remain. Defaults accept everything, matching a PC that
/// is always ready.
pub trait TransferPolicy: Send + Sync {
    fn decide_send_request(&self, request: &MiShareFileSendRequest) -> SendRequestDecision {
        let _ = request;
        SendRequestDecision::Accept
    }

    /// `PreCheckMsgResponse.content` — `{"one_hop_version": 2, "<cmd>": "<params>"}`
    /// when `request.content` is a OneHop pre-check JSON (`R1/c.java:45-92`), else echo.
    fn pre_check(&self, request: &MiSharePreCheckMsgRequest) -> String {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&request.content) {
            if let Some(cmd) = val
                .get("cmd")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let params = val.get("params").and_then(|v| v.as_str()).unwrap_or("");
                let mut out = serde_json::Map::new();
                out.insert("one_hop_version".into(), serde_json::json!(2));
                out.insert(cmd.into(), serde_json::json!(params));
                return serde_json::Value::Object(out).to_string();
            }
        }
        request.content.clone()
    }

    /// `SendVerifyResponse.reject_reason` — `0` accepts.
    fn send_verify(&self, verify: &MiShareSendVerifyRequest) -> i32 {
        let _ = verify;
        0
    }

    /// `CancelResponse.session_count` after a cancel.
    fn session_count(&self) -> i32 {
        0
    }

    /// `BackgroundWaitRequest`: the sender backgrounded; extend its timeout.
    fn background_wait(&self, request: &MiShareBackgroundWaitRequest) {
        let _ = request;
    }

    /// Per-file transfer failures reported by the peer.
    fn file_send_error(&self, error: &MiShareFileSendError) {
        let _ = error;
    }
}

/// Accept-everything policy used when the host does not install one.
pub struct DefaultTransferPolicy;

impl TransferPolicy for DefaultTransferPolicy {}

static TRANSFER_POLICY: std::sync::OnceLock<
    std::sync::RwLock<std::sync::Arc<dyn TransferPolicy>>,
> = std::sync::OnceLock::new();

fn policy_slot() -> &'static std::sync::RwLock<std::sync::Arc<dyn TransferPolicy>> {
    TRANSFER_POLICY.get_or_init(|| {
        std::sync::RwLock::new(std::sync::Arc::new(DefaultTransferPolicy))
    })
}

pub fn current_transfer_policy() -> std::sync::Arc<dyn TransferPolicy> {
    policy_slot().read().unwrap().clone()
}

static RECENT_MISHARE_CONFIRM_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (bool, std::time::Instant)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 进程内共享的「用户已取消的互传」集合。
///
/// 互传入站实现分散在两处：`file_transfer::engine`（14930 直连 / Express）与
/// `continuity::channel_rpc::server`（Continuity 通道）。取消必须对两者同时生效，
/// 否则被取消的传输会继续跑到完成、把记录改回「传输完成」。
static CANCELLED_MISHARE_TRANSFERS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

pub fn request_mishare_cancel(transfer_id: &str) {
    CANCELLED_MISHARE_TRANSFERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(transfer_id.to_string());
}

pub fn mishare_transfer_cancelled(transfer_id: &str) -> bool {
    CANCELLED_MISHARE_TRANSFERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(transfer_id)
}

pub fn clear_mishare_cancel(transfer_id: &str) {
    CANCELLED_MISHARE_TRANSFERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(transfer_id);
}

/// 编码一条 MiShare 取消通知（`FileSendCancel`, tag = 3）。
///
/// 取消必须主动告诉对端，否则对方只会看到连接被关闭，界面一直停在传输中直到超时。
pub fn encode_mishare_cancel_frame(transfer_id: &str) -> Vec<u8> {
    MiShareFileSendProtocol {
        tag: MISHARE_TAG_FILE_SEND_CANCEL,
        body: MiShareFileSendCancel {
            request_id: 1,
            task_id: transfer_id.to_string(),
            cancel_reason: 1,
        }
        .encode_to_vec(),
        version: 1,
    }
    .encode_to_vec()
}

/// 上报「入站传输失败/被对端取消」，让记录以失败态留在历史里。
pub fn report_mishare_progress_failure(
    transfer_id: &str,
    file_name: &str,
    transferred_bytes: i64,
    total_bytes: i64,
    error: &str,
) {
    if mishare_transfer_cancelled(transfer_id) {
        return;
    }
    if let Some(runtime) = crate::runtime::process_runtime() {
        runtime.report_mishare_failure(
            transfer_id,
            file_name,
            transferred_bytes,
            total_bytes.max(1),
            error,
        );
    }
}

/// 进程内直接向 `Runtime` 上报入站/出站 MiShare 传输进度（零 JSON 序列化往返）。
///
/// 已取消的传输一律不再上报：否则迟到的一次 `is_complete` 上报会把刚被移除的
/// 记录重新插回列表，并显示成「传输完成」。
pub fn report_mishare_progress(
    transfer_id: &str,
    file_name: &str,
    transferred_bytes: i64,
    total_bytes: i64,
    is_complete: bool,
) {
    if mishare_transfer_cancelled(transfer_id) {
        return;
    }
    if let Some(runtime) = crate::runtime::process_runtime() {
        runtime.report_mishare_progress(
            transfer_id,
            file_name,
            transferred_bytes,
            total_bytes.max(1),
            is_complete,
        );
    }
}

fn locate_interconnect_ui_binary() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("xiaomi_interconnect");
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Some(grandparent) = parent.parent() {
                let upper = grandparent.join("xiaomi_interconnect");
                if upper.is_file() {
                    return Some(upper);
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        let user_bin = home.join(".local/opt/xiaomi-interconnect/xiaomi_interconnect");
        if user_bin.is_file() {
            return Some(user_bin);
        }
    }
    let opt_bin = std::path::PathBuf::from("/opt/xiaomi-interconnect/xiaomi_interconnect");
    if opt_bin.is_file() {
        return Some(opt_bin);
    }
    None
}

static RECENT_MISHARE_RECEIVING_POPUP_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 判断本机是否已登记小米账号设备证书（用于 Continuity 同账号认证通道免确认判断）。
pub fn is_same_account_enrolled() -> bool {
    let data_dir = crate::paths::default_data_directory();
    crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).is_ok()
}

/// 同账号设备免确认自动接收时，弹出「正在接收 -> 接收完成（打开文件夹 / 打开文件 / 完成）」浮窗。
/// 3 秒内对同一文件名去重，避免同一次传输的 `FileSendRequest` 与 `STREAM_SND` 重复开窗。
pub fn show_mishare_inbound_receiving_window(
    file_name: &str,
    file_size: i64,
    sender_name: &str,
) {
    if cfg!(test) {
        return;
    }
    let has_display = cfg!(not(target_os = "linux"))
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !has_display {
        return;
    }
    let key = file_name.trim().to_string();
    {
        let mut guard = RECENT_MISHARE_RECEIVING_POPUP_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, ts| ts.elapsed() < std::time::Duration::from_secs(3));
        if guard.contains_key(&key) {
            return;
        }
        guard.insert(key, std::time::Instant::now());
    }
    let sender = if sender_name.trim().is_empty() {
        "小米设备"
    } else {
        sender_name.trim()
    };
    let _ = crate::gpui_app::request_in_process_mishare_receiving_window(
        file_name,
        file_size.max(0) as u64,
        sender,
    );
}
/// Displays a GPUI confirmation dialog (`xiaomi_interconnect --mishare-confirm`) asking
/// the user whether to accept an incoming MiShare file transfer.
/// Caches decisions per filename for 60s so `FileSendRequest` + `STREAM_SND` / `Packet::FromFile`
/// only prompt once per transfer.
pub fn prompt_mishare_inbound_confirmation(
    file_name: &str,
    file_size: i64,
    sender_name: &str,
) -> bool {
    prompt_mishare_inbound_confirmation_with_pump(file_name, file_size, sender_name, || {})
}

pub fn prompt_mishare_inbound_confirmation_with_pump<F>(
    file_name: &str,
    file_size: i64,
    sender_name: &str,
    mut pump_fn: F,
) -> bool
where
    F: FnMut(),
{
    if std::env::var_os("CLIPBOARD_SYNC_MISHARE_AUTO_ACCEPT").is_some()
        || cfg!(test)
    {
        return true;
    }
    let key = file_name.trim().to_string();
    {
        let mut guard = RECENT_MISHARE_CONFIRM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        // 仅在单次互传的握手链窗口（`FileSendRequest` -> `STREAM_SND` / `FromFile`，通常 < 200ms）内复用同一次确认结果，
        // 避免后续再次发送文件时被长缓存静默跳过确认弹窗。
        guard.retain(|_, (_, ts)| ts.elapsed() < std::time::Duration::from_secs(3));
        if let Some((decision, _)) = guard.get(&key).or_else(|| guard.get("*")) {
            return *decision;
        }
    }

    let has_display = cfg!(not(target_os = "linux"))
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !has_display {
        return true;
    }

    let dialog_start = std::time::Instant::now();
    tracing::info!("Opening MiShare receive confirmation");

    let sender = if sender_name.trim().is_empty() {
        "小米设备"
    } else {
        sender_name.trim()
    };
    let decision_file = std::env::temp_dir().join(format!(
        "mishare_confirm_{}_{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    ));
    let _ = std::fs::remove_file(&decision_file);

    let mut accepted = true;
    if crate::gpui_app::request_in_process_mishare_confirm(
        file_name,
        file_size.max(0) as u64,
        sender,
        &decision_file,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(28);
        let mut decided = false;
        loop {
            pump_fn();
            if let Ok(raw) = std::fs::read_to_string(&decision_file) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    accepted = trimmed.eq_ignore_ascii_case("accept");
                    decided = true;
                    break;
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        if !decided {
            accepted = std::fs::read_to_string(&decision_file)
                .map(|raw| raw.trim().eq_ignore_ascii_case("accept"))
                .unwrap_or(false);
        }
        let _ = std::fs::remove_file(&decision_file);
    } else if let Some(ui_bin) = locate_interconnect_ui_binary() {
        if let Ok(mut child) = std::process::Command::new(ui_bin)
            .arg("--mishare-confirm")
            .arg(file_name)
            .arg(file_size.max(0).to_string())
            .arg(sender)
            .arg(&decision_file)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            tracing::info!(
                dialog_pid = child.id(),
                launch_ms = dialog_start.elapsed().as_millis() as u64,
                "MiShare receive confirmation process started"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(28);
            let mut decided = false;
            loop {
                pump_fn();
                if let Ok(raw) = std::fs::read_to_string(&decision_file) {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        accepted = trimmed.eq_ignore_ascii_case("accept");
                        decided = true;
                        break;
                    }
                }
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            if !decided {
                if let Ok(raw) = std::fs::read_to_string(&decision_file) {
                    accepted = raw.trim().eq_ignore_ascii_case("accept");
                } else {
                    accepted = false;
                }
            }
            let _ = std::fs::remove_file(&decision_file);
        }
    }

    {
        let mut guard = RECENT_MISHARE_CONFIRM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        guard.insert(key, (accepted, now));
        guard.insert("*".to_string(), (accepted, now));
    }
    accepted
}

static EXPRESS_BYTES_REASSEMBLY: std::sync::LazyLock<std::sync::Mutex<Vec<u8>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// Decodes an incoming MiShare control payload (`FileSendProtocol` tags 1..15, or wrapped
/// in an `ExpressChannel` `TlvExpressFrame::Bytes`) and returns the encoded response packet.
pub fn try_handle_mishare_control_frame(plaintext: &[u8]) -> Option<Vec<u8>> {
    try_handle_mishare_control_frame_for_peer(plaintext, false)
}

/// 处理入站 MiShare 控制帧。
/// 当 `same_account_authenticated` 为 `true` 且本机存在同账号证书时，免确认自动接受并弹出接收进度/完成窗；
/// 否则（如未认证局域网 TCP 投送）弹出「拒绝 / 接受」倒计时确认窗。
pub fn try_handle_mishare_control_frame_for_peer(
    plaintext: &[u8],
    same_account_authenticated: bool,
) -> Option<Vec<u8>> {
    if let Ok(TlvExpressFrame::Bytes(tlv_bytes)) = TlvExpressFrame::decode(plaintext) {
        let full_data = {
            let mut buf = EXPRESS_BYTES_REASSEMBLY.lock().unwrap_or_else(|e| e.into_inner());
            buf.extend_from_slice(&tlv_bytes.data);
            if tlv_bytes.msg_type != 0 {
                return None;
            }
            std::mem::take(&mut *buf)
        };
        let inner_resp = try_handle_raw_mishare_protocol(&full_data, same_account_authenticated)?;
        let wrapped = TlvExpressFrame::Bytes(TlvBytes {
            version: tlv_bytes.version.max(1),
            data: inner_resp,
            msg_type: 0,
        });
        return Some(wrapped.encode());
    }
    try_handle_raw_mishare_protocol(plaintext, same_account_authenticated)
}

fn try_handle_raw_mishare_protocol(
    plaintext: &[u8],
    same_account_authenticated: bool,
) -> Option<Vec<u8>> {
    let proto = MiShareFileSendProtocol::decode(plaintext).ok()?;
    match proto.tag {
        MISHARE_TAG_FILE_SEND_REQUEST => {
            let req = MiShareFileSendRequest::decode(&proto.body[..]).ok()?;
            let file_name = req
                .file_info
                .first()
                .map(|f| f.name.clone())
                .unwrap_or_else(|| "file".to_string());
            let file_size = req.file_info.first().map(|f| f.size).unwrap_or(0);
            let req_id = req.request_id;
            let task_id = req.job_id.clone();
            tracing::info!(
                %req_id,
                %task_id,
                %file_name,
                file_size,
                files = req.file_info.len(),
                "Accepting MiShare FileSendRequest from Xiaomi peer"
            );
            let sender_label = if req.device_name.trim().is_empty() {
                "小米设备"
            } else {
                req.device_name.trim()
            };
            let user_accepted = if same_account_authenticated && is_same_account_enrolled() {
                show_mishare_inbound_receiving_window(&file_name, file_size, sender_label);
                true
            } else {
                prompt_mishare_inbound_confirmation(&file_name, file_size, sender_label)
            };
            let reject_reason = if user_accepted {
                current_transfer_policy().decide_send_request(&req).reject_reason()
            } else {
                1
            };
            if reject_reason == 0 {
                let tid = if task_id.is_empty() {
                    format!("inbound-{req_id}")
                } else if task_id.starts_with("inbound-") {
                    task_id.clone()
                } else {
                    format!("inbound-{task_id}")
                };
                for f in &req.file_info {
                    let fname = if f.name.is_empty() {
                        file_name.as_str()
                    } else {
                        f.name.as_str()
                    };
                    report_mishare_progress(&tid, fname, 0, f.size.max(1), false);
                }
                if req.file_info.is_empty() {
                    report_mishare_progress(&tid, &file_name, 0, file_size.max(1), false);
                }
                crate::host::notify::mishare_receiving(
                    &file_name,
                    &format!("{:.1} MB", file_size as f64 / (1024.0 * 1024.0)),
                    Some(&req.device_name),
                );
            }
            let resp = MiShareFileSendRequestResponse {
                request_id: req_id,
                task_id,
                reject_reason,
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_FILE_SEND_RESPONSE,
                    body: resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_FILE_SEND_CANCEL => {
            let cancel = MiShareFileSendCancel::decode(&proto.body[..]).ok()?;
            tracing::info!(
                request_id = cancel.request_id,
                task_id = %cancel.task_id,
                cancel_reason = cancel.cancel_reason,
                "Received MiShare FileSendCancel from Xiaomi peer"
            );
            // 真正的记录 id 只有 Continuity 通道侧知道（`FileSendRequest.job_id`），
            // 这里拿到的 `task_id` 常常为空，因此失败标记交给通道侧的收尾逻辑：
            // 字节数不足的 EOF 与 `MishareInboundFinalizer` 都会用正确的 id 落一条失败记录。
            let resp = MiShareFileSendCancelResponse {
                request_id: cancel.request_id,
                task_id: cancel.task_id,
                cancel_reason: cancel.cancel_reason,
                session_count: current_transfer_policy().session_count(),
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE,
                    body: resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_FILE_SEND_ERROR => {
            let err = MiShareFileSendError::decode(&proto.body[..]).ok()?;
            tracing::warn!(
                request_id = err.request_id,
                task_id = %err.task_id,
                file_name = %err.name,
                error_reason = err.error_reason,
                "Received MiShare FileSendError from Xiaomi peer"
            );
            current_transfer_policy().file_send_error(&err);
            let resp = MiShareFileSendErrorResponse {
                request_id: err.request_id,
                task_id: err.task_id,
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_FILE_SEND_ERROR_RESPONSE,
                    body: resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_FILE_SEND_COMPLETE => {
            let comp = MiShareFileSendComplete::decode(&proto.body[..]).ok()?;
            let comp_resp = MiShareFileSendCompleteResponse {
                request_id: comp.request_id,
                task_id: comp.job_id,
                action: String::new(),
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
                    body: comp_resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_PRE_CHECK_REQUEST => {
            let pre = MiSharePreCheckMsgRequest::decode(&proto.body[..]).ok()?;
            let resp = MiSharePreCheckMsgResponse {
                request_id: pre.request_id,
                content: current_transfer_policy().pre_check(&pre),
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_PRE_CHECK_RESPONSE,
                    body: resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_SEND_VERIFY_REQUEST => {
            let verify = MiShareSendVerifyRequest::decode(&proto.body[..]).ok()?;
            let reject_reason = current_transfer_policy().send_verify(&verify);
            let resp = MiShareSendVerifyResponse {
                request_id: verify.request_id,
                task_id: verify.task_id,
                reject_reason,
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_SEND_VERIFY_RESPONSE,
                    body: resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_BASIC_CHANNEL_REQUEST => {
            let basic = MiShareBasicChannelRequest::decode(&proto.body[..]).ok()?;
            tracing::info!(action = %basic.action, request_id = basic.request_id, "Handling MiShare BasicChannelRequest");
            let resp = MiShareBasicChannelResponse {
                request_id: basic.request_id,
                action: basic.action,
                result: 0,
            };
            Some(
                MiShareFileSendProtocol {
                    tag: MISHARE_TAG_BASIC_CHANNEL_RESPONSE,
                    body: resp.encode_to_vec(),
                    version: proto.version.max(1),
                }
                .encode_to_vec(),
            )
        }
        MISHARE_TAG_BACKGROUND_WAIT_REQUEST => {
            let wait = MiShareBackgroundWaitRequest::decode(&proto.body[..]).ok()?;
            current_transfer_policy().background_wait(&wait);
            None
        }
        _ => None,
    }
}

// ============================================================================
// Native `libmiexpress-jni.so` (`ExpressChannelImpl`) TLV & Socket Wire Codec
// ============================================================================

pub const EXPRESS_SOCKET_HEADER_LEN: usize = 20;
pub const EXPRESS_SOCKET_MAGIC: u16 = 0x7663; // "cv"
pub const EXPRESS_STREAMLET_CHUNK_SIZE: usize = 128 * 1024; // 0x20000

const TLV_TYPE_INT8: u16 = 1;
const TLV_TYPE_INT32: u16 = 3;
const TLV_TYPE_INT64: u16 = 4;
const TLV_TYPE_STRING: u16 = 5;
const TLV_TYPE_NODES: u16 = 0x0100;
const TLV_TYPE_ONEOF_NODES: u16 = 0x0101;

const TLV_TAG_HANDSHAKE: i16 = 1;
const TLV_TAG_BYTES: i16 = 2;
const TLV_TAG_STREAM_SND: i16 = 3;
const TLV_TAG_STREAM_RCV_BEGIN: i16 = 4;
const TLV_TAG_STREAM_RCV_END: i16 = 5;
const TLV_TAG_STREAMLET: i16 = 0x0100;

/// `TlvExpressFrame::TlvHandshake` (`tag = 1`, `0x10bcec`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvHandshake {
    pub version: i32,
    pub protocol_version: i32,
    pub enc_mode: i32,
    pub channel_id: i32,
    pub service_name: Vec<u8>,
    pub flag5: i8,
    pub flag6: i8,
}

impl Default for TlvHandshake {
    fn default() -> Self {
        Self {
            version: 0,
            protocol_version: 1,
            enc_mode: 0,
            channel_id: 0,
            service_name: b"com.miui.mishare.connectivity.ExpressChannel".to_vec(),
            flag5: 1,
            flag6: 0,
        }
    }
}

/// `TlvExpressFrame::TlvBytes` (`tag = 2`, `0x10b450`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvBytes {
    pub version: i32,
    pub data: Vec<u8>,
    pub msg_type: i8,
}

/// `TlvExpressFrame::TlvStreamSnd` (`tag = 3`, `0x10be70`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamSnd {
    pub version: i32,
    pub stream_id: i32,
    pub content_length: i64,
    pub header: Vec<u8>,
    pub filename: String,
    pub sha256: String,
}

/// `TlvExpressFrame::TlvStreamRcvBegin` (`tag = 4`, `0x10b504`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamRcvBegin {
    pub version: i32,
    pub stream_id: i32,
    pub status: i32,
}

/// `TlvExpressFrame::TlvStreamRcvEnd` (`tag = 5`, `0x10b5bc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamRcvEnd {
    pub version: i32,
    pub stream_id: i32,
    pub status: i32,
}

/// `TlvExpressFrame::TlvStreamlet` (`tag = 0x0100`, `0x10bf88`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamlet {
    pub data: Vec<u8>,
    pub stream_id: i32,
    pub offset: i64,
    pub state: i32,
}

/// Root `miexpress::channel::proto::TlvExpressFrame` (`TlvOneOfNodes` with tag `-1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlvExpressFrame {
    Handshake(TlvHandshake),
    Bytes(TlvBytes),
    StreamSnd(TlvStreamSnd),
    StreamRcvBegin(TlvStreamRcvBegin),
    StreamRcvEnd(TlvStreamRcvEnd),
    Streamlet(TlvStreamlet),
}

fn write_tlv_header(buf: &mut Vec<u8>, tlv_type: u16, tag: i16, data_len: usize) {
    buf.extend_from_slice(&tlv_type.to_be_bytes());
    buf.extend_from_slice(&tag.to_be_bytes());
    buf.extend_from_slice(&(data_len as u32).to_be_bytes());
}

fn write_tlv_i8(buf: &mut Vec<u8>, tag: i16, val: i8) {
    write_tlv_header(buf, TLV_TYPE_INT8, tag, 1);
    buf.push(val as u8);
}

fn write_tlv_i32(buf: &mut Vec<u8>, tag: i16, val: i32) {
    write_tlv_header(buf, TLV_TYPE_INT32, tag, 4);
    buf.extend_from_slice(&val.to_be_bytes());
}

fn write_tlv_i64(buf: &mut Vec<u8>, tag: i16, val: i64) {
    write_tlv_header(buf, TLV_TYPE_INT64, tag, 8);
    buf.extend_from_slice(&val.to_be_bytes());
}

fn write_tlv_bytes(buf: &mut Vec<u8>, tag: i16, val: &[u8]) {
    write_tlv_header(buf, TLV_TYPE_STRING, tag, val.len());
    buf.extend_from_slice(val);
}

struct TlvCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> TlvCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_u16(&mut self) -> Result<u16> {
        if self.remaining() < 2 {
            bail!("TLV buffer underflow reading u16");
        }
        let v = u16::from_be_bytes([self.bytes[self.pos], self.bytes[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }

    fn read_i16(&mut self) -> Result<i16> {
        Ok(self.read_u16()? as i16)
    }

    fn read_u32(&mut self) -> Result<u32> {
        if self.remaining() < 4 {
            bail!("TLV buffer underflow reading u32");
        }
        let v = u32::from_be_bytes([
            self.bytes[self.pos],
            self.bytes[self.pos + 1],
            self.bytes[self.pos + 2],
            self.bytes[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    fn read_header(&mut self) -> Result<(u16, i16, &'a [u8])> {
        let tlv_type = self.read_u16()?;
        let tag = self.read_i16()?;
        let len = self.read_u32()? as usize;
        if self.remaining() < len {
            bail!("TLV node payload length {len} exceeds remaining {}", self.remaining());
        }
        let slice = &self.bytes[self.pos..self.pos + len];
        self.pos += len;
        Ok((tlv_type, tag, slice))
    }
}

fn parse_i32_payload(slice: &[u8]) -> Result<i32> {
    if slice.len() != 4 {
        bail!("Expected 4-byte TLV int32 payload, got {}", slice.len());
    }
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_i64_payload(slice: &[u8]) -> Result<i64> {
    if slice.len() != 8 {
        bail!("Expected 8-byte TLV int64 payload, got {}", slice.len());
    }
    Ok(i64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_i8_payload(slice: &[u8]) -> Result<i8> {
    if slice.len() != 1 {
        bail!("Expected 1-byte TLV int8 payload, got {}", slice.len());
    }
    Ok(slice[0] as i8)
}

impl TlvExpressFrame {
    /// Serialize into exact `libmiexpress-jni.so` `TlvExpressFrame` wire bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut branch_children = Vec::new();
        let branch_tag: i16 = match self {
            Self::Handshake(h) => {
                write_tlv_i32(&mut branch_children, 0, h.version);
                write_tlv_i32(&mut branch_children, 1, h.protocol_version);
                write_tlv_i32(&mut branch_children, 2, h.enc_mode);
                write_tlv_i32(&mut branch_children, 3, h.channel_id);
                write_tlv_bytes(&mut branch_children, 4, &h.service_name);
                write_tlv_i8(&mut branch_children, 5, h.flag5);
                write_tlv_i8(&mut branch_children, 6, h.flag6);
                TLV_TAG_HANDSHAKE
            }
            Self::Bytes(b) => {
                write_tlv_i32(&mut branch_children, 0, b.version);
                write_tlv_bytes(&mut branch_children, 1, &b.data);
                write_tlv_i8(&mut branch_children, 2, b.msg_type);
                TLV_TAG_BYTES
            }
            Self::StreamSnd(s) => {
                write_tlv_i32(&mut branch_children, 0, s.version);
                write_tlv_i32(&mut branch_children, 1, s.stream_id);
                write_tlv_i64(&mut branch_children, 2, s.content_length);
                write_tlv_bytes(&mut branch_children, 3, &s.header);
                write_tlv_bytes(&mut branch_children, 4, s.filename.as_bytes());
                write_tlv_bytes(&mut branch_children, 5, s.sha256.as_bytes());
                TLV_TAG_STREAM_SND
            }
            Self::StreamRcvBegin(r) => {
                write_tlv_i32(&mut branch_children, 0, r.version);
                write_tlv_i32(&mut branch_children, 1, r.stream_id);
                write_tlv_i32(&mut branch_children, 2, r.status);
                TLV_TAG_STREAM_RCV_BEGIN
            }
            Self::StreamRcvEnd(r) => {
                write_tlv_i32(&mut branch_children, 0, r.version);
                write_tlv_i32(&mut branch_children, 1, r.stream_id);
                write_tlv_i32(&mut branch_children, 2, r.status);
                TLV_TAG_STREAM_RCV_END
            }
            Self::Streamlet(c) => {
                write_tlv_bytes(&mut branch_children, 0, &c.data);
                write_tlv_i32(&mut branch_children, 1, c.stream_id);
                write_tlv_i64(&mut branch_children, 2, c.offset);
                write_tlv_i32(&mut branch_children, 3, c.state);
                TLV_TAG_STREAMLET
            }
        };

        let mut branch_node = Vec::with_capacity(8 + branch_children.len());
        write_tlv_header(&mut branch_node, TLV_TYPE_NODES, branch_tag, branch_children.len());
        branch_node.extend_from_slice(&branch_children);

        let root_data_len = 2 + branch_node.len();
        let mut out = Vec::with_capacity(8 + root_data_len);
        write_tlv_header(&mut out, TLV_TYPE_ONEOF_NODES, -1, root_data_len);
        out.extend_from_slice(&branch_tag.to_be_bytes());
        out.extend_from_slice(&branch_node);
        out
    }

    /// Deserialize from `libmiexpress-jni.so` `TlvExpressFrame` wire bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut root_cursor = TlvCursor::new(bytes);
        let (root_type, root_tag, root_body) = root_cursor.read_header()?;
        if root_type != TLV_TYPE_ONEOF_NODES || root_tag != -1 {
            bail!("Invalid TlvExpressFrame root header: type={root_type:#x} tag={root_tag}");
        }
        let mut oneof_cursor = TlvCursor::new(root_body);
        let value_tag = oneof_cursor.read_i16()?;
        let (branch_type, branch_tag, branch_body) = oneof_cursor.read_header()?;
        if branch_type != TLV_TYPE_NODES || branch_tag != value_tag {
            bail!(
                "TlvExpressFrame branch mismatch: value_tag={value_tag} branch_type={branch_type:#x} branch_tag={branch_tag}"
            );
        }
        let mut sub = TlvCursor::new(branch_body);
        match value_tag {
            TLV_TAG_HANDSHAKE => {
                let mut h = TlvHandshake::default();
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => h.version = parse_i32_payload(val)?,
                        1 => h.protocol_version = parse_i32_payload(val)?,
                        2 => h.enc_mode = parse_i32_payload(val)?,
                        3 => h.channel_id = parse_i32_payload(val)?,
                        4 => h.service_name = val.to_vec(),
                        5 => h.flag5 = parse_i8_payload(val)?,
                        6 => h.flag6 = parse_i8_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::Handshake(h))
            }
            TLV_TAG_BYTES => {
                let mut b = TlvBytes {
                    version: 0,
                    data: Vec::new(),
                    msg_type: 0,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => b.version = parse_i32_payload(val)?,
                        1 => b.data = val.to_vec(),
                        2 => b.msg_type = parse_i8_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::Bytes(b))
            }
            TLV_TAG_STREAM_SND => {
                let mut s = TlvStreamSnd {
                    version: 0,
                    stream_id: -1,
                    content_length: -1,
                    header: Vec::new(),
                    filename: String::new(),
                    sha256: String::new(),
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => s.version = parse_i32_payload(val)?,
                        1 => s.stream_id = parse_i32_payload(val)?,
                        2 => s.content_length = parse_i64_payload(val)?,
                        3 => s.header = val.to_vec(),
                        4 => s.filename = String::from_utf8_lossy(val).into_owned(),
                        5 => s.sha256 = String::from_utf8_lossy(val).into_owned(),
                        _ => {}
                    }
                }
                Ok(Self::StreamSnd(s))
            }
            TLV_TAG_STREAM_RCV_BEGIN => {
                let mut r = TlvStreamRcvBegin {
                    version: 0,
                    stream_id: -1,
                    status: 1,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => r.version = parse_i32_payload(val)?,
                        1 => r.stream_id = parse_i32_payload(val)?,
                        2 => r.status = parse_i32_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::StreamRcvBegin(r))
            }
            TLV_TAG_STREAM_RCV_END => {
                let mut r = TlvStreamRcvEnd {
                    version: 0,
                    stream_id: -1,
                    status: 0,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => r.version = parse_i32_payload(val)?,
                        1 => r.stream_id = parse_i32_payload(val)?,
                        2 => r.status = parse_i32_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::StreamRcvEnd(r))
            }
            TLV_TAG_STREAMLET => {
                let mut c = TlvStreamlet {
                    data: Vec::new(),
                    stream_id: -1,
                    offset: 0,
                    state: 0,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => c.data = val.to_vec(),
                        1 => c.stream_id = parse_i32_payload(val)?,
                        2 => c.offset = parse_i64_payload(val)?,
                        3 => c.state = parse_i32_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::Streamlet(c))
            }
            other => bail!("Unsupported TlvExpressFrame branch tag {other}"),
        }
    }
}

/// Encodes a `TlvExpressFrame` into a 20-byte `ExpressDataSocket` packet (`0x14`, `0x7663` magic),
/// encrypting with AES-128-GCM when `key` is supplied (`ExpressDataSocket::EncProc` @ `0x11e964`).
pub fn encode_express_socket_packet(
    frame: &TlvExpressFrame,
    key: Option<&[u8; 16]>,
) -> Result<Vec<u8>> {
    use aes_gcm::{
        aead::{Aead, KeyInit},
        Aes128Gcm, Nonce,
    };
    use rand::Rng;

    let raw_tlv = frame.encode();
    let mut iv = [0u8; 12];
    let (encrypted_flag, payload) = if let Some(k) = key {
        rand::rng().fill_bytes(&mut iv);
        let cipher = Aes128Gcm::new_from_slice(k).map_err(|_| anyhow::anyhow!("invalid AES-128 key"))?;
        let ciphertext = cipher
            .encrypt(&Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"), raw_tlv.as_slice())
            .map_err(|_| anyhow::anyhow!("ExpressDataSocket AES-128-GCM encryption failed"))?;
        (0x8000_0000u32, ciphertext)
    } else {
        (0u32, raw_tlv)
    };
    let len_field = encrypted_flag | (payload.len() as u32 & 0x7FFF_FFFF);
    let mut out = Vec::with_capacity(EXPRESS_SOCKET_HEADER_LEN + payload.len());
    out.push(EXPRESS_SOCKET_HEADER_LEN as u8);
    out.push(0);
    out.extend_from_slice(&EXPRESS_SOCKET_MAGIC.to_be_bytes());
    out.extend_from_slice(&len_field.to_be_bytes());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn parse_express_socket_header(
    header: &[u8; EXPRESS_SOCKET_HEADER_LEN],
) -> Result<(bool, usize, [u8; 12])> {
    if header[0] as usize != EXPRESS_SOCKET_HEADER_LEN {
        bail!("Unexpected ExpressDataSocket header length {}", header[0]);
    }
    let magic_be = u16::from_be_bytes([header[2], header[3]]);
    let magic_le = u16::from_le_bytes([header[2], header[3]]);
    if magic_be != EXPRESS_SOCKET_MAGIC && magic_le != EXPRESS_SOCKET_MAGIC {
        bail!("Invalid ExpressDataSocket magic {magic_be:#06x}");
    }
    let flags_and_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let encrypted = (flags_and_len & 0x8000_0000) != 0;
    let payload_len = (flags_and_len & 0x7FFF_FFFF) as usize;
    if payload_len > 16 * 1024 * 1024 {
        bail!("ExpressDataSocket payload too large: {payload_len}");
    }
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&header[8..20]);
    Ok((encrypted, payload_len, iv))
}

pub fn decode_express_socket_body(
    encrypted: bool,
    iv: &[u8; 12],
    body: &[u8],
    key: Option<&[u8; 16]>,
) -> Result<TlvExpressFrame> {
    use aes_gcm::{
        aead::{Aead, KeyInit},
        Aes128Gcm, Nonce,
    };
    if encrypted {
        let k = key.context("ExpressDataSocket frame is encrypted but no AES-128 key was supplied")?;
        let cipher = Aes128Gcm::new_from_slice(k).map_err(|_| anyhow::anyhow!("invalid AES-128 key"))?;
        let plaintext = cipher
            .decrypt(&Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"), body)
            .map_err(|_| anyhow::anyhow!("ExpressDataSocket AES-128-GCM decryption failed"))?;
        TlvExpressFrame::decode(&plaintext)
    } else {
        TlvExpressFrame::decode(body)
    }
}

/// Async writer for an `ExpressDataSocket` frame over a Tokio stream.
pub async fn write_express_socket_frame<W: tokio::io::AsyncWriteExt + Unpin>(
    writer: &mut W,
    frame: &TlvExpressFrame,
    key: Option<&[u8; 16]>,
) -> Result<()> {
    let pkt = encode_express_socket_packet(frame, key)?;
    writer.write_all(&pkt).await?;
    writer.flush().await?;
    Ok(())
}

/// Async reader for an `ExpressDataSocket` frame over a Tokio stream.
pub async fn read_express_socket_frame<R: tokio::io::AsyncReadExt + Unpin>(
    reader: &mut R,
    key: Option<&[u8; 16]>,
) -> Result<TlvExpressFrame> {
    let mut header = [0u8; EXPRESS_SOCKET_HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let (encrypted, payload_len, iv) = parse_express_socket_header(&header)?;
    let mut body = vec![0u8; payload_len];
    reader.read_exact(&mut body).await?;
    decode_express_socket_body(encrypted, &iv, &body, key)
}

#[cfg(test)]
mod cancel_tests {
    use super::{
        clear_mishare_cancel, encode_mishare_cancel_frame, mishare_transfer_cancelled,
        request_mishare_cancel, MiShareFileSendCancel, MiShareFileSendProtocol,
        MISHARE_TAG_FILE_SEND_CANCEL,
    };
    use prost::Message;

    #[test]
    fn cancel_frame_round_trips() {
        let bytes = encode_mishare_cancel_frame("inbound-abc");
        let proto = MiShareFileSendProtocol::decode(&bytes[..]).expect("protocol");
        assert_eq!(proto.tag, MISHARE_TAG_FILE_SEND_CANCEL);
        let cancel = MiShareFileSendCancel::decode(&proto.body[..]).expect("cancel body");
        assert_eq!(cancel.task_id, "inbound-abc");
        assert_eq!(cancel.request_id, 1);
    }

    #[test]
    fn cancel_registry_is_process_wide() {
        let transfer_id = "test-shared-cancel";
        assert!(!mishare_transfer_cancelled(transfer_id));
        request_mishare_cancel(transfer_id);
        assert!(mishare_transfer_cancelled(transfer_id));
        clear_mishare_cancel(transfer_id);
        assert!(!mishare_transfer_cancelled(transfer_id));
    }
}
