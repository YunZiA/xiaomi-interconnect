//! 运行代次的停止信号。

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Debug, Default)]
struct StopState {
    stopped: AtomicBool,
    commit: Mutex<()>,
}

/// 所有同代次工作者共享停止信号；停止后不可复位，下一代次必须创建新令牌。
#[derive(Clone, Debug, Default)]
pub struct StopToken(Arc<StopState>);

impl StopToken {
    /// 发出停止信号并等待所有通过 `with_running` 进行中的原子提交操作退出后再返回。
    pub fn request_stop(&self) {
        self.signal_stop();
        // 返回前让已经进入提交区的原子持久化操作退出；新代次不等待旧网络请求。
        drop(self.0.commit.lock().unwrap_or_else(|err| err.into_inner()));
    }

    /// 只撤销准入；引擎的异步清理阶段再等待已经开始的持久化事务。
    pub(crate) fn signal_stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
    }

    /// 返回当前代次是否已收到停止信号。
    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }

    /// 若当前代次已停止则返回错误，否则返回 `Ok(())`。
    pub fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.is_stopped(), "运行代次已停止");
        Ok(())
    }

    /// 与 `request_stop` 串行化同步落盘；闭包不得发起网络请求、调用 Handler 或再次请求停止。
    pub fn with_running<T>(&self, action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let _commit = self.0.commit.lock().unwrap_or_else(|err| err.into_inner());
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
}
