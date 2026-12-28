//! 身份引导与账号切换共享的落盘门禁。云请求不持锁，提交阶段与换代串行。

use crate::util::lock_policy::CriticalMutex;
use std::sync::Arc;

pub struct BootstrapEpoch(CriticalMutex<u64>);

impl Default for BootstrapEpoch {
    fn default() -> Self {
        Self(CriticalMutex::new(0, "身份引导落盘门禁"))
    }
}

impl BootstrapEpoch {
    /// 绑定当前授权代次，不撤销同时运行的其他类型身份引导。
    pub fn current_ticket(self: &Arc<Self>) -> BootstrapTicket {
        let generation = self.0.lock().map(|g| *g).unwrap_or(u64::MAX);
        BootstrapTicket { epoch: self.clone(), generation }
    }

    pub fn begin(self: &Arc<Self>) -> BootstrapTicket {
        let generation = self.invalidate();
        BootstrapTicket { epoch: self.clone(), generation }
    }

    pub fn invalidate(&self) -> u64 {
        let mut next = 0;
        self.0.teardown(|current| {
            *current = current.saturating_add(1);
            next = *current;
        });
        next
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.0.lock().is_ok_and(|current| *current == generation)
    }
}

pub struct BootstrapTicket {
    epoch: Arc<BootstrapEpoch>,
    generation: u64,
}

impl BootstrapTicket {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 只允许当前引导代次执行同步持久化操作；回调中不得等待异步任务。
    pub fn persist<T>(&self, action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let current = self.epoch.0.lock()?;
        anyhow::ensure!(*current == self.generation, "身份引导代次已失效");
        action()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidation_rejects_old_persistence_without_running_callback() {
        let epoch = Arc::new(BootstrapEpoch::default());
        let old = epoch.begin();
        assert!(old.persist(|| Ok(())).is_ok());
        let current = epoch.begin();
        assert!(old.persist(|| -> anyhow::Result<()> { panic!("旧代次不能执行落盘") }).is_err());
        assert!(current.persist(|| Ok(())).is_ok());
        epoch.invalidate();
        assert!(!epoch.is_current(current.generation()));
        assert!(current.persist(|| -> anyhow::Result<()> { panic!("已结束代次不能执行落盘") }).is_err());
    }

    #[test]
    fn independent_instances_have_separate_epochs() {
        let a = Arc::new(BootstrapEpoch::default());
        let b = Arc::new(BootstrapEpoch::default());
        let a_ticket = a.begin();
        let b_ticket = b.begin();
        a.invalidate();
        assert!(!a.is_current(a_ticket.generation()));
        assert!(b.is_current(b_ticket.generation()));
    }
}
