//! 运行代次的停止信号。

use crate::util::lock_policy::CriticalMutex;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug)]
struct StopState {
    stopped: watch::Sender<bool>,
    commit: Arc<CriticalMutex<()>>,
    parent: Option<StopToken>,
}

impl Default for StopState {
    fn default() -> Self {
        Self {
            stopped: watch::channel(false).0,
            commit: Arc::new(CriticalMutex::new((), "运行代次提交")),
            parent: None,
        }
    }
}

/// 所有同代次工作者共享停止信号；停止后不可复位，下一代次必须创建新令牌。
#[derive(Clone, Debug, Default)]
pub struct StopToken(Arc<StopState>);

/// 所属运行代次已经撤销，调用者应取消未完成操作。
#[derive(Debug, Clone, Copy)]
pub struct StopRequested;

impl std::fmt::Display for StopRequested {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("运行代次已停止") }
}

impl std::error::Error for StopRequested {}

impl StopToken {
    /// 单次连接可以独立停止，但必须继承代次撤销与持久化提交门禁。
    pub fn child(&self) -> Self {
        Self(Arc::new(StopState {
            stopped: watch::channel(false).0,
            commit: self.0.commit.clone(),
            parent: Some(self.clone()),
        }))
    }

    /// 发出停止信号并等待所有通过 `with_running` 进行中的原子提交操作退出后再返回。
    pub fn request_stop(&self) {
        self.signal_stop();
        // 返回前让已经进入提交区的原子持久化操作退出；新代次不等待旧网络请求。
        // 仅等待事务守卫释放，不访问可能损坏的事务数据，也不清除毒化位。
        self.0.commit.teardown(|_| {});
    }

    /// 只撤销准入；引擎的异步清理阶段再等待已经开始的持久化事务。
    pub(crate) fn signal_stop(&self) {
        self.0.stopped.send_replace(true);
    }

    /// 返回当前代次是否已收到停止信号。
    pub fn is_stopped(&self) -> bool {
        *self.0.stopped.borrow() || self.0.parent.as_ref().is_some_and(StopToken::is_stopped)
    }

    /// 等待所属代次撤销；已撤销时立即完成，不依赖固定周期轮询。
    pub async fn cancelled(&self) {
        // watch 保留终止状态；即使停止先于订阅或首次 poll，也不会错过唤醒。
        let mut stopped = self.0.stopped.subscribe();
        if let Some(parent) = &self.0.parent {
            tokio::select! {
                _ = stopped.wait_for(|stopped| *stopped) => {},
                _ = Box::pin(parent.cancelled()) => {},
            }
        } else {
            let _ = stopped.wait_for(|stopped| *stopped).await;
        }
    }

    /// 若当前代次已停止则返回错误，否则返回 `Ok(())`。
    pub fn check(&self) -> anyhow::Result<()> {
        if self.is_stopped() { Err(StopRequested.into()) } else { Ok(()) }
    }

    /// 与 `request_stop` 串行化同步落盘；闭包不得发起网络请求、调用 Handler 或再次请求停止。
    pub fn with_running<T>(&self, action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let _commit = match self.0.commit.lock() {
            Ok(guard) => guard,
            Err(error) => {
                self.signal_stop();
                return Err(error);
            }
        };
        self.check()?;
        action()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_is_shared_only_by_its_generation() {
        let first = StopToken::default();
        let held = first.clone();
        let second = StopToken::default();
        first.request_stop();
        assert!(held.check().is_err());
        assert!(second.check().is_ok());
        assert!(held.with_running(|| -> anyhow::Result<()> { panic!("停止代次不得写入") }).is_err());
        assert!(second.with_running(|| Ok(())).is_ok());
    }

    #[test]
    fn poisoned_commit_gate_revokes_only_its_own_generation() {
        let first = StopToken::default();
        let other = StopToken::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: anyhow::Result<()> = first.with_running(|| panic!("模拟事务中断"));
        }));
        assert!(result.is_err());
        assert!(first.with_running(|| -> anyhow::Result<()> { panic!("毒化事务不得继续") }).is_err());
        assert!(first.is_stopped());
        assert!(other.with_running(|| Ok(())).is_ok());
        first.request_stop();
    }

    #[tokio::test]
    async fn cancellation_wakes_existing_and_late_waiters() {
        let token = StopToken::default();
        let first = token.clone();
        let waiter = tokio::spawn(async move { first.cancelled().await });
        tokio::task::yield_now().await;
        token.request_stop();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter).await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled()).await.unwrap();
    }

    #[tokio::test]
    async fn stop_before_first_poll_is_retained() {
        let token = StopToken::default();
        let wait = token.cancelled();
        token.signal_stop();
        tokio::time::timeout(std::time::Duration::from_secs(1), wait).await.unwrap();
    }
}
