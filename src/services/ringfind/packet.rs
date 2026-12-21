//! RingFind（`com.miui.circulate.ringfind.sc`）共享通道报文编解码器。
//!
//! 线缆布局（对应 `d.java` 常量、`g.java` PacketLoader 与请求接收器）：
//!
//! ```text
//! byte 0: direction  — 0 = 请求（request）, 1 = 响应/通知（response/notify）
//! byte 1: method     — 1 = 开始响铃, 2 = 停止响铃, 3 = 查询状态, 4 = 停止服务
//! rest  : payload    — 请求："user_name/device_name/timestamp" UTF-8 字符串
//!                      响应：大端最短长度有符号整数状态码（对应 `h.b`/`h.c`，0 编码为单字节 0x00）
//! ```
//!
//! 状态码为 `STOP_SERVICE_STATUS`（304）的*响应方向*报文仍会投递给请求端处理器，
//! 手机端借此通知远端关闭其 `RequestHandlerService`。

use anyhow::{bail, Result};

/// WLAN 与 BLE 共用的响铃业务载荷；时间戳由宿主在发出用户命令时提供。
pub(crate) fn shared_command(
    uid: &str,
    device_name: &str,
    timestamp: String,
    start: bool,
) -> Vec<u8> {
    let packet = if start {
        RingFindPacket::StartRing {
            user_name: uid.into(),
            device_name: device_name.into(),
            timestamp,
        }
    } else {
        RingFindPacket::StopRing { timestamp }
    };
    crate::services::shared_channel::protocol::wrap_caller_payload(
        crate::services::shared_channel::protocol::CALLER_RINGFIND,
        &packet.encode(),
    )
}

/// 报文方向字节（对应 `d.h()` / `d.j()`）。
pub mod direction {
    pub const REQUEST: u8 = 0;
    pub const RESPONSE: u8 = 1;
}

/// RingFind 方法字节（对应 `d.f()` / `d.g()` / `d.d()` / `d.e()`）。
pub mod method {
    pub const START_RING: u8 = 1;
    pub const STOP_RING: u8 = 2;
    pub const GET_STATUS: u8 = 3;
    pub const STOP_SERVICE: u8 = 4;
}

/// 上报给调用方的状态码（对应 `DeviceConstants$RingFindState`）。
pub mod ring_state {
    /// 操作成功。
    pub const OK: i32 = 0;
    /// `getDeviceStatus`：正在响铃。
    pub const RINGING: i32 = 100;
    /// `getDeviceStatus`：处于空闲状态。
    pub const IDLE: i32 = 101;
    /// 通用响铃查找失败错误。
    pub const ERROR: i32 = 200;
    /// 对端设备不支持响铃查找。
    pub const NOT_SUPPORT: i32 = 201;
    /// 响铃被中断。
    pub const RING_INTERRUPT: i32 = 300;
    /// 因丢失音频焦点而停止响铃。
    pub const LOSS_AUDIO_FOCUS: i32 = 301;
    /// 响铃超时自动停止。
    pub const RING_TIMEOUT: i32 = 302;
    /// 用户手动停止响铃。
    pub const STOP_RING_BY_USER: i32 = 303;
    /// 带内“停止请求处理器”哨兵值（对应 `d.k()` = 304）。
    pub const STOP_SERVICE_STATUS: i32 = 304;

    /// 终态/错误状态的面向用户提示文案；正常响铃、空闲及内部停止服务哨兵不生成提示。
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

/// 解码后的 RingFind 报文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RingFindPacket {
    /// `[0, 1, "user/device/ts"]`：对端请求本机开始响铃。
    StartRing {
        user_name: String,
        device_name: String,
        timestamp: String,
    },
    /// `[0, 2, "user/device/ts"]`：对端请求停止响铃。
    StopRing { timestamp: String },
    /// `[0, 3]`：对端查询当前响铃状态。
    GetStatus,
    /// `[0, 4]`：对端请求关闭响铃请求服务。
    StopServiceRequest,
    /// `[1, method, status...]`：响应或状态通知报文。
    Response { method: u8, status: i32 },
}

/// 对应 `h.b`：大端最短长度整数编码（`0` 编码为单字节 `[0x00]`）。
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

/// 对应 `h.c`：按大端字节序从任意长度字节切片还原整数状态码。
pub fn decode_status(bytes: &[u8]) -> i32 {
    bytes.iter().fold(0i32, |acc, &b| (acc << 8) | b as i32)
}

fn parse_request_text(payload: &[u8]) -> Result<Vec<String>> {
    let text = std::str::from_utf8(payload).map_err(|_| anyhow::anyhow!("invalid UTF-8"))?;
    Ok(text.split('/').map(str::to_string).collect())
}

impl RingFindPacket {
    /// 序列化为共享通道字节流。
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::StartRing {
                user_name,
                device_name,
                timestamp,
            } => {
                let mut out = vec![direction::REQUEST, method::START_RING];
                out.extend_from_slice(format!("{user_name}/{device_name}/{timestamp}").as_bytes());
                out
            }
            Self::StopRing { timestamp } => {
                let mut out = vec![direction::REQUEST, method::STOP_RING];
                out.extend_from_slice(format!("userName/deviceName/{timestamp}").as_bytes());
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

    /// 从共享通道字节流解码（对应 `RequestReceiver` 分派逻辑；兼容带 1 字节 caller 前缀的切片）。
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
                    // `[1, 4, 0x01, 0x30]`：通知请求端停止响铃查找服务。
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

    /// 对应 `RequestReceiver` 规则：状态码为 304 的响应方向报文同样路由为停止服务信号。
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

/// 便捷构造方法（对应 `g.a`/`g.b`/`g.c`/`g.d` PacketLoader 类）。
pub mod packets {
    use super::*;

    /// 构造指定方法字节与状态码的响应报文（对应 `g.c.a` / `g.d.a` / `g.a.a`）。
    pub fn response(method_byte: u8, status: i32) -> Vec<u8> {
        RingFindPacket::Response {
            method: method_byte,
            status,
        }
        .encode()
    }
}
