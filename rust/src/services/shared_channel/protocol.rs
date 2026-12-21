//! `shared_channel` constants recovered from
//! `com.miui.circulate.channel.SharedChannelImpl` and
//! `SharedChannelReceiver`.
//!
//! On the wire (`SharedChannelImpl.resolvePacket` / `buildIntent`), Android
//! prepends a 1-byte caller ID before `Packet.fromBytes(data)` and strips
//! `data[0]` before broadcasting `EXTRA_SHARE_CHANNEL_DATA` to the matching
//! business category.

/// `ServerChannelOptions(48)` trust level used by `SharedChannelImpl`.
pub const SHARED_CHANNEL_TRUST_LEVEL: i32 = 48;

/// Service name registered with `ContinuityChannelManager`.
pub const SHARED_CHANNEL_SERVICE_NAME: &str = "shared_channel";

/// Intent extras broadcast by `SharedChannelImpl` to business receivers.
pub const EXTRA_SHARE_CHANNEL_DEVICE_ID: &str =
    "com.miui.circulate.channel.extra.EXTRA_SHARE_CHANNEL_DEVICE_ID";
pub const EXTRA_SHARE_CHANNEL_ID: &str =
    "com.miui.circulate.channel.extra.EXTRA_SHARE_CHANNEL_ID";
pub const EXTRA_SHARE_CHANNEL_DATA: &str =
    "com.miui.circulate.channel.extra.EXTRA_SHARE_CHANNEL_DATA";

/// Maximum business payload accepted for one shared-channel message. The
/// native channel negotiates a ~64 KiB message limit; round up defensively.
pub const MAX_SHARED_CHANNEL_FRAME_LEN: usize = 128 * 1024;

/// Caller IDs prepended by `SharedChannelImpl.resolvePacket` (`b10`) and
/// stripped by `SharedChannelImpl.buildIntent`.
pub const CALLER_UNKNOWN: u8 = 0;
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
pub const CALLER_REMOTE_CONTROL_RESPONSE: u8 = 20;

/// Prepend the 1-byte `SharedChannelImpl` caller ID to a business payload.
pub fn wrap_caller_payload(caller_id: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + data.len());
    out.push(caller_id);
    out.extend_from_slice(data);
    out
}

/// Map an inbound caller ID to the response caller ID used by
/// `SharedChannelImpl.resolvePacket` when replying.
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

/// Map a caller ID byte to the business handler name, if known.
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

/// Inspect `data` for a leading `SharedChannelImpl` caller ID byte and return
/// `(caller_id, business_slice)` when recognized.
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
