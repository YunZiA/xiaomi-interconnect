//! SDK 与宿主通用的锁毒化处理契约与声明端语义锁原语。
//!
//! 根据受保护状态的领域语义划分为四类原语，避免调用点裸用标准库锁导致错误吞毒或误清毒化：
//! - [`CriticalMutex`] / [`CriticalRwLock`]：持久事务、资源租约、消息序列或认证状态等关键状态锁，
//!   毒化后拒绝普通访问并保留毒化标记；仅停机/退登路径可调用 `teardown` 执行幂等清场（仍保留毒化位）。
//! - [`CacheMutex`]：可由权威数据源重新生成的派生缓存，毒化时自动调用领域修复器丢弃半残旧值并自愈。
//! - [`LatchMutex`]：纯内存槽位、句柄登记表或状态开关的短闭包交换原语，不返回可跨语句持有的 Guard。

use std::{
    fmt,
    sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError},
};

/// 关键状态互斥锁：毒化后拒绝普通访问并保留毒化标记，不暴露内部标准库锁字段。
pub struct CriticalMutex<T> {
    inner: Mutex<T>,
    name: &'static str,
}

impl<T> CriticalMutex<T> {
    /// 构造关键状态互斥锁，指定用于诊断日志与报错的中文状态名称。
    pub const fn new(value: T, name: &'static str) -> Self {
        Self { inner: Mutex::new(value), name }
    }

    /// 获取关键状态锁；若锁已毒化则返回错误，绝不读取旧值或清除毒化位。
    pub fn lock(&self) -> anyhow::Result<MutexGuard<'_, T>> {
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("状态锁已毒化，拒绝操作：{}", self.name))
    }

    /// 非阻塞尝试获取关键状态锁；已被占用时返回 `Ok(None)`，已毒化时返回 `Err`。
    pub fn try_lock(&self) -> anyhow::Result<Option<MutexGuard<'_, T>>> {
        match self.inner.try_lock() {
            Ok(guard) => Ok(Some(guard)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                anyhow::bail!("状态锁已毒化，拒绝操作：{}", self.name)
            }
        }
    }

    /// 返回底层锁是否处于毒化状态。
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    /// 仅用于停机/退登阶段的幂等清场：若锁已毒化则取出内部引用执行清理，
    /// 但严禁清除毒化位，确保后续普通访问继续被拒绝。
    pub fn teardown(&self, clear: impl FnOnce(&mut T)) {
        let mut guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!(
                    lock = self.name,
                    "状态锁已毒化，执行停机清场并保留毒化拒绝位"
                );
                poisoned.into_inner()
            }
        };
        clear(&mut guard);
    }
}

impl<T: fmt::Debug> fmt::Debug for CriticalMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CriticalMutex")
            .field("name", &self.name)
            .field("inner", &self.inner)
            .finish()
    }
}

/// 关键状态读写锁：毒化后拒绝读写访问并保留毒化标记，不暴露内部标准库锁字段。
pub struct CriticalRwLock<T> {
    inner: RwLock<T>,
    name: &'static str,
}

impl<T> CriticalRwLock<T> {
    /// 构造关键状态读写锁，指定用于诊断日志与报错的中文状态名称。
    pub const fn new(value: T, name: &'static str) -> Self {
        Self { inner: RwLock::new(value), name }
    }

    /// 获取关键状态读锁；若锁已毒化则返回错误，绝不读取旧值或清除毒化位。
    pub fn read(&self) -> anyhow::Result<RwLockReadGuard<'_, T>> {
        self.inner
            .read()
            .map_err(|_| anyhow::anyhow!("状态读锁已毒化，拒绝操作：{}", self.name))
    }

    /// 获取关键状态写锁；若锁已毒化则返回错误，绝不写入或清除毒化位。
    pub fn write(&self) -> anyhow::Result<RwLockWriteGuard<'_, T>> {
        self.inner
            .write()
            .map_err(|_| anyhow::anyhow!("状态写锁已毒化，拒绝操作：{}", self.name))
    }

    /// 返回底层读写锁是否处于毒化状态。
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    /// 仅用于停机/退登阶段的幂等清场：若锁已毒化则取出内部引用执行清理，
    /// 但严禁清除毒化位，确保后续普通访问继续被拒绝。
    pub fn teardown(&self, clear: impl FnOnce(&mut T)) {
        let mut guard = match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!(
                    lock = self.name,
                    "状态读写锁已毒化，执行停机清场并保留毒化拒绝位"
                );
                poisoned.into_inner()
            }
        };
        clear(&mut guard);
    }
}

