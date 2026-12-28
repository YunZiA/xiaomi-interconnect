//! 应用与 SDK 共用同一锁毒化策略，不维护第二套恢复机制。

#[allow(unused_imports)]
pub(crate) use interconnect_core::sdk::util::lock_policy::{
    CacheMutex, CriticalMutex, CriticalRwLock, LatchMutex,
};
