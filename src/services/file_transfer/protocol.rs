//! CrossFileShare (MiShare) Protobuf 协议消息与编解码器。
//!
//! 服务：`com.xiaomi.mirror:CrossFileShare`
//! 实现元数据协商、分块流式传输与传输确认。

use anyhow::{bail, Context, Result};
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

/// 小米互传外层协议包装（`com.miui.mishare.message.proto.FileSendProtocol`）。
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

/// 来自小米手机的入站文件发送请求（`tag = 1`）。
/// 还原自 `com.miui.mishare.message.proto.FileSendRequestOuterClass$FileSendRequest`。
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

/// `MiShareFileSendRequest` 中的单文件元数据（`FileSendRequest$FileInfo`）。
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

/// `MiShareFileInfo` 中的缩略图条目（`FileSendRequest$ThumbInfo`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareThumbInfo {
    #[prost(bytes = "vec", tag = "1")]
    pub thumb: Vec<u8>,
    #[prost(bool, tag = "2")]
    pub is_support: bool,
}

/// 入站文件发送请求的确认应答（`tag = 2`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendRequestResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub reject_reason: i32, // 0 = 同意
}

/// 取消请求（`tag = 3`，`FileSendCancel`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendCancel {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub cancel_reason: i32,
}

/// 取消应答（`tag = 4`，`FileSendCancelResponse`）。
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

/// 错误上报（`tag = 5`，`FileSendError`）。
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

/// 错误应答（`tag = 6`，`FileSendErrorResponse`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendErrorResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
}

/// 手机端发出的文件发送完成通知（`tag = 7`，`FileSendComplete`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendComplete {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub job_id: String,
}

/// 接收端发出的文件发送完成确认（`tag = 8`，`FileSendCompleteResponse`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareFileSendCompleteResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(string, tag = "3")]
    pub action: String,
}

/// 预检请求（`tag = 9`，`PreCheckMsgRequest`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiSharePreCheckMsgRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub content: String,
}

/// 预检应答（`tag = 10`，`PreCheckMsgResponse`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiSharePreCheckMsgResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub content: String,
}

/// 发送校验请求（`tag = 11`，`SendVerifyRequest`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareSendVerifyRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
}

/// 发送校验应答（`tag = 12`，`SendVerifyResponse`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareSendVerifyResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub task_id: String,
    #[prost(int32, tag = "3")]
    pub reject_reason: i32,
}

/// 基础通道协调请求（`tag = 13`，`BasicChannelRequest`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareBasicChannelRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub action: String,
    #[prost(int32, tag = "3")]
    pub error_code: i32,
}

/// 基础通道协调应答（`tag = 14`，`BasicChannelResponse`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareBasicChannelResponse {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
    #[prost(string, tag = "2")]
    pub action: String,
    #[prost(int32, tag = "3")]
    pub result: i32,
}

/// 后台等待通知（`tag = 15`，`BackgroundWaitRequest`）。
#[derive(Clone, PartialEq, Message)]
pub struct MiShareBackgroundWaitRequest {
    #[prost(int32, tag = "1")]
    pub request_id: i32,
}

/// 入站 `FileSendRequest`（`tag = 1`）的裁决结果。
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

/// MiShare 控制帧分发器查询的宿主策略。
///
/// APK 会按运行中的 `TaskSession` 限制这些路径：第二个并发任务以 `127` 拒绝，
/// PreCheck 反映当前环境，SendVerify 在接收前询问用户，`CancelResponse.session_count`
/// 上报剩余传输会话数。默认实现全部放行，对应始终就绪的 PC 接收端。
pub trait TransferPolicy: Send + Sync {
    fn decide_send_request(&self, request: &MiShareFileSendRequest) -> SendRequestDecision {
        let _ = request;
        SendRequestDecision::Accept
    }

    /// `PreCheckMsgResponse.content`：当 `request.content` 为 OneHop 预检 JSON
    /// （`R1/c.java:45-92`）时返回 `{"one_hop_version": 2, "<cmd>": "<params>"}`，否则原样回显。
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

    /// `SendVerifyResponse.reject_reason`：`0` 表示同意。
    fn send_verify(&self, verify: &MiShareSendVerifyRequest) -> i32 {
        let _ = verify;
        0
    }

    /// 取消后 `CancelResponse.session_count`（剩余传输会话数）。
    fn session_count(&self) -> i32 {
        0
    }

