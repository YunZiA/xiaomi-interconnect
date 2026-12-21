//! Open Mi-Interconnect for Linux Unified Transport Layer.
//!
//! Exposes physical transport abstractions, multi-medium connections,
//! and HFSM scheduler interfaces.

pub mod connection;
pub mod link_address;
pub mod local_medium;

pub use connection::{
    read_length_prefixed, send_length_prefixed, DuplexTransportConnection, DynTransportConnection,
    TcpTransportConnection, TransportConnection,
};
pub use local_medium::{available_mediums, local_interfaces, preferred_interface, LocalInterface};
pub use link_address::{
    BtLinkAddress, IpLinkAddress, LinkAddress, P2pLinkAddress, WifiAwareLinkAddress,
};
