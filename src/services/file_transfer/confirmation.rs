//! 传输确认端口。宿主显式注册处理器；没有处理器、断开和超时一律拒绝。

use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(crate) struct ConfirmationReply(Arc<Mutex<ReplyState>>);

struct ReplyState {
    sender: Option<mpsc::Sender<bool>>,
    deadline: Instant,
}

impl ConfirmationReply {
    /// 每次请求只能完成一次；接收端离开后迟到的同意不会生效。
    pub(crate) fn decide(&self, accepted: bool) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let sender = state.sender.take();
        Instant::now() < state.deadline && sender.is_some_and(|tx| tx.send(accepted).is_ok())
    }
}

pub(crate) struct ReceivePrompt {
    pub(crate) file_name: String,
    pub(crate) file_size: u64,
    pub(crate) sender_name: String,
    pub(crate) reply: Option<ConfirmationReply>,
}

type Handler = dyn Fn(ReceivePrompt) + Send + Sync;

/// 宿主对已认证的同账号发送方明确授权。未配置时只允许人工确认。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SameAccountReceivePolicy {
    Reject,
    Prompt,
    Accept,
}

type SameAccountPolicy = dyn Fn(&str) -> SameAccountReceivePolicy + Send + Sync;

#[derive(Default)]
pub(super) struct ConfirmationPort {
    handler: RwLock<Option<Arc<Handler>>>,
    same_account: RwLock<Option<Arc<SameAccountPolicy>>>,
}

fn prompt(
    file_name: &str,
    file_size: i64,
    sender_name: &str,
    reply: Option<ConfirmationReply>,
) -> ReceivePrompt {
    ReceivePrompt {
        file_name: file_name.to_string(),
        file_size: file_size.max(0) as u64,
        sender_name: if sender_name.trim().is_empty() {
            "小米设备".into()
        } else {
            sender_name.trim().into()
        },
        reply,
    }
}

