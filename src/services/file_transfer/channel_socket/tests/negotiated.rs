//! 认证通道握手后的文件协议回归。探测只在本机回环进行，不需要用户账号或实际网卡。

use super::*;
use crate::services::file_transfer::{
    channel_inbound::wrap_tlv_tag2_frame, protocol::wlan_express::DataCipher,
};
use std::{io::Write, net::TcpStream};

fn send(stream: &mut EncryptedChannelStream<'_>, payload: &[u8]) {
    stream.send_control_packet(&wrap_packet_bytes(payload).unwrap()).unwrap();
}

fn receive(stream: &mut EncryptedChannelStream<'_>) -> TlvExpressFrame {
    let packet = stream.receive_packet(WAIT).unwrap();
    TlvExpressFrame::decode(unwrap_packet_bytes(&packet).unwrap()).unwrap()
}

fn expect_message(stream: &mut EncryptedChannelStream<'_>, tag: i32) {
    let TlvExpressFrame::Bytes(bytes) = receive(stream) else { panic!("期望收到业务应答") };
    assert_eq!(MiShareFileSendProtocol::decode(bytes.data.as_slice()).unwrap().tag, tag);
}

#[test]
fn single_admission_survives_duplicate_requests_and_reversed_multiple_streams() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(FileTransferEngine::new(root.path().join("files"), root.path()));
    engine.set_inbound_enabled(true);
    engine.set_express_enabled(false);
    let count = Arc::new(AtomicUsize::new(0));
    let confirmed = count.clone();
    engine.install_confirmation_handler(Arc::new(move |request| {
        assert!(!request.network_switch);
        confirmed.fetch_add(1, Ordering::SeqCst);
        assert!(request.reply.unwrap().decide(true));
    }));
    let (mut channel, stop, worker) = channel_pair(&engine, true);
    let mut control = EncryptedChannelStream::new(&mut channel.session, channel.transport_key);
    let TlvExpressFrame::Handshake(offer) = receive(&mut control) else { panic!("缺少握手") };
    assert_eq!(offer.connection_count, 1);
    let mut data = TcpStream::connect((Ipv4Addr::LOCALHOST, offer.port_or_channel as u16)).unwrap();
    let cipher = DataCipher::new(&offer.service_or_key).unwrap();
    let files = [
        ("first.bin", "fixture-first", vec![2; 401]),
        ("second.bin", "fixture-second", vec![0x35; 2*1024*1024+123]),
    ];
    let request = MiShareFileSendRequest {
        request_id: 1, job_id: "fixture-job".into(),
        file_info: files.iter().map(|(name,tag,bytes)| MiShareFileInfo {
            id: (*tag).into(), name: (*name).into(), size: bytes.len() as i64,
            hash: hex::encode(Sha256::digest(bytes)), ..Default::default()
        }).collect(), ..Default::default()
    };
    let payload = wrap_tlv_tag2_frame(&MiShareFileSendProtocol {
        tag: MISHARE_TAG_FILE_SEND_REQUEST, version: 0, body: request.encode_to_vec(),
    }.encode_to_vec());
    send(&mut control, &payload);
    expect_message(&mut control, MISHARE_TAG_FILE_SEND_RESPONSE);
    send(&mut control, &payload);
    for (index,(name,tag,bytes)) in files.iter().rev().enumerate() {
        let id = index as i32 + 1;
        let request = TlvExpressFrame::StreamSnd(TlvStreamSnd {
            version: 0, stream_id: id, content_length: -1, header: Vec::new(),
            filename: name.to_string(), file_tag: tag.to_string(),
        });
        send(&mut control, &request.encode());
        assert!(matches!(receive(&mut control), TlvExpressFrame::StreamRcvBegin(b) if b.stream_id == id));
        let mut offset = 0;
        for bytes in bytes.chunks(2*1024*1024).chain(std::iter::once(&[][..])) {
            data.write_all(&cipher.encode(id, offset, bytes).unwrap()).unwrap();
            offset += bytes.len() as i64;
        }
        assert!(matches!(receive(&mut control), TlvExpressFrame::StreamRcvEnd(e) if e.stream_id == id && e.status == 1));
        assert_eq!(std::fs::read(engine.download_dir().join(name)).unwrap(), *bytes);
    }
    send(&mut control, &wrap_tlv_tag2_frame(&MiShareFileSendProtocol {
        tag: MISHARE_TAG_FILE_SEND_COMPLETE, version: 0,
        body: MiShareFileSendComplete { request_id: 2, job_id: request.job_id }.encode_to_vec(),
    }.encode_to_vec()));
    expect_message(&mut control, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE);
    stop.request_stop();
    worker.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let records = engine.list_transfers();
    assert_eq!(records.len(), files.len());
    assert!(records.iter().all(|t| t.is_complete && !t.failed && t.transport_channel == "Wi-Fi"));
}

