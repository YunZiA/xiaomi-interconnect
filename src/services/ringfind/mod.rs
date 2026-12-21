//! RingFind (`com.miui.circulate.ringfind`) — remote "make the phone ring".
//!
//! `packet` implements the `e.java`/`g.java`/`k.java` byte protocol;
//! `service` hosts the `RingFindServiceImpl4Sharechannel` state machine and
//! the `InterconnectService`/`SharedChannelHandler` glue.

pub mod packet;
pub mod service;

