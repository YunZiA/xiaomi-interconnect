//! 保存权威配置并串行发布变更，读者可以在持久化期间继续使用上一份快照。

use crate::host::{config::AppConfig, lock_policy::CriticalMutex};
use std::sync::MutexGuard;

pub(super) struct Configuration {
    current: CriticalMutex<AppConfig>,
    transaction: CriticalMutex<()>,
}

impl Configuration {
    pub(super) fn new(config: AppConfig) -> Self {
        Self {
            current: CriticalMutex::new(config, "权威配置"),
            transaction: CriticalMutex::new((), "配置写事务"),
        }
    }

    pub(super) fn read(&self) -> anyhow::Result<MutexGuard<'_, AppConfig>> {
        self.current.lock()
    }

    pub(super) fn update(
        &self,
        update: impl FnOnce(&mut AppConfig),
        publish: impl FnOnce(&AppConfig) -> anyhow::Result<()>,
    ) -> anyhow::Result<AppConfig> {
        let _transaction = self.transaction.lock()?;
        let mut next = self.read()?.clone();
        update(&mut next);
        next.save()?;
        *self.read()? = next.clone();
        publish(&next)?;
        Ok(next)
    }
}
