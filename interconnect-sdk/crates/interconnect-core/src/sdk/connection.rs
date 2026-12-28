//! 主动连接任务的独立状态。任务绑定实际介质和运行代次，不使用设备发现快照推断连接结果。

use crate::{
    domain::{channel::MediumKind, peer::PeerIdentity},
    driver_api::StopToken,
    errors::{SdkError, SdkErrorCode},
    util::state_watch::StateWatch,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionTaskState {
    Connecting,
    Authenticating,
    Authenticated,
    Initializing,
    Ready,
    Failed,
    Cancelled,
    Closed,
}

impl ConnectionTaskState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled | Self::Closed)
    }
}

#[derive(Debug, Clone)]
pub struct ConnectionFailure {
    pub stage: ConnectionTaskState,
    pub code: SdkErrorCode,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct ConnectionSnapshot {
    pub id: ConnectionId,
    pub generation: u64,
    pub medium: MediumKind,
    pub state: ConnectionTaskState,
    pub revision: u64,
    /// 仅在协议认证并通过宿主准入后才提供实际对端身份。
    pub peer: Option<PeerIdentity>,
    pub failure: Option<ConnectionFailure>,
    pub was_ready: bool,
}

#[derive(Clone)]
pub struct ConnectionTask {
    state: Arc<StateWatch<ConnectionSnapshot>>,
    stop: StopToken,
}

impl std::fmt::Debug for ConnectionTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.snapshot().fmt(f)
    }
}

impl ConnectionTask {
    pub(crate) fn new(generation: u64, medium: MediumKind, parent: &StopToken) -> Self {
        Self {
            state: Arc::new(StateWatch::new(ConnectionSnapshot {
                id: ConnectionId(NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed)),
                generation,
                medium,
                state: ConnectionTaskState::Connecting,
                revision: 0,
                peer: None,
                failure: None,
                was_ready: false,
            })),
            stop: parent.child(),
        }
    }
    pub fn snapshot(&self) -> ConnectionSnapshot {
        self.state.snapshot()
    }
    pub fn wait_ready(&self, timeout: Duration) -> ConnectionSnapshot {
        self.state.wait_until(timeout, |s| {
            s.state == ConnectionTaskState::Ready || s.state.is_terminal()
        })
    }
    /// 等待指定版本之后的变化；超时返回当前快照。
    pub fn wait_for_change(&self, revision: u64, timeout: Duration) -> ConnectionSnapshot {
        self.state
            .wait_until(timeout, |s| s.revision != revision || s.state.is_terminal())
    }
    /// 取消尚未就绪的本次连接，不撤销其他连接或已就绪的会话。
    pub fn cancel(&self) -> bool {
        self.state.update(|s| {
            if s.state.is_terminal() || s.was_ready {
                return false;
            }
            self.stop.signal_stop();
            let stage = s.state;
            s.state = ConnectionTaskState::Cancelled;
            s.revision += 1;
            s.failure = Some(ConnectionFailure {
                stage,
                code: SdkErrorCode::Cancelled,
                detail: "连接任务已取消".into(),
            });
            true
        })
    }
    /// 请求关闭本连接任务（兼容尚未就绪与已就绪会话），供宿主在介质切换或让路时释放底层链路。
    pub fn close(&self) -> bool {
        self.state.update(|s| {
            if s.state.is_terminal() || self.stop.is_stopped() {
                return false;
            }
            self.stop.signal_stop();
            true
        })
    }
    pub(crate) fn stop_token(&self) -> StopToken {
        self.stop.clone()
    }
    pub(crate) fn authenticating(&self) {
        self.state.update(|s| {
            if !self.stop.is_stopped() && s.state == ConnectionTaskState::Connecting {
                s.state = ConnectionTaskState::Authenticating;
                s.revision += 1;
            }
        });
    }
    pub(crate) fn authenticated(&self, peer: &PeerIdentity) {
        self.state.update(|s| {
            if !self.stop.is_stopped() && s.state == ConnectionTaskState::Authenticating {
                s.peer = Some(peer.clone());
                s.state = ConnectionTaskState::Authenticated;
                s.revision += 1;
            }
        });
    }
    pub(crate) fn initializing(&self) {
        self.state.update(|s| {
            if !self.stop.is_stopped() && s.state == ConnectionTaskState::Authenticated {
                s.state = ConnectionTaskState::Initializing;
                s.revision += 1;
            }
        });
    }
    /// 与任务取消互斥。回调须在唤醒 Ready 等待者前完成邮箱注册和引擎就绪快照更新。
    pub(crate) fn commit_ready<T>(
        &self,
        commit: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.state.update(|s| {
            self.stop.check()?;
            anyhow::ensure!(
                s.state == ConnectionTaskState::Initializing,
                "连接任务未完成认证初始化"
            );
            let result = commit()?;
            s.state = ConnectionTaskState::Ready;
            s.was_ready = true;
            s.revision += 1;
            Ok(result)
        })
    }
    pub(crate) fn finish(&self, result: &anyhow::Result<()>) {
        self.state.update(|s| {
            if s.state.is_terminal() {
                return;
            }
            let stage = s.state;
            let stopped = self.stop.is_stopped();
            let code = if stopped {
                SdkErrorCode::Cancelled
            } else if stage == ConnectionTaskState::Authenticating {
                SdkErrorCode::AuthenticationFailed
            } else {
                SdkErrorCode::Transport
            };
            let failure = result.as_ref().err().map(|e| ConnectionFailure {
                stage,
                code: if stopped {
                    code
                } else {
                    SdkError::classify(e).unwrap_or(code)
                },
                detail: format!("{e:#}"),
            });
            s.state = if s.was_ready {
                ConnectionTaskState::Closed
            } else if stopped {
                ConnectionTaskState::Cancelled
            } else {
                ConnectionTaskState::Failed
            };
            s.revision += 1;
            s.failure = failure.or_else(|| {
                (stopped || !s.was_ready).then(|| ConnectionFailure {
                    stage,
                    code,
                    detail: if stopped {
                        "连接所属代次已停止".into()
                    } else {
                        "连接在就绪前结束".into()
                    },
                })
            });
        });
    }
}

