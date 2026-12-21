//! 不持有应用或引擎业务状态的通用基础设施。

pub mod async_rt;
pub mod atomic_file;
pub mod clock;
pub mod framed_io;
pub mod lock_policy;
#[cfg(feature = "account-enrol")]
pub mod tls;
pub(crate) mod state_watch;