#[test]
fn stop_or_corruption_discards_partial_data_and_allows_a_fresh_attempt() {
    use crate::services::file_transfer::engine::TransferPhase;
    enum Attempt { Cancel, Tamper, Success }
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(FileTransferEngine::new(root.path().join("files"), root.path()));
    engine.set_express_enabled(false);
    engine.install_confirmation_handler(Arc::new(|r| assert!(r.reply.unwrap().decide(true))));
    let request = MiShareFileSendRequest {
        request_id: 1, job_id: "fixture-job".into(),
        file_info: vec![MiShareFileInfo {
            id: "fixture-id".into(), name: "retry.bin".into(), size: 6,
            hash: hex::encode(Sha256::digest(b"abcdef")), ..Default::default()
        }], ..Default::default()
    };
    for attempt in [Attempt::Cancel, Attempt::Tamper, Attempt::Success] {
        let (mut channel, stop, worker) = channel_pair(&engine, true);
        let mut control = EncryptedChannelStream::new(&mut channel.session, channel.transport_key);
        let TlvExpressFrame::Handshake(offer) = receive(&mut control) else { panic!("缺少握手") };
        let mut data = TcpStream::connect((Ipv4Addr::LOCALHOST, offer.port_or_channel as u16)).unwrap();
        let cipher = DataCipher::new(&offer.service_or_key).unwrap();
        send(&mut control, &wrap_tlv_tag2_frame(&MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST, version: 0, body: request.encode_to_vec(),
        }.encode_to_vec()));
        expect_message(&mut control, MISHARE_TAG_FILE_SEND_RESPONSE);
        let record = engine.list_transfers().into_iter().find(|t| !t.phase.is_terminal()).unwrap();
        send(&mut control, &TlvExpressFrame::StreamSnd(TlvStreamSnd {
            version: 0, stream_id: 1, content_length: -1, header: Vec::new(),
            filename: "retry.bin".into(), file_tag: "fixture-id".into(),
        }).encode());
        assert!(matches!(receive(&mut control), TlvExpressFrame::StreamRcvBegin(_)));
        data.write_all(&cipher.encode(1, 0, b"abc").unwrap()).unwrap();
        let expected = match attempt {
            Attempt::Cancel => {
                engine.request_cancel(&record.transfer_id);
                TransferPhase::Cancelled
            }
            Attempt::Tamper => {
                let mut frame = cipher.encode(1, 3, b"def").unwrap();
                *frame.last_mut().unwrap() ^= 1;
                data.write_all(&frame).unwrap();
                TransferPhase::Failed
            }
            Attempt::Success => {
                data.write_all(&cipher.encode(1, 3, b"def").unwrap()).unwrap();
                data.write_all(&cipher.encode(1, 6, &[]).unwrap()).unwrap();
                TransferPhase::Completed
            }
        };
        let TlvExpressFrame::StreamRcvEnd(end) = receive(&mut control) else { panic!("缺少结束状态") };
        assert_eq!(end.status == 1, expected == TransferPhase::Completed);
        stop.request_stop();
        worker.join().unwrap();
        assert_eq!(engine.get_progress(&record.transfer_id).unwrap().phase, expected);
        let saved = std::fs::read_dir(engine.download_dir()).unwrap().count();
        assert_eq!(saved, usize::from(expected == TransferPhase::Completed));
    }
    assert_eq!(std::fs::read(engine.download_dir().join("retry.bin")).unwrap(), b"abcdef");
}
