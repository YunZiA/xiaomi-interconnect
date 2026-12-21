//! 应用与 SDK 共用同一锁毒化策略，不维护第二套恢复机制。

pub(crate) use interconnect_core::sdk::util::lock_policy::{lock_required, read_required, repair_cache, reset_cache, write_required};
