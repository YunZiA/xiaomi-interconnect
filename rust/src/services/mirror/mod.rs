//! Screen Cast / Mirroring service for Xiaomi HyperOS.
//!
//! Subsystems:
//! - Cast protocol selection and session state (`session`)
//! - RTP media stream receiver and NALU packet reassembly (`rtp_receiver`)
//! - Reverse touch and pointer event injector (`touch_injector`)

pub mod rtp_receiver;
pub mod session;
pub mod touch_injector;

pub use rtp_receiver::{NaluPacket, NaluType, RtpReceiver};
pub use session::{CastError, CastProtocol, CastSession, CastSessionState, CastSink};
pub use touch_injector::{AndroidMotionEvent, MotionAction, TouchInjector};
