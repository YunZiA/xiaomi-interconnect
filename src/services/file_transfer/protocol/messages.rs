//! MiShare Protobuf 控制信封与消息模型，不涉及传输状态或宿主确认。

use prost::Message;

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

/// 专享单任务加密通道上对端 `FileSendRequestResponse`（`tag = 2`）的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiShareSendRequestReply {
    /// 对端同意接收（`reject_reason == 0`）；若对端返回非空 `task_id`，保留用于后续完成确认比对。
    Accepted { peer_task_id: Option<String> },
    /// 对端明确拒绝接收，携带协议拒绝码（如 `1` 拒绝、`5` 超时、`127` 忙）。
    Rejected(i32),
}

/// 统一裁决出站 `FileSendRequestResponse`（`tag = 2`）。
///
/// 每次出站互传都运行在独立认证、单任务的加密通道上；真实 HyperOS 的 `FileSendRequestResponse`
/// 可能省略 `task_id`/`request_id` 或填写接收端自行分配的 `task_id`，不能强制要求回显
/// `request_id == 1 && task_id == job_id`，必须以 `reject_reason` 为准并记录对端实际字段值。
pub fn evaluate_mishare_send_request_response(
    transfer_id: &str,
    response: &MiShareFileSendRequestResponse,
) -> MiShareSendRequestReply {
    tracing::info!(
        %transfer_id,
        response_request_id = response.request_id,
        response_task_id = %response.task_id,
        reject_reason = response.reject_reason,
        "收到对端 MiShare FileSendRequestResponse"
    );
    if response.reject_reason != 0 {
        return MiShareSendRequestReply::Rejected(response.reject_reason);
    }
    let peer_task_id = (!response.task_id.is_empty()).then(|| response.task_id.clone());
    MiShareSendRequestReply::Accepted { peer_task_id }
}

/// 统一校验出站 `FileSendCompleteResponse`（`tag = 8`）。
///
/// 允许对端省略 `task_id`、回显发送端 `transfer_id`，或沿用 `FileSendRequestResponse` 确立的
/// `peer_task_id`；若此前已确立非空 `peer_task_id`，而完成应答携带了互不匹配的另一非空任务 ID，
/// 则拒绝视为本次任务完成确认。
pub fn validate_mishare_complete_response(
    transfer_id: &str,
    peer_task_id: Option<&str>,
    confirmation: &MiShareFileSendCompleteResponse,
) -> anyhow::Result<()> {
    tracing::info!(
        %transfer_id,
        response_request_id = confirmation.request_id,
        response_task_id = %confirmation.task_id,
        action = %confirmation.action,
        "收到对端 MiShare FileSendCompleteResponse"
    );
    let matches = confirmation.task_id.is_empty()
        || confirmation.task_id == transfer_id
        || peer_task_id.is_none()
        || peer_task_id == Some(confirmation.task_id.as_str());
    if !matches {
        tracing::warn!(
            %transfer_id,
            ?peer_task_id,
            actual_task_id = %confirmation.task_id,
            "MiShare FileSendCompleteResponse 任务标识与当前会话冲突"
        );
        anyhow::bail!(
            "互传完成确认与本次任务不匹配 (expected={}, peer_task_id={:?}, actual={})",
            transfer_id,
            peer_task_id,
            confirmation.task_id
        );
    }
    Ok(())
}

/// 判断 MiShare BLE GATT 通知流关闭时是否可以把本次任务视为完成。
///
/// 手机端的官方互传实现可能在发送完整文件流的终止帧后直接释放 GATT，
/// 不再发送独立的流确认或 `FileSendCompleteResponse`。只有本端已写出完整
/// 文件流终止帧且没有本地取消时才允许收尾，避免把中途断开的传输误判为成功。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GattCloseCompletion {
    /// 手机已经确认文件流，并且本端已经发送业务完成帧。
    PeerConfirmed,
    /// 本端已经发送完整文件流终止帧，手机以关闭 GATT 表示完成。
    TerminalFrameSent,
}

pub fn mishare_gatt_close_completion(
    stream_finished: bool,
    stream_acked_by_phone: bool,
    complete_sent: bool,
    locally_cancelled: bool,
) -> Option<GattCloseCompletion> {
    if locally_cancelled || !stream_finished {
        return None;
    }
    if stream_acked_by_phone && complete_sent {
        Some(GattCloseCompletion::PeerConfirmed)
    } else {
        Some(GattCloseCompletion::TerminalFrameSent)
    }
}

/// 判断在已收到对端文件流完成确认（`Packet::FromFile state=3` / `STREAM_RCV_END(0)`）之后，
/// 底层传输 I/O 错误是否属于对端直接关闭连接（不包含本地取消或运行代次停止）。
pub fn is_peer_closed_after_stream_ack(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
            matches!(
                io_err.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            )
        })
    })
}

/// 结合底层错误与流关闭原因，严格判定文件流完成确认之后是否属于「对端主动关闭」。
///
/// 本地取消、运行代次停止（账号切换/退出）、服务停用、路由替换或本地关闭均返回 `false`，
/// 防止本地中断被误判为传输成功。
pub fn is_peer_closed_stream_after_ack(
    error: &anyhow::Error,
    close_reason: Option<interconnect_core::sdk::CloseReason>,
    locally_cancelled: bool,
) -> bool {
    if locally_cancelled {
        return false;
    }
    if is_peer_closed_after_stream_ack(error) {
        return true;
    }
    error.is::<interconnect_core::sdk::ChannelStreamCancelled>()
        && close_reason == Some(interconnect_core::sdk::CloseReason::PeerClosed)
}

