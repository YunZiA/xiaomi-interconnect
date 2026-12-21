//! Xiaomi Continuity interoperability work for Linux and Windows.
//!
//! Confirmed pieces currently implemented here are:
//! * `_lyra-mdns._udp.local.` discovery and PC-side Lyra advertisement;
//! * Xiaomi account bootstrap and P-256 CSR/certificate enrolment;
//! * base KeyAgree and certificate-authenticated same-account AccountPair;
//! * the KCP transport plus NetBus physical and MessageCenter logical
//!   channel framing behind the phone-initiated inbound service and the
//!   realtime outbound session manager;
//! * trusted advertising-key exchange and `universalClipboard`
//!   `baseData` / `extendData` payload handling in both directions.
//!
//! Phone-published clipboard payloads only reach the Linux clipboard through
//! the authenticated same-account logical channel; raw TCP payloads are never
//! interpreted or transmitted as clipboard data.

pub mod auth;
pub mod channel_rpc;
pub mod discovery;
pub mod identity;
pub mod netbus;
pub mod networking;
pub mod session;
pub mod wire;

