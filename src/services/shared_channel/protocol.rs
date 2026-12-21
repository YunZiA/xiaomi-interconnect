//! `shared_channel` 协议常量与 caller 前缀编解码（对应 `SharedChannelImpl` 与 `SharedChannelReceiver`）。
//!
//! 在线缆层面（`SharedChannelImpl.resolvePacket` / `buildIntent`），Android 会在
//! `Packet.fromBytes(data)` 前附加 1 字节 caller ID，并在向对应业务分发
//! `EXTRA_SHARE_CHANNEL_DATA` 前剥离首字节 `data[0]`。

/// `SharedChannelImpl` 使用的信任等级（对应 `ServerChannelOptions(48)`）。
#[cfg(target_os = "linux")]
pub const SHARED_CHANNEL_TRUST_LEVEL: i32 = 48;

/// 向 `ContinuityChannelManager` 注册的服务名。
pub const SHARED_CHANNEL_SERVICE_NAME: &str = "shared_channel";

/// 单条共享通道消息允许的最大业务载荷长度（原生通道协商约 64 KiB，此处防御性放宽至 128 KiB）。
pub const MAX_SHARED_CHANNEL_FRAME_LEN: usize = 128 * 1024;

pub const CALLER_HEADSET: u8 = 1;
pub const CALLER_DEVICEPROFILE: u8 = 2;
pub const CALLER_RINGFIND: u8 = 3;
pub const CALLER_HEADSET_RESPONSE: u8 = 4;
pub const CALLER_DEVICEPROFILE_RESPONSE: u8 = 5;
pub const CALLER_RINGFIND_RESPONSE: u8 = 6;
pub const CALLER_OPEN_NOTE: u8 = 7;
pub const CALLER_OPEN_CAMERA_SHARING: u8 = 8;
pub const CALLER_SET_TV_REQUEST: u8 = 9;
pub const CALLER_SET_TV_RESPONSE: u8 = 10;
pub const CALLER_GET_TV_REQUEST: u8 = 11;
pub const CALLER_GET_TV_RESPONSE: u8 = 12;
pub const CALLER_CHECK_AUTHORITY: u8 = 13;
pub const CALLER_CHECK_AUTHORITY_RET: u8 = 14;
pub const CALLER_CHECK_CODE: u8 = 15;
pub const CALLER_CHECK_CODE_RET: u8 = 16;

/// 在业务载荷前添加 1 字节 `SharedChannelImpl` caller ID。
pub fn wrap_caller_payload(caller_id: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + data.len());
    out.push(caller_id);
    out.extend_from_slice(data);
    out
}

/// 将入站 caller ID 映射为回复时使用的响应 caller ID（对应 `SharedChannelImpl.resolvePacket`）。
pub fn response_caller_id(caller_id: u8) -> Option<u8> {
    match caller_id {
        CALLER_HEADSET | CALLER_HEADSET_RESPONSE => Some(CALLER_HEADSET_RESPONSE),
        CALLER_DEVICEPROFILE | CALLER_DEVICEPROFILE_RESPONSE => {
            Some(CALLER_DEVICEPROFILE_RESPONSE)
        }
        CALLER_RINGFIND | CALLER_RINGFIND_RESPONSE => Some(CALLER_RINGFIND_RESPONSE),
        CALLER_SET_TV_REQUEST | CALLER_SET_TV_RESPONSE => Some(CALLER_SET_TV_RESPONSE),
        CALLER_GET_TV_REQUEST | CALLER_GET_TV_RESPONSE => Some(CALLER_GET_TV_RESPONSE),
        CALLER_CHECK_AUTHORITY | CALLER_CHECK_AUTHORITY_RET => Some(CALLER_CHECK_AUTHORITY_RET),
        CALLER_CHECK_CODE | CALLER_CHECK_CODE_RET => Some(CALLER_CHECK_CODE_RET),
        _ => None,
    }
}

/// 将已知 caller ID 字节映射到对应的业务处理器名称。
pub fn caller_handler_name(caller_id: u8) -> Option<&'static str> {
    match caller_id {
        CALLER_HEADSET | CALLER_HEADSET_RESPONSE => Some("headset"),
        CALLER_DEVICEPROFILE | CALLER_DEVICEPROFILE_RESPONSE => Some("deviceprofile"),
        CALLER_RINGFIND | CALLER_RINGFIND_RESPONSE => Some("ringfind"),
        CALLER_OPEN_NOTE => Some("open_note"),
        CALLER_OPEN_CAMERA_SHARING => Some("open_camera_sharing"),
        _ => None,
    }
}

/// 检查 `data` 首字节是否为可识别的 `SharedChannelImpl` caller ID，成功时返回 `(caller_id, 业务载荷切片)`。
pub fn unwrap_caller_payload(data: &[u8]) -> Option<(u8, &[u8])> {
    let (&caller_id, rest) = data.split_first()?;
    if rest.is_empty() {
        return None;
    }
    match caller_id {
        CALLER_DEVICEPROFILE | CALLER_DEVICEPROFILE_RESPONSE => {
            (data.len() >= 3 && matches!(rest[0], 0x00 | 0x01)).then_some((caller_id, rest))
        }
        CALLER_RINGFIND | CALLER_RINGFIND_RESPONSE => {
            (data.len() >= 3 && matches!(rest[0], 0x00 | 0x01)).then_some((caller_id, rest))
        }
        CALLER_HEADSET
        | CALLER_HEADSET_RESPONSE
        | CALLER_OPEN_NOTE
        | CALLER_OPEN_CAMERA_SHARING => Some((caller_id, rest)),
        _ => None,
    }
}