#[cfg(test)]
mod outbound_response_tests {
    use super::*;

    #[test]
    fn evaluate_send_request_response_accepts_echoed_empty_and_peer_assigned_ids() {
        assert_eq!(
            evaluate_mishare_send_request_response(
                "fixture-job",
                &MiShareFileSendRequestResponse {
                    request_id: 1,
                    task_id: "fixture-job".into(),
                    reject_reason: 0,
                },
            ),
            MiShareSendRequestReply::Accepted {
                peer_task_id: Some("fixture-job".into()),
            }
        );
        assert_eq!(
            evaluate_mishare_send_request_response(
                "fixture-job",
                &MiShareFileSendRequestResponse {
                    request_id: 0,
                    task_id: String::new(),
                    reject_reason: 0,
                },
            ),
            MiShareSendRequestReply::Accepted { peer_task_id: None }
        );
        assert_eq!(
            evaluate_mishare_send_request_response(
                "fixture-job",
                &MiShareFileSendRequestResponse {
                    request_id: 7,
                    task_id: "peer-task-42".into(),
                    reject_reason: 0,
                },
            ),
            MiShareSendRequestReply::Accepted {
                peer_task_id: Some("peer-task-42".into()),
            }
        );
    }

    #[test]
    fn evaluate_send_request_response_reports_rejection_even_when_task_id_is_empty() {
        assert_eq!(
            evaluate_mishare_send_request_response(
                "fixture-job",
                &MiShareFileSendRequestResponse {
                    request_id: 0,
                    task_id: String::new(),
                    reject_reason: 1,
                },
            ),
            MiShareSendRequestReply::Rejected(1)
        );
    }

    #[test]
    fn validate_complete_response_allows_consistent_ids_and_rejects_contradiction() {
        let ok_cases = [
            (Some("fixture-job"), ""),
            (Some("fixture-job"), "fixture-job"),
            (Some("peer-task-42"), "peer-task-42"),
            (Some("peer-task-42"), "fixture-job"),
            (None, "peer-task-42"),
            (None, ""),
        ];
        for (peer_task_id, actual_task_id) in ok_cases {
            let resp = MiShareFileSendCompleteResponse {
                request_id: 0,
                task_id: actual_task_id.into(),
                action: String::new(),
            };
            assert!(
                validate_mishare_complete_response("fixture-job", peer_task_id, &resp).is_ok(),
                "expected Ok for peer_task_id={peer_task_id:?}, actual={actual_task_id}"
            );
        }

        let contradictory = MiShareFileSendCompleteResponse {
            request_id: 1,
            task_id: "fixture-other-job".into(),
            action: String::new(),
        };
        assert!(
            validate_mishare_complete_response(
                "fixture-job",
                Some("fixture-job"),
                &contradictory,
            )
            .is_err()
        );
    }

    #[test]
    fn peer_closed_after_stream_ack_never_treats_local_cancellation_or_stop_as_peer_close() {
        use interconnect_core::sdk::{ChannelStreamCancelled, CloseReason};

        let cancelled_err: anyhow::Error = ChannelStreamCancelled.into();
        assert!(!is_peer_closed_after_stream_ack(&cancelled_err));
        assert!(is_peer_closed_stream_after_ack(
            &cancelled_err,
            Some(CloseReason::PeerClosed),
            false,
        ));
        assert!(!is_peer_closed_stream_after_ack(
            &cancelled_err,
            Some(CloseReason::PeerClosed),
            true,
        ));
        for non_peer in [
            None,
            Some(CloseReason::GenerationStopped),
            Some(CloseReason::LocalClosed),
            Some(CloseReason::ServiceDisabled),
            Some(CloseReason::Replaced),
            Some(CloseReason::TransportError),
        ] {
            assert!(
                !is_peer_closed_stream_after_ack(&cancelled_err, non_peer, false),
                "non-peer close reason {non_peer:?} must not be treated as peer close"
            );
        }

        let reset_err: anyhow::Error = std::io::Error::from(std::io::ErrorKind::ConnectionReset).into();
        assert!(is_peer_closed_after_stream_ack(&reset_err));
        assert!(is_peer_closed_stream_after_ack(&reset_err, None, false));
        assert!(!is_peer_closed_stream_after_ack(&reset_err, None, true));
    }

    #[test]
    fn gatt_close_after_terminal_frame_is_a_success_boundary() {
        assert_eq!(
            mishare_gatt_close_completion(true, true, true, false),
            Some(GattCloseCompletion::PeerConfirmed)
        );
        assert_eq!(
            mishare_gatt_close_completion(true, false, false, false),
            Some(GattCloseCompletion::TerminalFrameSent)
        );
        assert_eq!(
            mishare_gatt_close_completion(true, false, true, false),
            Some(GattCloseCompletion::TerminalFrameSent)
        );
        assert_eq!(mishare_gatt_close_completion(false, true, true, false), None);
        assert_eq!(mishare_gatt_close_completion(true, true, true, true), None);
    }
}
