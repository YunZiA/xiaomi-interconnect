//! `shared_channel` — Linux port of `com.miui.circulate.channel.SharedChannelImpl`.
//!
//! Xiaomi runs one trusted "shared channel" (`ServerChannelOptions(48)`) per
//! peer and multiplexes circulate businesses (RingFind, DeviceProfile, ...)
//! over it. `server` is the `InterconnectService` entry point, `protocol` the recovered
//! constants, and `router` the business dispatch table.

pub mod protocol;
pub mod router;
pub mod server;

pub use protocol::*;
pub use router::{SharedChannelHandler, SharedChannelRouter};
pub use server::{ChannelDataSender, SharedChannelService};