    /// `BackgroundWaitRequest`：发送端切入后台，延长其超时时间。
    fn background_wait(&self, request: &MiShareBackgroundWaitRequest) {
        let _ = request;
    }

    /// 对端上报的单文件传输失败通知。
    fn file_send_error(&self, error: &MiShareFileSendError) {
        let _ = error;
    }
}

/// 人工确认或明确同账号授权后的默认业务策略；本身不授予接收许可。
pub struct DefaultTransferPolicy;

impl TransferPolicy for DefaultTransferPolicy {}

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

/// 控制路由和数据线程共享所属实例的引擎及数据目录。
impl super::FileTransferEngine {
    /// 业务策略由文件传输实例持有，不与另一个宿主共享。
    pub fn install_transfer_policy(&self, policy: std::sync::Arc<dyn TransferPolicy>) {
        *self.transfer_policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    fn current_transfer_policy(&self) -> std::sync::Arc<dyn TransferPolicy> {
        self.transfer_policy.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn report_failure(
        &self,
        transfer_id: &str,
        file_name: &str,
        transferred_bytes: i64,
        total_bytes: i64,
        error: &str,
    ) {
        if !self.is_cancelled(transfer_id) {
            self.report_external_failure(
                transfer_id,
                file_name,
                transferred_bytes,
                total_bytes.max(1),
                error,
            );
        }
    }

    pub(crate) fn report_progress(
        &self,
        transfer_id: &str,
        file_name: &str,
        transferred_bytes: i64,
        total_bytes: i64,
        is_complete: bool,
    ) {
        if !self.is_cancelled(transfer_id) {
            self.report_external_progress(
                transfer_id,
                file_name,
                transferred_bytes,
                total_bytes.max(1),
                is_complete,
            );
        }
    }

}

/// 单条 Express 控制通道的分片缓冲；不同连接不得共享未完成的消息。
#[derive(Default)]
pub struct MishareControlSession {
    express_bytes: Vec<u8>,
    discarding: bool,
}

impl MishareControlSession {
    pub(crate) fn accept_fragment(&mut self, fragment: &TlvBytes) -> Option<Vec<u8>> {
        // 与 ExpressDataSocket 的单消息安全上限保持一致，超限消息一直丢弃到终止分片。
        if self.discarding
            || self.express_bytes.len().saturating_add(fragment.data.len()) > 16 * 1024 * 1024
        {
            self.express_bytes.clear();
            self.discarding = fragment.msg_type != 0;
            return None;
        }
        self.express_bytes.extend_from_slice(&fragment.data);
        if fragment.msg_type != 0 {
            return None;
        }
        Some(std::mem::take(&mut self.express_bytes))
    }

    /// 解码本通道的完整控制消息，继续沿用原有的账号认证与接收确认策略。
    pub fn handle(
        &mut self,
        context: &super::FileTransferEngine,
        plaintext: &[u8],
        authenticated_account: Option<&str>,
        mut alive: impl FnMut() -> bool,
    ) -> Option<Vec<u8>> {
        if let Ok(TlvExpressFrame::Bytes(tlv_bytes)) = TlvExpressFrame::decode(plaintext) {
            let version = tlv_bytes.version.max(1);
            let full_data = self.accept_fragment(&tlv_bytes)?;
            let inner_resp = try_handle_raw_mishare_protocol(
                context,
                &full_data,
                authenticated_account,
                None,
                &mut alive,
            )?;
            return Some(
                TlvExpressFrame::Bytes(TlvBytes {
                    version,
                    data: inner_resp,
                    msg_type: 0,
                })
                .encode(),
            );
        }
        try_handle_raw_mishare_protocol(context, plaintext, authenticated_account, None, &mut alive)
    }
}

/// 仅用于上游已完成重组的独立控制消息；流式接收应持有 `MishareControlSession`。
pub fn try_handle_mishare_control_frame_for_peer(
    context: &super::FileTransferEngine,
    plaintext: &[u8],
    authenticated_account: Option<&str>,
    alive: impl FnMut() -> bool,
) -> Option<Vec<u8>> {
    MishareControlSession::default().handle(context, plaintext, authenticated_account, alive)
}

/// Socket-Proxy 已重组控制帧，并在保活期间取得本次人工确认；复用该结果而非再次弹窗。
pub(crate) fn handle_mishare_control_frame_with_decision(
    context: &super::FileTransferEngine,
    plaintext: &[u8],
    authenticated_account: Option<&str>,
    decision: Option<bool>,
    mut alive: impl FnMut() -> bool,
) -> Option<Vec<u8>> {
    try_handle_raw_mishare_protocol(context, plaintext, authenticated_account, decision, &mut alive)
}

#[cfg(test)]
mod control_reassembly_tests {
    use super::*;

    #[test]
    fn existing_rejection_is_not_reopened_by_control_dispatch() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let directory =
            std::env::temp_dir().join(format!("mishare-decision-fixture-{}", uuid::Uuid::new_v4()));
        let engine = super::super::FileTransferEngine::new(&directory, &directory);
        let prompts = Arc::new(AtomicUsize::new(0));
        let counter = prompts.clone();
        engine.install_confirmation_handler(Arc::new(move |request| {
            counter.fetch_add(1, Ordering::Relaxed);
            request.reply.unwrap().decide(true);
        }));
        let request = MiShareFileSendRequest {
            request_id: 1,
            job_id: "fixture-job".into(),
            ..Default::default()
        };
        let frame = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            body: request.encode_to_vec(),
            version: 1,
        };
        let raw = handle_mishare_control_frame_with_decision(
            &engine,
            &frame.encode_to_vec(),
            None,
            Some(false),
            || true,
        )
        .unwrap();
        let reply = MiShareFileSendProtocol::decode(raw.as_slice()).unwrap();
        let response = MiShareFileSendRequestResponse::decode(reply.body.as_slice()).unwrap();
        assert_eq!(response.reject_reason, 1);
        assert_eq!(prompts.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn interleaved_connections_and_reconnect_do_not_share_fragments() {
        let mut first = MishareControlSession::default();
        let mut second = MishareControlSession::default();
        let fragment = |data: &[u8], msg_type| TlvBytes {
            version: 1,
            data: data.to_vec(),
            msg_type,
        };
        assert_eq!(first.accept_fragment(&fragment(b"A", 1)), None);
        assert_eq!(
            second.accept_fragment(&fragment(b"B", 0)),
            Some(b"B".to_vec())
        );
        assert_eq!(
            first.accept_fragment(&fragment(b"C", 0)),
            Some(b"AC".to_vec())
        );
        assert_eq!(first.accept_fragment(&fragment(b"D", 1)), None);
        drop(first);
        assert_eq!(
            MishareControlSession::default().accept_fragment(&fragment(b"E", 0)),
            Some(b"E".to_vec())
        );
    }

    #[test]
    fn oversized_fragment_does_not_poison_next_message() {
        let mut session = MishareControlSession::default();
        session.express_bytes.resize(16 * 1024 * 1024, 0);
        assert!(session
            .accept_fragment(&TlvBytes {
                version: 1,
                data: vec![1],
                msg_type: 1
            })
            .is_none());
        assert!(session
            .accept_fragment(&TlvBytes {
                version: 1,
                data: vec![2],
                msg_type: 0
            })
            .is_none());
        assert_eq!(
            session.accept_fragment(&TlvBytes {
                version: 1,
                data: vec![3],
                msg_type: 0
            }),
            Some(vec![3])
        );
    }
}

fn try_handle_raw_mishare_protocol(
    context: &super::FileTransferEngine,
    plaintext: &[u8],
    authenticated_account: Option<&str>,
    decision: Option<bool>,
    alive: &mut dyn FnMut() -> bool,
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
            let user_accepted = if !context.is_inbound_enabled() || !alive() {
                false
            } else {
                decision.unwrap_or_else(|| context.authorize_mishare_receive(
                    &file_name, file_size, sender_label, authenticated_account, &mut *alive,
                )) && alive() && context.is_inbound_enabled()
            };
            let reject_reason = if user_accepted {
                context.current_transfer_policy()
                    .decide_send_request(&req)
                    .reject_reason()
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
                    context.report_progress(&tid, fname, 0, f.size.max(1), false);
                }
                if req.file_info.is_empty() {
                    context.report_progress(&tid, &file_name, 0, file_size.max(1), false);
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
                session_count: context.current_transfer_policy().session_count(),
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
            context.current_transfer_policy().file_send_error(&err);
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
                content: context.current_transfer_policy().pre_check(&pre),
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
            let reject_reason = context.current_transfer_policy().send_verify(&verify);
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
            context.current_transfer_policy().background_wait(&wait);
            None
        }
        _ => None,
    }
}

// ============================================================================
// Native `libmiexpress-jni.so` (`ExpressChannelImpl`) TLV 与 Socket 线格式编解码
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

/// `TlvExpressFrame::TlvHandshake`（`tag = 1`，`0x10bcec`）。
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

/// `TlvExpressFrame::TlvBytes`（`tag = 2`，`0x10b450`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvBytes {
    pub version: i32,
    pub data: Vec<u8>,
    pub msg_type: i8,
}

