//! 抗锁中毒（Poison-resilient）的同步原语扩展。
//!
//! 本应用采用单进程多线程架构：任意工作线程若因异常报文或外部库缺陷发生 panic，
//! 标准库 `Mutex`/`RwLock` 默认会进入 poisoned 状态，若调用方使用 `.lock().unwrap()`，
//! 会导致 UI 线程或常驻同步线程发生级联崩溃。
//! 通过本模块的 `*_or_recover` 统一恢复内部引用并输出错误日志，把单次异常隔离在局部边界内。

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 为标准库 `Mutex<T>` 提供带错误日志的防中毒加锁扩展。
pub(crate) trait MutexExt<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    #[inline]
    fn lock_or_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| {
            tracing::error!("检测到 Mutex 锁中毒，已恢复内部状态以防止进程级联崩溃");
            poisoned.into_inner()
        })
    }
}

/// 为标准库 `RwLock<T>` 提供带错误日志的防中毒读写锁扩展。
pub(crate) trait RwLockExt<T> {
    fn read_or_recover(&self) -> RwLockReadGuard<'_, T>;
    fn write_or_recover(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T> RwLockExt<T> for RwLock<T> {
    #[inline]
    fn read_or_recover(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|poisoned| {
            tracing::error!("检测到 RwLock 读锁中毒，已恢复内部状态以防止进程级联崩溃");
            poisoned.into_inner()
        })
    }

    #[inline]
    fn write_or_recover(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|poisoned| {
            tracing::error!("检测到 RwLock 写锁中毒，已恢复内部状态以防止进程级联崩溃");
            poisoned.into_inner()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn mutex_recovers_after_worker_panic_without_cascading() {
        let state = Arc::new(Mutex::new(41_u32));
        let clone = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let mut guard = clone.lock().unwrap();
            *guard = 42;
            panic!("simulated worker panic");
        })
        .join();

        assert!(state.is_poisoned());
        let recovered = state.lock_or_recover();
        assert_eq!(*recovered, 42);
    }

    #[test]
    fn rwlock_recovers_after_writer_panic_without_cascading() {
        let state = Arc::new(RwLock::new(String::from("init")));
        let clone = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let mut guard = clone.write().unwrap();
            *guard = String::from("updated");
            panic!("simulated writer panic");
        })
        .join();

        assert!(state.is_poisoned());
        assert_eq!(&*state.read_or_recover(), "updated");
        *state.write_or_recover() = String::from("healed");
        assert_eq!(&*state.read_or_recover(), "healed");
    }
}
