//! RingFind (`com.miui.circulate.ringfind.sc`) shared-channel packet codec.
//!
//! Wire layout (`e.java` constants + `g.java` PacketLoader + `k.java` parser):
//!
//! ```text
//! byte 0: direction  — 0 = request, 1 = response/notify
//! byte 1: method     — 1 = start ring, 2 = stop ring,
//!                      3 = get status, 4 = stop service
//! rest  : payload    — requests: "user_name/device_name/timestamp" UTF-8
//!                      responses: status as big-endian minimal-length int
//!                                 (l.b/l.c, zero ⇒ single 0x00 byte)
//! ```
//!
//! A *response-direction* packet whose status is `STOP_SERVICE_STATUS` (304)
//! is still delivered to the request handler — the phone uses it to tell the
//! far end to shut its `RequestHandlerService` down.

use anyhow::{bail, Result};

/// Packet direction byte (`e.h()` / `e.j()`).
pub mod direction {
    pub const REQUEST: u8 = 0;
    pub const RESPONSE: u8 = 1;
}

/// RingFind method byte (`e.f()` / `e.g()` / `e.d()` / `e.e()`).
pub mod method {
    pub const START_RING: u8 = 1;
    pub const STOP_RING: u8 = 2;
    pub const GET_STATUS: u8 = 3;
    pub const STOP_SERVICE: u8 = 4;
}

/// `RingFindState` / notify codes reported to the caller (`b.*`/`c.*` returns).
pub mod ring_state {
    /// `getDeviceStatus` when the ring is active.
    pub const RINGING: i32 = 100;
    /// `getDeviceStatus` when idle.
    pub const IDLE: i32 = 101;
    /// Ring started (posted right after `start ring`).
    pub const STARTED: i32 = 100;
    /// Ring stopped by request.
    pub const STOPPED: i32 = 101;
    /// Generic failure (remote disconnect, audio player error).
    pub const FAILED: i32 = 300;
    /// Audio focus lost.
    pub const FOCUS_LOST: i32 = 301;
    /// Ring auto-timeout elapsed.
    pub const TIMEOUT: i32 = 302;
    /// Aborted by keyguard open or popup close.
    pub const ABORTED: i32 = 303;
    /// In-band "stop the request handler" sentinel (`e.k()` = 304).
    pub const STOP_SERVICE_STATUS: i32 = 304;
}

/// Decoded RingFind packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RingFindPacket {
    /// `[0, 1, "user/device/ts"]` — peer asks this device to start ringing.
    StartRing {
        user_name: String,
        device_name: String,
        timestamp: String,
    },
    /// `[0, 2, "user/device/ts"]` — peer asks to stop ringing.
    StopRing { timestamp: String },
    /// `[0, 3]` — peer asks for the current ring status.
    GetStatus,
    /// `[0, 4]` — peer asks to shut the request service down.
    StopServiceRequest,
    /// `[1, method, status...]` — response/notify record.
    Response { method: u8, status: i32 },
}

/// `l.b` — big-endian minimal-length int encoding (zero ⇒ `[0x00]`).
pub fn encode_status(status: i32) -> Vec<u8> {
    if status == 0 {
        return vec![0];
    }
    let bits = 32 - status.leading_zeros() as usize;
    let len = bits.div_ceil(8);
    (0..len)
        .map(|i| (status >> ((len - 1 - i) * 8)) as u8)
        .collect()
}

/// `l.c` — big-endian accumulation over arbitrary-length byte slice.
pub fn decode_status(bytes: &[u8]) -> i32 {
    bytes
        .iter()
        .fold(0i32, |acc, &b| (acc << 8) | b as i32)
}

fn parse_request_text(payload: &[u8]) -> Result<Vec<String>> {
    let text = std::str::from_utf8(payload).map_err(|_| anyhow::anyhow!("invalid UTF-8"))?;
    Ok(text.split('/').map(str::to_string).collect())
}

impl RingFindPacket {
    /// Serialize to shared-channel bytes.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::StartRing {
                user_name,
                device_name,
                timestamp,
            } => {
                let mut out = vec![direction::REQUEST, method::START_RING];
                out.extend_from_slice(
                    format!("{user_name}/{device_name}/{timestamp}").as_bytes(),
                );
                out
            }
            Self::StopRing { timestamp } => {
                let mut out = vec![direction::REQUEST, method::STOP_RING];
                out.extend_from_slice(
                    format!("userName/deviceName/{timestamp}").as_bytes(),
                );
                out
            }
            Self::GetStatus => vec![direction::REQUEST, method::GET_STATUS],
            Self::StopServiceRequest => vec![direction::REQUEST, method::STOP_SERVICE],
            Self::Response { method, status } => {
                let mut out = vec![direction::RESPONSE, *method];
                out.extend_from_slice(&encode_status(*status));
                out
            }
        }
    }

    /// Decode shared-channel bytes (`RequestReceiver` dispatch logic).
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let bytes = if bytes.len() >= 3
            && matches!(bytes[0], 0x03 | 0x06)
            && matches!(bytes[1], direction::REQUEST | direction::RESPONSE)
        {
            &bytes[1..]
        } else {
            bytes
        };
        if bytes.len() < 2 {
            bail!("ringfind packet too short: {}", bytes.len());
        }
        let (dir, meth, payload) = (bytes[0], bytes[1], &bytes[2..]);
        match dir {
            direction::REQUEST => match meth {
                method::START_RING => {
                    let fields = parse_request_text(payload)?;
                    if fields.len() < 3 {
                        bail!("ringfind start request needs user/device/timestamp");
                    }
                    Ok(Self::StartRing {
                        user_name: fields[0].clone(),
                        device_name: fields[1].clone(),
                        timestamp: fields[2].clone(),
                    })
                }
                method::STOP_RING => {
                    let fields = parse_request_text(payload)?;
                    Ok(Self::StopRing {
                        timestamp: fields.get(2).cloned().unwrap_or_default(),
                    })
                }
                method::GET_STATUS => Ok(Self::GetStatus),
                method::STOP_SERVICE => Ok(Self::StopServiceRequest),
                other => bail!("ringfind unsupported request method {other}"),
            },
            direction::RESPONSE => {
                let status = decode_status(payload);
                if status == ring_state::STOP_SERVICE_STATUS {
                    // `[1, 4, 0x01 0x30]` — tells the request side to stop.
                    return Ok(Self::Response {
                        method: method::STOP_SERVICE,
                        status,
                    });
                }
                Ok(Self::Response {
                    method: meth,
                    status,
                })
            }
            other => bail!("ringfind unsupported direction {other}"),
        }
    }

    /// `RequestReceiver` rule: response-direction packets with status 304 are
    /// routed back into the request handler.
    pub fn is_stop_service_signal(&self) -> bool {
        matches!(
            self,
            Self::StopServiceRequest
                | Self::Response {
                    method: method::STOP_SERVICE,
                    status: ring_state::STOP_SERVICE_STATUS
                }
        )
    }
}

