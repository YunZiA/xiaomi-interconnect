//! SDK 与宿主通用的锁毒化处理契约。
//!
//! 只有能由权威数据重新生成的缓存允许修复；修复期间丢弃可能只更新一半的旧值，再清除毒化。
//! 包含持久事务、资源租约、消息序列或认证状态的锁必须拒绝操作，不能直接使用毒化值继续执行。

use std::sync::{Mutex, MutexGuard};

/// 丢弃已毒化的派生缓存，恢复为无数据状态；正常的锁不重置。
pub fn reset_cache<'a, T: Default>(
    mutex: &'a Mutex<T>,
    name: &'static str,
) -> MutexGuard<'a, T> {
    repair_cache(mutex, name, |value| *value = T::default())
}

/// 由领域所有者提供完整修复动作，例如重置账号缓存时同时撤销异步请求代次。
pub fn repair_cache<'a, T>(
    mutex: &'a Mutex<T>,
    name: &'static str,
    repair: impl FnOnce(&mut T),
) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(error) => {
            let mut guard = error.into_inner();
            repair(&mut guard);
            mutex.clear_poison();
            tracing::warn!(cache = name, "派生缓存锁已毒化，已丢弃旧值并恢复");
            guard
        }
    }
}

/// 状态一致性不可证明时拒绝操作，保留毒化标记，绝不读取或修改其中的值。
pub fn lock_required<'a, T>(
    mutex: &'a Mutex<T>,
    name: &'static str,
) -> anyhow::Result<MutexGuard<'a, T>> {
    mutex.lock().map_err(|_| anyhow::anyhow!("状态锁已毒化，拒绝操作：{name}"))
}

/// 读写锁用于关键状态时也遵循拒绝毒化值的规则。
pub fn read_required<'a, T>(lock: &'a std::sync::RwLock<T>, name: &'static str) -> anyhow::Result<std::sync::RwLockReadGuard<'a, T>> {
    lock.read().map_err(|_| anyhow::anyhow!("状态读锁已毒化，拒绝操作：{name}"))
}

pub fn write_required<'a, T>(lock: &'a std::sync::RwLock<T>, name: &'static str) -> anyhow::Result<std::sync::RwLockWriteGuard<'a, T>> {
    lock.write().map_err(|_| anyhow::anyhow!("状态写锁已毒化，拒绝操作：{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, panic::{AssertUnwindSafe, catch_unwind}};

    #[test]
    fn poisoned_cache_drops_partial_value_and_other_instances_are_unaffected() {
        let first = Mutex::new(BTreeMap::from([("initial", 1)]));
        let second = Mutex::new(BTreeMap::from([("independent", 2)]));
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut cache = first.lock().unwrap();
            cache.insert("partial", 3);
            panic!("模拟缓存更新中断");
        })).is_err());

        assert!(first.is_poisoned());
        let mut cache = reset_cache(&first, "测试缓存");
        assert!(cache.is_empty());
        cache.insert("reloaded", 4);
        drop(cache);
        assert!(!first.is_poisoned());
        assert_eq!(*reset_cache(&first, "测试缓存"), BTreeMap::from([("reloaded", 4)]));
        assert_eq!(*reset_cache(&second, "独立测试缓存"), BTreeMap::from([("independent", 2)]));
    }

    #[test]
    fn required_state_rejects_access_without_discarding_poison_flag() {
        let transaction = Mutex::new(0);
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut value = transaction.lock().unwrap();
            *value = 42;
            panic!("模拟事务中断");
        })).is_err());
        assert!(lock_required(&transaction, "测试事务").is_err());
        assert!(transaction.is_poisoned());
    }
}
