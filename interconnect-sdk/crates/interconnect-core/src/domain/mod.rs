//! 与引擎、驱动及线路编解码无关的共享领域类型。

pub(crate) mod peer;
pub(crate) mod hardware;
pub(crate) mod channel;
pub(crate) mod service;
pub(crate) mod metadata;
pub(crate) mod engine;
pub(crate) mod discovery;
pub(crate) mod failure;
pub(crate) mod delivery;
pub(crate) mod topic;
pub mod screen_state;