/// Convenience builders mirroring `g.a`/`g.b`/`g.c`/`g.d` PacketLoader classes.
pub mod packets {
    use super::*;

    /// `g.c.b` — start-ring request packet.
    pub fn start_ring_request(user_name: &str, device_name: &str, timestamp_ms: u64) -> Vec<u8> {
        RingFindPacket::StartRing {
            user_name: user_name.to_string(),
            device_name: device_name.to_string(),
            timestamp: timestamp_ms.to_string(),
        }
        .encode()
    }

    /// `g.d.b` — stop-ring request packet.
    pub fn stop_ring_request(timestamp_ms: u64) -> Vec<u8> {
        RingFindPacket::StopRing {
            timestamp: timestamp_ms.to_string(),
        }
        .encode()
    }

    /// `g.c.a` / `g.d.a` / `g.a.a` — response packet for a method.
    pub fn response(method_byte: u8, status: i32) -> Vec<u8> {
        RingFindPacket::Response {
            method: method_byte,
            status,
        }
        .encode()
    }

    /// `g.b.b` — notify the peer to stop its request handler (`[1,4,304]`).
    pub fn stop_service_notify() -> Vec<u8> {
        response(method::STOP_SERVICE, ring_state::STOP_SERVICE_STATUS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_encoding_matches_l_b() {
        assert_eq!(encode_status(0), vec![0x00]);
        assert_eq!(encode_status(100), vec![0x64]);
        assert_eq!(encode_status(101), vec![0x65]);
        assert_eq!(encode_status(300), vec![0x01, 0x2c]);
        assert_eq!(encode_status(304), vec![0x01, 0x30]);
        assert_eq!(encode_status(0x010203), vec![0x01, 0x02, 0x03]);
        assert_eq!(decode_status(&[0x01, 0x30]), 304);
        assert_eq!(decode_status(&[]), 0);
        assert_eq!(decode_status(&encode_status(0x00ff_ee11)), 0x00ff_ee11);
    }

    #[test]
    fn start_ring_roundtrip() {
        let pkt = RingFindPacket::StartRing {
            user_name: "alice".into(),
            device_name: "mi phone".into(),
            timestamp: "1710000000000".into(),
        };
        let bytes = pkt.encode();
        assert_eq!(&bytes[..2], &[0, 1]);
        assert_eq!(RingFindPacket::decode(&bytes).unwrap(), pkt);
    }

    #[test]
    fn stop_ring_roundtrip() {
        let pkt = RingFindPacket::StopRing {
            timestamp: "1710000000001".into(),
        };
        let bytes = pkt.encode();
        assert_eq!(&bytes[..2], &[0, 2]);
        assert_eq!(RingFindPacket::decode(&bytes).unwrap(), pkt);
    }

    #[test]
    fn get_status_and_stop_request_roundtrip() {
        for pkt in [RingFindPacket::GetStatus, RingFindPacket::StopServiceRequest] {
            assert_eq!(RingFindPacket::decode(&pkt.encode()).unwrap(), pkt);
        }
    }

    #[test]
    fn response_roundtrip() {
        let pkt = RingFindPacket::Response {
            method: method::GET_STATUS,
            status: ring_state::RINGING,
        };
        assert_eq!(pkt.encode(), vec![1, 3, 0x64]);
        assert_eq!(RingFindPacket::decode(&pkt.encode()).unwrap(), pkt);
    }

    #[test]
    fn stop_service_signal_detection() {
        let notify = packets::stop_service_notify();
        assert_eq!(notify, vec![1, 4, 0x01, 0x30]);
        let decoded = RingFindPacket::decode(&notify).unwrap();
        assert!(decoded.is_stop_service_signal());
        assert!(RingFindPacket::StopServiceRequest.is_stop_service_signal());
        assert!(!RingFindPacket::GetStatus.is_stop_service_signal());
    }

    #[test]
    fn decode_rejects_malformed() {
        assert!(RingFindPacket::decode(&[]).is_err());
        assert!(RingFindPacket::decode(&[0]).is_err());
        assert!(RingFindPacket::decode(&[9, 9]).is_err());
        assert!(RingFindPacket::decode(&[0, 99]).is_err());
        assert!(RingFindPacket::decode(&[0, 1, b'a']).is_err());
    }
}
