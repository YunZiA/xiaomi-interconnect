//! 只记录投屏控制元数据。设备关联号使用进程内随机种子，字段摘要不读取字符串内容。
use super::*;
use std::{
    hash::{BuildHasher, RandomState},
    sync::LazyLock,
    time::Instant,
};

pub(super) fn anonymous(peer: &str) -> u64 {
    static HASH: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    HASH.hash_one(peer)
}

fn structure(mut bytes: &[u8]) -> Vec<(u32, u8)> {
    use prost::encoding::{decode_key, skip_field, DecodeContext};
    let mut fields = Vec::new();
    while !bytes.is_empty() && fields.len() < 24 {
        let Ok((tag, wire)) = decode_key(&mut bytes) else {
            break;
        };
        fields.push((tag, wire as u8));
        if skip_field(wire, tag, &mut bytes, DecodeContext::default()).is_err() {
            break;
        }
    }
    fields
}

pub(crate) fn packet(
    peer: &str,
    lease: interconnect_core::sdk::ChannelLeaseKey,
    direction: &str,
    status: &str,
    mut bytes: &[u8],
) {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    let peer = anonymous(peer);
    while !bytes.is_empty() {
        let Ok((msg, len)) = MirrorCastMessage::decode_prefix(bytes) else {
            tracing::warn!(peer,?lease,direction,status,len=bytes.len(),kind=?bytes.first(),"投屏帧解析失败");
            break;
        };
        let body = &bytes[MESSAGE_CONVERT_HEADER_LEN..len];
        bytes = &bytes[len..];
        use MirrorCastMessage::*;
        let mut event = None;
        let mut action = None;
        let mut configuration = None;
        let mut source = None;
        let mut value = None;
        let (session_id, screen_id) = match &msg {
            SimpleEvent(e) => {
                event = Some(e.event);
                if matches!(e.event, 16 | 17 | 27) {
                    if let Some(proto_simple_event::Value::VUint32(v)) = e.value {
                        value = Some(v)
                    }
                }
                (Some(e.session_id), None)
            }
            ScreenAction(a) => {
                action = Some(a.action);
                source = Some(a.open_mirror_screen_from);
                (Some(a.session_id), Some(a.screen_id))
            }
            ScreenConfigurationChanged(c) => {
                configuration = Some(c.configuration);
                source = Some(c.on_create_from);
                (Some(c.session_id), Some(c.screen_id))
            }
            UpdateMirrorPort(p) => (Some(p.session_id), Some(p.screen_id)),
            RequestAppScreen(p) => {
                action = Some(p.request_type);
                source = i32::try_from(p.screen_from).ok();
                (None, Some(p.screen_id))
            }
            Heartbeat | Finger(_) | Mouse(_) | Keyboard(_) if status != "failed" => continue,
            _ => (None, None),
        };
        let fields =
            matches!(msg, Raw { .. } | SimpleEvent(_) | ScreenAction(_)).then(|| structure(body));
        info!(
            peer,
            ?lease,
            ms = START.elapsed().as_millis() as u64,
            direction,
            status,
            kind = msg.msg_type(),
            len,
            ?event,
            ?value,
            ?action,
            ?configuration,
            ?source,
            ?session_id,
            ?screen_id,
            ?fields,
            "mirror:cast"
        );
    }
}

#[test]
fn summary_omits_values_and_bounds_work() {
    assert_eq!(structure(&[8, 42, 18, 3, 1, 2, 3]), vec![(1, 0), (2, 2)]);
    assert_eq!(structure(&[8, 1].repeat(100)).len(), 24);
    assert!(structure(&[255]).is_empty());
}