/// `TlvExpressFrame::TlvStreamSnd`（`tag = 3`，`0x10be70`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamSnd {
    pub version: i32,
    pub stream_id: i32,
    pub content_length: i64,
    pub header: Vec<u8>,
    pub filename: String,
    pub sha256: String,
}

/// `TlvExpressFrame::TlvStreamRcvBegin`（`tag = 4`，`0x10b504`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamRcvBegin {
    pub version: i32,
    pub stream_id: i32,
    pub status: i32,
}

/// `TlvExpressFrame::TlvStreamRcvEnd`（`tag = 5`，`0x10b5bc`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamRcvEnd {
    pub version: i32,
    pub stream_id: i32,
    pub status: i32,
}

/// `TlvExpressFrame::TlvStreamlet`（`tag = 0x0100`，`0x10bf88`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamlet {
    pub data: Vec<u8>,
    pub stream_id: i32,
    pub offset: i64,
    pub state: i32,
}

/// 根级 `miexpress::channel::proto::TlvExpressFrame`（tag 为 `-1` 的 `TlvOneOfNodes`）。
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
            bail!(
                "TLV node payload length {len} exceeds remaining {}",
                self.remaining()
            );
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
    /// 序列化为与 `libmiexpress-jni.so` 一致的 `TlvExpressFrame` 线格式字节。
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
        write_tlv_header(
            &mut branch_node,
            TLV_TYPE_NODES,
            branch_tag,
            branch_children.len(),
        );
        branch_node.extend_from_slice(&branch_children);

        let root_data_len = 2 + branch_node.len();
        let mut out = Vec::with_capacity(8 + root_data_len);
        write_tlv_header(&mut out, TLV_TYPE_ONEOF_NODES, -1, root_data_len);
        out.extend_from_slice(&branch_tag.to_be_bytes());
        out.extend_from_slice(&branch_node);
        out
    }

    /// 从 `libmiexpress-jni.so` 的 `TlvExpressFrame` 线格式字节反序列化。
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