impl<T: fmt::Debug> fmt::Debug for CriticalRwLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CriticalRwLock")
            .field("name", &self.name)
            .field("inner", &self.inner)
            .finish()
    }
}

fn reset_default<T: Default>(value: &mut T) {
    *value = T::default();
}

/// 派生缓存互斥锁：毒化时自动调用修复函数丢弃可能半残的旧值，并清除毒化位实现自愈。
pub struct CacheMutex<T, R = fn(&mut T)> {
    inner: Mutex<T>,
    name: &'static str,
    repair: R,
}

impl<T: Default> CacheMutex<T, fn(&mut T)> {
    /// 使用 `T::default()` 作为默认修复器构造派生缓存锁。
    pub fn new(value: T, name: &'static str) -> Self {
        Self {
            inner: Mutex::new(value),
            name,
            repair: reset_default::<T>,
        }
    }

    /// 以 `T::default()` 为初始值与修复器构造派生缓存锁。
    pub fn new_default(name: &'static str) -> Self {
        Self::new(T::default(), name)
    }
}

impl<T: Default> Default for CacheMutex<T, fn(&mut T)> {
    fn default() -> Self {
        Self::new_default("派生缓存")
    }
}

impl<T, R> CacheMutex<T, R> {
    /// 使用自定义领域修复器构造派生缓存锁。
    pub const fn with_repair(value: T, name: &'static str, repair: R) -> Self {
        Self { inner: Mutex::new(value), name, repair }
    }

    /// 返回底层缓存锁当前是否处于毒化状态。
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }
}

impl<T, R: Fn(&mut T)> CacheMutex<T, R> {
    /// 获取派生缓存锁；若锁已毒化，则先执行领域修复器重置旧值、清除毒化位并记录告警。
    pub fn lock(&self) -> MutexGuard<'_, T> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                (self.repair)(&mut guard);
                self.inner.clear_poison();
                tracing::warn!(cache = self.name, "派生缓存锁已毒化，已丢弃旧值并自愈");
                guard
            }
        }
    }
}

impl<T: fmt::Debug, R> fmt::Debug for CacheMutex<T, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheMutex")
            .field("name", &self.name)
            .field("inner", &self.inner)
            .finish()
    }
}

/// 纯内存槽位/句柄登记表的短闭包交换锁：不暴露可跨语句持有的 Guard。
///
/// 闭包内仅允许执行内存字段读写或句柄交换，禁止调用外部回调、I/O 或跨 `.await` 持锁。
pub struct LatchMutex<T> {
    inner: Mutex<T>,
}

impl<T> LatchMutex<T> {
    /// 构造短闭包交换锁。
    pub const fn new(value: T) -> Self {
        Self { inner: Mutex::new(value) }
    }

    /// 在持锁短闭包中完成内存槽位或句柄交换；不返回 Guard 以防止持锁外溢。
    pub fn with<O>(&self, f: impl FnOnce(&mut T) -> O) -> O {
        let mut guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.inner.clear_poison();
                poisoned.into_inner()
            }
        };
        f(&mut guard)
    }
}

