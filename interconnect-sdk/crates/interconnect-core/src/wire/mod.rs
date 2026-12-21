//! 物理传输与线路编解码，不解释业务载荷。

pub mod adv_crypto;
pub mod kcp;
pub mod netbus_frame;
pub mod logical_channel;
pub mod sync_frame;
pub mod trans_packet;
pub(crate) mod ble_constants;
