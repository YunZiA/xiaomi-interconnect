//! Wi-Fi P2P 控制面协商、策略裁决、主网保护、速率协调与驱动关联。

mod association;
mod channel_plan;
mod compatibility;
mod control;
mod history;
mod negotiation;
mod protection;
mod quality;
mod strategy;

#[cfg(test)]
pub(crate) use association::tests::FakeDriver;

pub use channel_plan::*;
pub use compatibility::*;
pub use control::*;
pub(crate) use control::{confirmation_message_keeps_route_alive, encode_physical_open};
pub use history::*;
pub use negotiation::*;
pub(crate) use negotiation::P2pProtectionWatchdog;
pub use protection::*;
pub use quality::*;
pub use strategy::*;
