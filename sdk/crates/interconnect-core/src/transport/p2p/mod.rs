//! Wi-Fi P2P 控制面协商和驱动关联。

mod association;
mod handoff;
mod negotiation;

pub use association::connect_to_phone_p2p_group;
pub use handoff::P2pHandoffStore;
pub use negotiation::*;
