//! 同一把锁完成状态读取、修改与等待注册，避免通知先于等待导致永久挂起。

use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub(crate) struct StateWatch<T> {
    value: Mutex<T>,
    changed: Condvar,
}

impl<T: Clone> StateWatch<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            value: Mutex::new(value),
            changed: Condvar::new(),
        }
    }

    pub(crate) fn snapshot(&self) -> T {
        self.value.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn update<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        let mut value = self.value.lock().unwrap_or_else(|e| e.into_inner());
        let result = change(&mut value);
        self.changed.notify_all();
        result
    }

    pub(crate) fn wait_until(&self, timeout: Duration, ready: impl Fn(&T) -> bool) -> T {
        let value = self.value.lock().unwrap_or_else(|e| e.into_inner());
        let (value, _) = self
            .changed
            .wait_timeout_while(value, timeout, |value| !ready(value))
            .unwrap_or_else(|e| e.into_inner());
        value.clone()
    }
}