fn confirm(
    handler: Option<&(dyn Fn(ReceivePrompt) + Send + Sync + '_)>,
    file_name: &str,
    file_size: i64,
    sender_name: &str,
    timeout: Duration,
    mut pump: impl FnMut() -> bool,
) -> bool {
    let Some(handler) = handler else {
        return false;
    };
    if !pump() {
        return false;
    }
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + timeout;
    handler(prompt(
        file_name,
        file_size,
        sender_name,
        Some(ConfirmationReply(Arc::new(Mutex::new(ReplyState {
            sender: Some(tx),
            deadline,
        })))),
    ));
    loop {
        if !pump() {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        match rx.recv_timeout(remaining.min(Duration::from_millis(30))) {
            Ok(accepted) => return accepted && pump() && Instant::now() < deadline,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
}

impl super::FileTransferEngine {
    pub(crate) fn install_confirmation_handler(&self, handler: Arc<Handler>) {
        *self
            .confirmation
            .handler
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    pub(crate) fn install_same_account_receive_policy(&self, policy: Arc<SameAccountPolicy>) {
        *self
            .confirmation
            .same_account
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(policy);
    }

    /// 已验证账号由逻辑会话提供；没有身份凭据的直连只能走人工确认。
    /// pump 返回 false（连接关闭、代次失效或业务禁用）时拒绝，不等待迟到应答。
    pub(crate) fn authorize_mishare_receive(
        &self,
        file_name: &str,
        file_size: i64,
        sender_name: &str,
        authenticated_account: Option<&str>,
        mut pump: impl FnMut() -> bool,
    ) -> bool {
        let mut alive = || self.is_inbound_enabled() && pump();
        if !alive() {
            return false;
        }
        let handler = self
            .confirmation
            .handler
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(handler) = handler else {
            return false;
        };
        let policy = self
            .confirmation
            .same_account
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let decision = || match (authenticated_account, policy.as_ref()) {
            (Some(account), Some(policy)) => policy(account),
            _ => SameAccountReceivePolicy::Prompt,
        };
        match decision() {
            SameAccountReceivePolicy::Reject => false,
            SameAccountReceivePolicy::Accept => {
                handler(prompt(file_name, file_size, sender_name, None));
                alive() && decision() == SameAccountReceivePolicy::Accept
            }
            SameAccountReceivePolicy::Prompt => confirm(
                Some(handler.as_ref()),
                file_name,
                file_size,
                sender_name,
                Duration::from_secs(28),
                || alive() && decision() != SameAccountReceivePolicy::Reject,
            ),
        }
    }

    pub fn prompt_mishare_inbound_confirmation(
        &self,
        file_name: &str,
        file_size: i64,
        sender_name: &str,
    ) -> bool {
        self.prompt_mishare_inbound_confirmation_with_pump(
            file_name,
            file_size,
            sender_name,
            || true,
        )
    }

    pub fn prompt_mishare_inbound_confirmation_with_pump(
        &self,
        file_name: &str,
        file_size: i64,
        sender_name: &str,
        pump: impl FnMut() -> bool,
    ) -> bool {
        self.authorize_mishare_receive(file_name, file_size, sender_name, None, pump)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_handler_is_owned_by_transfer_engine() {
        let root = std::env::temp_dir().join(format!("confirm-fixture-{}", uuid::Uuid::new_v4()));
        let first =
            super::super::FileTransferEngine::new(root.join("a/downloads"), &root.join("a"));
        let second =
            super::super::FileTransferEngine::new(root.join("b/downloads"), &root.join("b"));
        first.install_confirmation_handler(Arc::new(|request| {
            request.reply.unwrap().decide(true);
        }));
        assert!(first.prompt_mishare_inbound_confirmation("fixture", 1, "peer"));
        assert!(!second.prompt_mishare_inbound_confirmation("fixture", 1, "peer"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn confirmation_fails_closed_without_handler_or_reply() {
        assert!(!confirm(
            None,
            "fixture",
            1,
            "peer",
            Duration::from_millis(10),
            || true
        ));
        assert!(!confirm(
            Some(&|_| {}),
            "fixture",
            1,
            "peer",
            Duration::from_millis(10),
            || true
        ));
        assert!(confirm(
            Some(&|r| {
                r.reply.unwrap().decide(true);
            }),
            "fixture",
            1,
            "peer",
            Duration::from_millis(10),
            || true
        ));
    }

    #[test]
    fn late_confirmation_cannot_release_an_expired_request() {
        let retained = Mutex::new(None);
        let handler = |r: ReceivePrompt| {
            *retained.lock().unwrap() = r.reply;
        };
        let mut pumps = 0;
        assert!(!confirm(
            Some(&handler),
            "fixture",
            1,
            "peer",
            Duration::from_millis(10),
            || {
                pumps += 1;
                true
            }
        ));
        assert!(pumps > 0);
        assert!(!retained.into_inner().unwrap().unwrap().decide(true));
    }

    #[test]
    fn connection_closed_during_confirmation_rejects_even_a_queued_yes() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let open = AtomicBool::new(true);
        let handler = |request: ReceivePrompt| {
            request.reply.unwrap().decide(true);
            open.store(false, Ordering::Release);
        };
        assert!(!confirm(
            Some(&handler),
            "fixture",
            1,
            "peer",
            Duration::from_secs(1),
            || open.load(Ordering::Acquire),
        ));
    }

    #[test]
    fn a_late_yes_is_rejected_even_when_the_handler_has_not_returned() {
        let handler = |request: ReceivePrompt| {
            std::thread::sleep(Duration::from_millis(30));
            assert!(!request.reply.unwrap().decide(true));
        };
        assert!(!confirm(
            Some(&handler),
            "fixture",
            1,
            "peer",
            Duration::from_millis(5),
            || true
        ));
    }

    #[test]
    fn auto_accept_requires_current_authenticated_account_and_host_policy_and_handler() {
        let root =
            std::env::temp_dir().join(format!("confirm-policy-fixture-{}", uuid::Uuid::new_v4()));
        let engine = super::super::FileTransferEngine::new(&root, &root);
        engine.install_same_account_receive_policy(Arc::new(|account| {
            if account == "fixture-account" {
                SameAccountReceivePolicy::Accept
            } else {
                SameAccountReceivePolicy::Reject
            }
        }));
        assert!(!engine.authorize_mishare_receive(
            "fixture",
            1,
            "peer",
            Some("fixture-account"),
            || true
        ));
        let notices = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = notices.clone();
        engine.install_confirmation_handler(Arc::new(move |prompt| {
            if let Some(reply) = prompt.reply {
                reply.decide(false);
            } else {
                requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }));
        assert!(engine.authorize_mishare_receive(
            "fixture",
            1,
            "peer",
            Some("fixture-account"),
            || true
        ));
        assert!(!engine.authorize_mishare_receive(
            "fixture",
            1,
            "peer",
            Some("other-account"),
            || true
        ));
        assert!(!engine.authorize_mishare_receive("fixture", 1, "peer", None, || true));
        engine.set_inbound_enabled(false);
        assert!(!engine.authorize_mishare_receive(
            "fixture",
            1,
            "peer",
            Some("fixture-account"),
            || true
        ));
        assert_eq!(notices.load(std::sync::atomic::Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(root);
    }
}
