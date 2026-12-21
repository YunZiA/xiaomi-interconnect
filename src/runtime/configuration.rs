//! 保存权威配置并串行发布变更，读者可以在持久化期间继续使用上一份快照。

use crate::host::{config::AppConfig, lock_policy::lock_required};
use std::sync::{Mutex, MutexGuard};

pub(super) struct Configuration {
    current: Mutex<AppConfig>,
    transaction: Mutex<()>,
}

impl Configuration {
    pub(super) fn new(config: AppConfig) -> Self {
        Self {
            current: Mutex::new(config),
            transaction: Mutex::new(()),
        }
    }

    pub(super) fn read(&self) -> anyhow::Result<MutexGuard<'_, AppConfig>> {
        lock_required(&self.current, "权威配置")
    }

    pub(super) fn update(
        &self,
        update: impl FnOnce(&mut AppConfig),
        publish: impl FnOnce(&AppConfig) -> anyhow::Result<()>,
    ) -> anyhow::Result<AppConfig> {
        let _transaction = lock_required(&self.transaction, "配置写事务")?;
        let mut next = self.read()?.clone();
        update(&mut next);
        next.save()?;
        *self.read()? = next.clone();
        publish(&next)?;
        Ok(next)
    }
}