impl<T: Default> Default for LatchMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for LatchMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LatchMutex")
            .field("inner", &self.inner)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        panic::{AssertUnwindSafe, catch_unwind},
    };

    #[test]
    fn poisoned_cache_drops_partial_value_and_other_instances_are_unaffected() {
        let first = CacheMutex::new(BTreeMap::from([("initial", 1)]), "测试缓存");
        let second = CacheMutex::new(BTreeMap::from([("independent", 2)]), "独立测试缓存");
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut cache = first.lock();
            cache.insert("partial", 3);
            panic!("模拟缓存更新中断");
        }))
        .is_err());

        assert!(first.is_poisoned());
        let mut cache = first.lock();
        assert!(cache.is_empty());
        cache.insert("reloaded", 4);
        drop(cache);
        assert!(!first.is_poisoned());
        assert_eq!(*first.lock(), BTreeMap::from([("reloaded", 4)]));
        assert_eq!(*second.lock(), BTreeMap::from([("independent", 2)]));
    }

    #[test]
    fn critical_mutex_rejects_poisoned_access_and_keeps_poison_after_teardown() {
        let state = CriticalMutex::new(vec![1, 2, 3], "测试关键互斥状态");
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut guard = state.lock().unwrap();
            guard.push(4);
            panic!("模拟关键状态更新中断");
        }))
        .is_err());

        assert!(state.is_poisoned());
        assert!(state.lock().is_err());
        assert!(state.try_lock().is_err());

        let mut cleared_len = 0;
        state.teardown(|items| {
            cleared_len = items.len();
            items.clear();
        });
        assert_eq!(cleared_len, 4);
        assert!(state.is_poisoned(), "teardown 清场后必须保留毒化位");
        assert!(state.lock().is_err());
    }

    #[test]
    fn critical_rwlock_rejects_poisoned_access_and_keeps_poison_after_teardown() {
        let state = CriticalRwLock::new(vec!["a".to_string()], "测试关键读写状态");
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut guard = state.write().unwrap();
            guard.push("partial".to_string());
            panic!("模拟关键读写状态更新中断");
        }))
        .is_err());

        assert!(state.is_poisoned());
        assert!(state.read().is_err());
        assert!(state.write().is_err());

        let mut cleared = false;
        state.teardown(|items| {
            items.clear();
            cleared = true;
        });
        assert!(cleared);
        assert!(state.is_poisoned(), "teardown 清场后必须保留毒化位");
        assert!(state.read().is_err());
        assert!(state.write().is_err());
    }

    #[test]
    fn cache_mutex_repairs_and_clears_poison_automatically() {
        let default_cache = CacheMutex::new(BTreeMap::from([("k", 1)]), "默认修复缓存");
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut guard = default_cache.lock();
            guard.insert("half", 2);
            panic!("模拟缓存写入中断");
        }))
        .is_err());
        assert!(default_cache.is_poisoned());
        {
            let guard = default_cache.lock();
            assert!(guard.is_empty());
        }
        assert!(!default_cache.is_poisoned());

        #[derive(Debug, PartialEq)]
        struct RevisionedCache {
            generation: u64,
            value: Option<String>,
        }
        let custom_cache = CacheMutex::with_repair(
            RevisionedCache { generation: 1, value: Some("ok".into()) },
            "自定义修复缓存",
            |cache: &mut RevisionedCache| {
                cache.generation += 1;
                cache.value = None;
            },
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut guard = custom_cache.lock();
            guard.value = Some("partial".into());
            panic!("模拟自定义缓存写入中断");
        }))
        .is_err());
        assert!(custom_cache.is_poisoned());
        {
            let guard = custom_cache.lock();
            assert_eq!(*guard, RevisionedCache { generation: 2, value: None });
        }
        assert!(!custom_cache.is_poisoned());
    }

    #[test]
    fn latch_mutex_swaps_slot_in_short_closure() {
        let slot = LatchMutex::new(Some(10usize));
        let taken = slot.with(|value| value.take());
        assert_eq!(taken, Some(10));
        assert_eq!(slot.with(|value| *value), None);

        let default_slot = LatchMutex::<Option<String>>::default();
        default_slot.with(|value| *value = Some("ready".into()));
        assert_eq!(default_slot.with(|value| value.clone()), Some("ready".into()));
    }
}
