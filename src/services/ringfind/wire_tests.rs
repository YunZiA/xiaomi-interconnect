use crate::services::ringfind::packet::{RingFindPacket, ring_state};
use crate::services::shared_channel::protocol::{
    CALLER_RINGFIND, unwrap_caller_payload, wrap_caller_payload,
};

/// 规范 §5.2：响铃查找经 `shared_channel` 封装后的线格式与状态码往返不变量。
#[test]
fn golden_ringfind_shared_channel_wire_format() {
    let start_pkt = RingFindPacket::StartRing {
        user_name: "demo_user".to_owned(),
        device_name: "DemoPC".to_owned(),
        timestamp: "1700000000000".to_owned(),
    };
    let wrapped = wrap_caller_payload(CALLER_RINGFIND, &start_pkt.encode());
    assert_eq!(wrapped[0], CALLER_RINGFIND);
    assert_eq!(wrapped[1], 0x00, "方向字节：0x00 = 请求");
    assert_eq!(wrapped[2], 0x01, "方法字节：0x01 = StartRing");

    let (caller, inner) = unwrap_caller_payload(&wrapped).expect("unwrap caller");
    assert_eq!(caller, CALLER_RINGFIND);
    let decoded = RingFindPacket::decode(inner).expect("decode StartRing");
    assert_eq!(decoded, start_pkt);

    // 校验 100 / 101 / 303 状态码编码长度（最小大端整数表示）
    assert_eq!(
        RingFindPacket::Response {
            method: 0x01,
            status: ring_state::RINGING
        }
        .encode(),
        vec![0x01, 0x01, 0x64]
    );
    assert_eq!(
        RingFindPacket::Response {
            method: 0x01,
            status: ring_state::IDLE
        }
        .encode(),
        vec![0x01, 0x01, 0x65]
    );
    assert_eq!(
        RingFindPacket::Response {
            method: 0x01,
            status: ring_state::STOP_RING_BY_USER
        }
        .encode(),
        vec![0x01, 0x01, 0x01, 0x2F]
    );
}
