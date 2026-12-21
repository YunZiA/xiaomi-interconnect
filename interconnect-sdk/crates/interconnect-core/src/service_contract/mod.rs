//! 会话与业务之间的通道契约，供 Core 实现及 SDK 门面共同使用。
pub mod context;
pub mod inline;
pub mod registry;

pub use context::*;
pub use registry::*;