/// 工作者异常退出时也结算任务；不允许句柄永久停留在连接中。
pub(super) struct ConnectionWorker(pub ConnectionTask);

impl Drop for ConnectionWorker {
    fn drop(&mut self) {
        self.0.finish(&Err(anyhow::anyhow!("连接工作者退出")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_instance_scoped_and_late_success_cannot_win() {
        let parent = StopToken::default();
        let task = ConnectionTask::new(1, MediumKind::Wlan, &parent);
        let other = ConnectionTask::new(1, MediumKind::Ble, &parent);
        task.authenticating();
        assert!(task.cancel());
        let fixture =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        task.authenticated(&fixture);
        task.initializing();
        assert!(task.commit_ready(|| Ok(())).is_err());
        let snapshot = task.wait_ready(Duration::ZERO);
        assert_eq!(snapshot.state, ConnectionTaskState::Cancelled);
        assert!(snapshot.peer.is_none());
        assert_eq!(other.snapshot().state, ConnectionTaskState::Connecting);
        assert!(!other.stop_token().is_stopped());
        parent.request_stop();
        assert!(other.stop_token().is_stopped());
        other.finish(&Ok(()));
        assert_eq!(other.snapshot().state, ConnectionTaskState::Cancelled);
    }

    #[test]
    fn worker_exit_preserves_ready_history_and_structured_failure() {
        let parent = StopToken::default();
        let task = ConnectionTask::new(1, MediumKind::Wlan, &parent);
        let worker = ConnectionWorker(task.clone());
        let fixture =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        task.authenticating();
        task.authenticated(&fixture);
        task.initializing();
        task.commit_ready(|| Ok(())).unwrap();
        assert_eq!(
            task.wait_ready(Duration::ZERO).state,
            ConnectionTaskState::Ready
        );
        assert!(!task.cancel());
        drop(worker);
        let snapshot = task.snapshot();
        assert_eq!(snapshot.state, ConnectionTaskState::Closed);
        assert!(snapshot.was_ready);
        assert_eq!(snapshot.failure.unwrap().stage, ConnectionTaskState::Ready);
    }

    #[test]
    fn authenticating_kcp_io_error_settles_as_transport_with_full_chain() {
        let parent = StopToken::default();
        let transport_task = ConnectionTask::new(1, MediumKind::Wlan, &parent);
        transport_task.authenticating();
        let kcp_err = anyhow::Error::new(kcp::Error::IoError(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "udp unreachable",
        )))
        .context("update Xiaomi KCP state machine");
        transport_task.finish(&Err(kcp_err));

        let snapshot = transport_task.snapshot();
        assert_eq!(snapshot.state, ConnectionTaskState::Failed);
        let failure = snapshot.failure.expect("应保留结构化失败原因");
        assert_eq!(failure.stage, ConnectionTaskState::Authenticating);
        assert_eq!(failure.code, SdkErrorCode::Transport);
        assert!(failure.detail.contains("update Xiaomi KCP state machine"));
        assert!(failure.detail.contains("udp unreachable"));

        // 未分类的认证期错误仍须保守归类为 AuthenticationFailed，防止放宽回退边界。
        let auth_task = ConnectionTask::new(1, MediumKind::Wlan, &parent);
        auth_task.authenticating();
        auth_task.finish(&Err(anyhow::anyhow!("证书链校验失败")));
        let auth_snapshot = auth_task.snapshot();
        assert_eq!(auth_snapshot.state, ConnectionTaskState::Failed);
        assert_eq!(
            auth_snapshot.failure.expect("应保留认证失败原因").code,
            SdkErrorCode::AuthenticationFailed
        );
    }

    #[test]
    fn close_works_on_ready_task_and_is_idempotent() {
        let parent = StopToken::default();
        let task = ConnectionTask::new(1, MediumKind::Ble, &parent);
        let fixture =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        task.authenticating();
        task.authenticated(&fixture);
        task.initializing();
        task.commit_ready(|| Ok(())).unwrap();
        assert!(!task.cancel());
        assert!(!task.stop_token().is_stopped());

        // 已就绪任务也必须允许宿主主动请求关闭，且重复调用保持幂等。
        assert!(task.close());
        assert!(task.stop_token().is_stopped());
        assert!(!task.close());

        task.finish(&Ok(()));
        let snapshot = task.snapshot();
        assert_eq!(snapshot.state, ConnectionTaskState::Closed);
        assert!(snapshot.was_ready);
        assert!(!task.close());
    }
}
