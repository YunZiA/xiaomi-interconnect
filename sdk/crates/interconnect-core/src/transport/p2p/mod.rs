//! Wi-Fi P2P 控制面协商和驱动关联。

mod association;
mod control;
mod negotiation;
#[cfg(test)]
pub(crate) use association::tests::FakeDriver;

pub use association::connect_to_phone_p2p_group;
pub use control::*;
pub(crate) use control::{confirmation_message_keeps_route_alive, encode_physical_open};
pub use negotiation::*;
