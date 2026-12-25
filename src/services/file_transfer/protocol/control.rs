//! MiShare 控制消息重组与业务分发：接收许可、会话裁决及进度通知由所属传输实例处理。

use super::express::{TlvBytes, TlvExpressFrame};
use super::messages::*;
use crate::services::file_transfer::FileTransferEngine;
use prost::Message;
use crate::continuity::channel_rpc::{EncryptedChannelStream, unwrap_packet_bytes};

/// 等待审批或操作 TCP 时推进加密控制流。单分片的取消和错误要立即中止数据操作，
/// 不消费排队的帧，以免提前取走下一条流许可或任务完成通知。
pub(crate) fn socket_confirmation_alive(stream: &mut EncryptedChannelStream<'_>) -> bool {
    stream.inspect_pending_control(|packet| {
        let Ok(payload) = unwrap_packet_bytes(packet) else { return true; };
        let message = match TlvExpressFrame::decode(payload) {
            Ok(TlvExpressFrame::Bytes(bytes)) if bytes.msg_type == 0 => {
                MiShareFileSendProtocol::decode(bytes.data.as_slice())
            }
            Ok(_) => return true,
            Err(_) => MiShareFileSendProtocol::decode(payload),
        };
        !message.is_ok_and(|proto| {
            matches!(proto.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR)
        })
    }).unwrap_or(false)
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

/// 控制路由和数据线程共享所属实例的引擎及数据目录。
impl FileTransferEngine {
    /// 业务策略由文件传输实例持有，不与另一个宿主共享。
    pub fn install_transfer_policy(&self, policy: std::sync::Arc<dyn TransferPolicy>) {
        match interconnect_core::sdk::util::lock_policy::write_required(&self.transfer_policy, "互传控制策略") {
            Ok(mut slot) => *slot = policy,
            Err(error) => tracing::warn!(%error, "拒绝替换互传控制策略"),
        }
    }

    fn current_transfer_policy(&self) -> Option<std::sync::Arc<dyn TransferPolicy>> {
        interconnect_core::sdk::util::lock_policy::read_required(&self.transfer_policy, "互传控制策略").ok().map(|slot| slot.clone())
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

impl MiShareFileSendRequest {
    /// 兼容通道沿用旧任务键，便于控制帧与独立数据通道找到同一条记录。
    pub(in crate::services::file_transfer) fn legacy_progress_id(&self) -> String {
        if self.job_id.is_empty() {
            format!("inbound-{}", self.request_id)
        } else if self.job_id.starts_with("inbound-") {
            self.job_id.clone()
        } else {
            format!("inbound-{}", self.job_id)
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
        context: &FileTransferEngine,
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
    context: &FileTransferEngine,
    plaintext: &[u8],
    authenticated_account: Option<&str>,
    alive: impl FnMut() -> bool,
) -> Option<Vec<u8>> {
    MishareControlSession::default().handle(context, plaintext, authenticated_account, alive)
}

/// Socket-Proxy 已在保活期间取得本次接收决定。随决定传入本地进度标识，回复仍回显对端任务号。
pub(crate) fn handle_mishare_control_frame_with_decision(
    context: &FileTransferEngine,
    plaintext: &[u8],
    authenticated_account: Option<&str>,
    decision: Option<(bool, &str)>,
    mut alive: impl FnMut() -> bool,
) -> Option<Vec<u8>> {
    try_handle_raw_mishare_protocol(
        context,
        plaintext,
        authenticated_account,
        decision,
        &mut alive,
    )
}

#[cfg(test)]
mod control_reassembly_tests {
    use super::*;

    #[test]
    fn poisoned_transfer_policy_does_not_approve_send_verify() {
        let directory = std::env::temp_dir().join(format!("mishare-policy-fixture-{}", uuid::Uuid::new_v4()));
        let engine = FileTransferEngine::new(&directory, &directory);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = engine.transfer_policy.write().unwrap();
            panic!("模拟互传策略更新中断");
        })).is_err());
        let request = MiShareFileSendProtocol {
            tag: MISHARE_TAG_SEND_VERIFY_REQUEST,
            body: MiShareSendVerifyRequest { request_id: 1, task_id: "fixture-task".into() }.encode_to_vec(),
            version: 1,
        }.encode_to_vec();
        assert!(handle_mishare_control_frame_with_decision(&engine, &request, None, None, || true).is_none());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn existing_rejection_is_not_reopened_by_control_dispatch() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let directory =
            std::env::temp_dir().join(format!("mishare-decision-fixture-{}", uuid::Uuid::new_v4()));
        let engine = FileTransferEngine::new(&directory, &directory);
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
            Some((false, "fixture-progress")),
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
        assert!(
            session
                .accept_fragment(&TlvBytes {
                    version: 1,
                    data: vec![1],
                    msg_type: 1
                })
                .is_none()
        );
        assert!(
            session
                .accept_fragment(&TlvBytes {
                    version: 1,
                    data: vec![2],
                    msg_type: 0
                })
                .is_none()
        );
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
    context: &FileTransferEngine,
    plaintext: &[u8],
    authenticated_account: Option<&str>,
    decision: Option<(bool, &str)>,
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
                decision.map(|(accepted, _)| accepted).unwrap_or_else(|| {
                    context.authorize_mishare_receive(
                        &file_name,
                        file_size,
                        sender_label,
                        authenticated_account,
                        &mut *alive,
                    )
                }) && alive()
                    && context.is_inbound_enabled()
            };
            let reject_reason = if user_accepted {
                context
                    .current_transfer_policy()?
                    .decide_send_request(&req)
                    .reject_reason()
            } else {
                1
            };
            if reject_reason == 0 {
                let tid = decision.map(|(_, id)| id.to_owned()).unwrap_or_else(|| req.legacy_progress_id());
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
                session_count: context.current_transfer_policy()?.session_count(),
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
            context.current_transfer_policy()?.file_send_error(&err);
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
                content: context.current_transfer_policy()?.pre_check(&pre),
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
            let reject_reason = context.current_transfer_policy()?.send_verify(&verify);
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
            context.current_transfer_policy()?.background_wait(&wait);
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;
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
        let directory =
            std::env::temp_dir().join(format!("cancel-fixture-{}", uuid::Uuid::new_v4()));
        let first = FileTransferEngine::new(directory.join("a/downloads"), &directory.join("a"));
        let second = FileTransferEngine::new(directory.join("b/downloads"), &directory.join("b"));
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