/// 将 `TlvExpressFrame` 编码为 20 字节头的 `ExpressDataSocket` 数据包（头长 `0x14`、魔数 `0x7663`）；
/// 提供 `key` 时使用 AES-128-GCM 加密（`ExpressDataSocket::EncProc` @ `0x11e964`）。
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
        let cipher =
            Aes128Gcm::new_from_slice(k).map_err(|_| anyhow::anyhow!("invalid AES-128 key"))?;
        let ciphertext = cipher
            .encrypt(
                &Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"),
                raw_tlv.as_slice(),
            )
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
        let k =
            key.context("ExpressDataSocket frame is encrypted but no AES-128 key was supplied")?;
        let cipher =
            Aes128Gcm::new_from_slice(k).map_err(|_| anyhow::anyhow!("invalid AES-128 key"))?;
        let plaintext = cipher
            .decrypt(
                &Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"),
                body,
            )
            .map_err(|_| anyhow::anyhow!("ExpressDataSocket AES-128-GCM decryption failed"))?;
        TlvExpressFrame::decode(&plaintext)
    } else {
        TlvExpressFrame::decode(body)
    }
}

/// 向 Tokio 流异步写入 `ExpressDataSocket` 帧。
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

/// 从 Tokio 流异步读取 `ExpressDataSocket` 帧。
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
        encode_mishare_cancel_frame, MiShareFileSendCancel, MiShareFileSendProtocol,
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
    fn cancel_registry_is_owned_by_transfer_engine() {
        let directory = std::env::temp_dir().join(format!("cancel-fixture-{}", uuid::Uuid::new_v4()));
        let first = super::super::FileTransferEngine::new(directory.join("a/downloads"), &directory.join("a"));
        let second = super::super::FileTransferEngine::new(directory.join("b/downloads"), &directory.join("b"));
        let transfer_id = "fixture-cancel";
        assert!(!first.is_cancelled(transfer_id));
        first.request_cancel(transfer_id);
        assert!(first.is_cancelled(transfer_id));
        assert!(!second.is_cancelled(transfer_id));
        second.request_cancel(transfer_id);
        first.clear_cancel(transfer_id);
        assert!(!first.is_cancelled(transfer_id));
        assert!(second.is_cancelled(transfer_id));
        let _ = std::fs::remove_dir_all(directory);
    }
}
