//! 在本地加密流中控制对端回包与本地提交的顺序，覆盖文件数据和终态帧交界处。

use super::*;
use std::{net::Ipv4Addr, sync::mpsc};

const WAIT: Duration = Duration::from_secs(3);
const LEN: usize = CHANNEL_FILE_DATA_CHUNK_LEN + 1234;
const CANCEL: &[u8] = b"fixture-cancel";

fn success() -> Vec<u8> {
    wrap_file_stream_state(0, 3, 0xffff)
}

fn abort() -> Vec<u8> {
    wrap_file_stream_state(0, 4, 0xffff)
}

/// 对端收齐文件后只发送指定的控制帧，不会再对本地提交补发确认。
fn transfer(
    before_data: Option<Vec<u8>>,
    after_data: Vec<Vec<u8>>,
    validate: anyhow::Result<()>,
) -> anyhow::Result<usize> {
    let listener = XiaomiKcpListener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let mut sender = XiaomiKcpSession::connect(listener.local_addr().unwrap()).unwrap();
    let key = [0x45; 32];
    let mut stream = EncryptedChannelStream::new(&mut sender, key);
    let meta = wrap_packet_file_metadata(LEN, "application/octet-stream", "fixture.bin").unwrap();
    stream.send_control_packet(&meta).unwrap();
    let mut receiver = listener.accept(WAIT).unwrap();
    let mut peer = EncryptedChannelStream::new(&mut receiver, key);
    assert_eq!(peer.receive_packet(WAIT).unwrap(), meta);
    peer.send_control_packet(&wrap_file_stream_state(0, 2, 0xffff))
        .unwrap();
    let permit = stream.receive_packet(WAIT).unwrap();
    if let Some(frame) = before_data {
        peer.send_control_packet(&frame).unwrap();
    }

    let (sent, ready) = mpsc::channel();
    let expected_commit = if validate.is_ok() { success() } else { abort() };
    let worker = thread::spawn(move || {
        let mut peer = EncryptedChannelStream::new(&mut receiver, key);
        let mut received = 0;
        while received < LEN {
            let packet = peer.receive_packet(WAIT).unwrap();
            let block = parse_file_stream_data(&packet).unwrap();
            assert_eq!(block.offset, received);
            assert!(block.data.iter().all(|&byte| byte == 0x5a));
            received += block.data.len();
        }
        assert_eq!(received, LEN);
        for frame in &after_data {
            peer.send_control_packet(frame).unwrap();
        }
        sent.send(()).unwrap();
        let cancelled = after_data.contains(&abort()) || after_data.iter().any(|f| f == CANCEL);
        if !cancelled {
            assert_eq!(peer.receive_packet(WAIT).unwrap(), expected_commit);
        }
        peer.flush_packets(WAIT).unwrap();
    });
    let mut validated = false;
    let result = stream.send_from_reader_with_hooks(
        &mut vec![0x5a; LEN].as_slice(),
        LEN,
        &permit,
        Duration::from_millis(300),
        |_, _| true,
        |frame| {
            if frame == CANCEL {
                return OutboundStreamControlAction::Abort {
                    reply: None,
                    reason: "对端取消".into(),
                };
            }
            OutboundStreamControlAction::Ignore
        },
        |_| {
            // 提交前等待对端完成发送，避免依赖线程调度或固定休眠来制造早到确认。
            ready.recv_timeout(WAIT).unwrap();
            validated = true;
            validate
        },
    );
    worker.join().unwrap();
    assert!(validated);
    result
}

#[test]
fn retains_success_received_after_last_block_before_commit() {
    assert_eq!(transfer(None, vec![success()], Ok(())).unwrap(), LEN);
}

#[test]
fn interleaved_control_does_not_clear_early_success() {
    let frames = vec![success(), b"fixture-interleaved-control".to_vec()];
    assert_eq!(transfer(None, frames, Ok(())).unwrap(), LEN);
}

#[test]
fn success_before_data_cannot_confirm_the_transfer() {
    let err = transfer(Some(success()), vec![], Ok(())).unwrap_err();
    assert!(is_kcp_timeout(&err), "{err:#}");
}

#[test]
fn transport_acks_alone_cannot_confirm_the_transfer() {
    let err = transfer(None, vec![], Ok(())).unwrap_err();
    assert!(is_kcp_timeout(&err), "{err:#}");
}

#[test]
fn unrelated_packet_or_item_cannot_confirm_the_transfer() {
    let unrelated = vec![
        wrap_file_stream_state(7, 3, 0xffff),
        wrap_file_stream_state(0, 3, 1),
    ];
    let err = transfer(None, unrelated, Ok(())).unwrap_err();
    assert!(is_kcp_timeout(&err), "{err:#}");
}

#[test]
fn early_success_does_not_override_peer_abort() {
    let err = transfer(None, vec![success(), abort()], Ok(())).unwrap_err();
    assert!(err.to_string().contains("state=4"), "{err:#}");
}

#[test]
fn early_success_does_not_override_business_cancellation() {
    let err = transfer(None, vec![success(), CANCEL.to_vec()], Ok(())).unwrap_err();
    assert_eq!(err.to_string(), "对端取消");
}

#[test]
fn early_success_does_not_bypass_local_validation_or_abort_frame() {
    let failure = Err(anyhow::anyhow!("测试校验失败"));
    let err = transfer(None, vec![success()], failure).unwrap_err();
    assert_eq!(err.to_string(), "测试校验失败");
}
