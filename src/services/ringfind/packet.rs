//! RingFind (`com.miui.circulate.ringfind.sc`) shared-channel packet codec.
//!
//! Wire layout (`d.java` constants + `g.java` PacketLoader + request receiver):
//!
//! ```text
//! byte 0: direction  — 0 = request, 1 = response/notify
//! byte 1: method     — 1 = start ring, 2 = stop ring,
//!                      3 = get status, 4 = stop service
//! rest  : payload    — requests: "user_name/device_name/timestamp" UTF-8
//!                      responses: status as big-endian minimal-length int
//!                                 (`h.b`/`h.c`, zero ⇒ single 0x00 byte)
//! ```
//!
//! A *response-direction* packet whose status is `STOP_SERVICE_STATUS` (304)
//! is still delivered to the request handler — the phone uses it to tell the
//! far end to shut its `RequestHandlerService` down.

use anyhow::{bail, Result};

/// Packet direction byte (`d.h()` / `d.j()`).
pub mod direction {
    pub const REQUEST: u8 = 0;
    pub const RESPONSE: u8 = 1;
}

/// RingFind method byte (`d.f()` / `d.g()` / `d.d()` / `d.e()`).
pub mod method {
    pub const START_RING: u8 = 1;
    pub const STOP_RING: u8 = 2;
    pub const GET_STATUS: u8 = 3;
    pub const STOP_SERVICE: u8 = 4;
}

/// `DeviceConstants$RingFindState` values reported to the caller.
pub mod ring_state {
    /// Operation succeeded.
    pub const OK: i32 = 0;
    /// `getDeviceStatus` when the ring is active.
    pub const RINGING: i32 = 100;
    /// `getDeviceStatus` when idle.
    pub const IDLE: i32 = 101;
    /// Generic RingFind error.
    pub const ERROR: i32 = 200;
    /// The peer does not support RingFind.
    pub const NOT_SUPPORT: i32 = 201;
    /// Ring was interrupted.
    pub const RING_INTERRUPT: i32 = 300;
    /// Ring stopped after losing audio focus.
    pub const LOSS_AUDIO_FOCUS: i32 = 301;
    /// Ring auto-timeout elapsed.
    pub const RING_TIMEOUT: i32 = 302;
    /// Ring stopped by the user.
    pub const STOP_RING_BY_USER: i32 = 303;
    /// In-band "stop the request handler" sentinel (`d.k()` = 304).
    pub const STOP_SERVICE_STATUS: i32 = 304;

    /// User-facing messages for terminal/error statuses; ordinary ringing,
    /// idle, and the internal stop-service sentinel do not produce a toast.
    pub fn user_message(status: i32) -> Option<&'static str> {
        match status {
            ERROR => Some("对方响铃查找失败"),
            NOT_SUPPORT => Some("对方设备不支持响铃查找"),
            RING_INTERRUPT => Some("对方响铃已中断"),
            LOSS_AUDIO_FOCUS => Some("对方因音频焦点丢失停止响铃"),
            RING_TIMEOUT => Some("对方响铃查找超时"),
            STOP_RING_BY_USER => Some("对方已手动停止响铃"),
            OK | RINGING | IDLE | STOP_SERVICE_STATUS => None,
            _ => None,
        }
    }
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

/// `h.b` — big-endian minimal-length int encoding (zero ⇒ `[0x00]`).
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

/// `h.c` — big-endian accumulation over arbitrary-length byte slice.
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

    /// `g.c.a` / `g.d.a` / `g.a.a` — response packet for a method.
    pub fn response(method_byte: u8, status: i32) -> Vec<u8> {
        RingFindPacket::Response {
            method: method_byte,
            status,
        }
        .encode()
    }

}

