//! 同一把锁完成状态读取、修改与等待注册，避免通知先于等待导致永久挂起。

use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub(crate) struct StateWatch<T> {
    value: Mutex<T>,
    fallback: T,
    changed: Condvar,
}

impl<T: Clone> StateWatch<T> {
    pub(crate) fn new(value: T) -> Self {
        let fallback = value.clone();
        Self {
            value: Mutex::new(value),
            fallback,
            changed: Condvar::new(),
        }
    }

    pub(crate) fn snapshot(&self) -> T {
        match self.value.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => {
                tracing::error!("状态监听锁已毒化，回退至初始快照");
                self.fallback.clone()
            }
        }
    }

    pub(crate) fn update<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        match self.value.lock() {
            Ok(mut value) => {
                let result = change(&mut value);
                self.changed.notify_all();
                result
            }
            Err(_) => {
                tracing::error!("状态监听锁已毒化，放弃更新并保留毒化标记");
                let mut detached = self.fallback.clone();
                change(&mut detached)
            }
        }
    }

    pub(crate) fn wait_until(&self, timeout: Duration, ready: impl Fn(&T) -> bool) -> T {
        let Ok(value) = self.value.lock() else {
            tracing::error!("状态监听锁已毒化，拒绝继续等待状态变化");
            return self.fallback.clone();
        };
        match self
            .changed
            .wait_timeout_while(value, timeout, |value| !ready(value))
        {
            Ok((value, _)) => value.clone(),
            Err(_) => {
                tracing::error!("状态监听条件变量等待期间锁已毒化");
                self.fallback.clone()
            }
        }
    }
}
