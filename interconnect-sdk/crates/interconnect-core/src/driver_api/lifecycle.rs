//! 运行代次的停止信号。

use crate::util::lock_policy::{CriticalMutex, LatchMutex};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio::sync::watch;

struct OnceWake {
    fired: AtomicBool,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl OnceWake {
    fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            fired: AtomicBool::new(false),
            wake,
        }
    }

    fn fire_once(&self) {
        if !self.fired.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }
}

struct StopState {
    stopped: watch::Sender<bool>,
    commit: Arc<CriticalMutex<()>>,
    parent: Option<StopToken>,
    next_wake_id: AtomicU64,
    wakers: LatchMutex<Vec<(u64, Arc<OnceWake>)>>,
}

/// 停止唤醒回调的 RAII 注销守卫；释放时从本令牌及所有祖先令牌摘除对应回调。
#[must_use = "丢弃 StopWakeGuard 会立即注销停止唤醒回调"]
pub struct StopWakeGuard {
    entries: Vec<(StopToken, u64)>,
}

impl Drop for StopWakeGuard {
    fn drop(&mut self) {
        for (token, id) in self.entries.drain(..) {
            token
                .0
                .wakers
                .with(|wakers| wakers.retain(|(entry_id, _)| *entry_id != id));
        }
    }
}

impl std::fmt::Debug for StopState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopState")
            .field("stopped", &*self.stopped.borrow())
            .field("parent", &self.parent)
            .finish()
    }
}

impl Default for StopState {
    fn default() -> Self {
        Self {
            stopped: watch::channel(false).0,
            commit: Arc::new(CriticalMutex::new((), "运行代次提交")),
            parent: None,
            next_wake_id: AtomicU64::new(1),
            wakers: LatchMutex::new(Vec::new()),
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
            next_wake_id: AtomicU64::new(1),
            wakers: LatchMutex::new(Vec::new()),
        }))
    }

    /// 注册停止唤醒回调并返回 RAII 守卫；级联注册到所有祖先令牌，守卫释放时自动摘除，
    /// 即使子令牌与父令牌先后停止或与注册并发竞争，回调也最多触发一次。
    pub fn register_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) -> StopWakeGuard {
        if self.is_stopped() {
            wake();
            return StopWakeGuard {
                entries: Vec::new(),
            };
        }
        let once = Arc::new(OnceWake::new(wake));
        let mut entries = Vec::new();
        let mut current = Some(self);
        while let Some(token) = current {
            let id = token.0.next_wake_id.fetch_add(1, Ordering::Relaxed);
            token
                .0
                .wakers
                .with(|wakers| wakers.push((id, Arc::clone(&once))));
            entries.push((token.clone(), id));
            current = token.0.parent.as_ref();
        }
        if self.is_stopped() {
            for (token, id) in entries.drain(..) {
                token
                    .0
                    .wakers
                    .with(|wakers| wakers.retain(|(entry_id, _)| *entry_id != id));
            }
            once.fire_once();
        }
        StopWakeGuard { entries }
    }

    fn drain_wakers(&self) {
        let wakers = self.0.wakers.with(std::mem::take);
        for (_, once) in wakers {
            once.fire_once();
        }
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
        self.drain_wakers();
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

    #[test]
    fn register_wake_fires_on_stop_parent_stop_and_late_registration() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let parent = StopToken::default();
        let child = parent.child();
        let parent_wakes = Arc::new(AtomicUsize::new(0));
        let child_wakes = Arc::new(AtomicUsize::new(0));

        let p = Arc::clone(&parent_wakes);
        let _parent_guard = parent.register_wake(Arc::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
        }));
        let c = Arc::clone(&child_wakes);
        let _child_guard = child.register_wake(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }));

        assert_eq!(parent_wakes.load(Ordering::SeqCst), 0);
        assert_eq!(child_wakes.load(Ordering::SeqCst), 0);

        // 父令牌停止应同时唤醒注册在父令牌与子令牌上的回调。
        parent.signal_stop();
        assert_eq!(parent_wakes.load(Ordering::SeqCst), 1);
        assert_eq!(child_wakes.load(Ordering::SeqCst), 1);

        // 再次调用 signal_stop 不应重复触发已清空的回调。
        parent.signal_stop();
        assert_eq!(parent_wakes.load(Ordering::SeqCst), 1);
        assert_eq!(child_wakes.load(Ordering::SeqCst), 1);

        // 已停止后晚注册的回调应立即触发一次。
        let late = Arc::new(AtomicUsize::new(0));
        let l = Arc::clone(&late);
        let _late_guard = child.register_wake(Arc::new(move || {
            l.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(late.load(Ordering::SeqCst), 1);

        // 独立停止子令牌也应唤醒子令牌回调而不影响父令牌，且随后停止父令牌不重复触发。
        let root = StopToken::default();
        let leaf = root.child();
        let leaf_wakes = Arc::new(AtomicUsize::new(0));
        let lw = Arc::clone(&leaf_wakes);
        let _leaf_guard = leaf.register_wake(Arc::new(move || {
            lw.fetch_add(1, Ordering::SeqCst);
        }));
        leaf.signal_stop();
        assert_eq!(leaf_wakes.load(Ordering::SeqCst), 1);
        assert!(!root.is_stopped());
        root.signal_stop();
        assert_eq!(leaf_wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stop_wake_guard_drop_unregisters_from_child_and_parent_without_leaking() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let parent = StopToken::default();
        let child = parent.child();
        let payload = Arc::new(AtomicUsize::new(0));

        // 反复注册并释放守卫后，父子令牌的唤醒表必须保持为空，且载荷强引用计数立刻回落为 1。
        for _ in 0..100 {
            let p = Arc::clone(&payload);
            let guard = child.register_wake(Arc::new(move || {
                p.fetch_add(1, Ordering::SeqCst);
            }));
            assert_eq!(Arc::strong_count(&payload), 2);
            drop(guard);
            assert_eq!(Arc::strong_count(&payload), 1);
        }

        assert_eq!(parent.0.wakers.with(|wakers| wakers.len()), 0);
        assert_eq!(child.0.wakers.with(|wakers| wakers.len()), 0);

        // 守卫释放后停止令牌不应再触发已注销回调。
        parent.signal_stop();
        assert_eq!(payload.load(Ordering::SeqCst), 0);
    }
}
