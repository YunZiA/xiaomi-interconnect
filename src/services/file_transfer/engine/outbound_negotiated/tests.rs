//! 模拟手机提供一次性数据端口，控制应答与文件数据分别经真实加密回环传输。

use super::*;
use interconnect_core::sdk::protocol::channel_rpc::{ChannelRpcClient, ChannelRpcServer};
use std::net::{Ipv4Addr, TcpListener};

const WAIT: Duration = Duration::from_secs(5);

fn next(stream: &mut EncryptedChannelStream<'_>) -> TlvExpressFrame {
    let packet = stream.receive_packet(WAIT).unwrap();
    TlvExpressFrame::decode_control(unwrap_packet_bytes(&packet).unwrap()).unwrap()
}

fn reply(stream: &mut EncryptedChannelStream<'_>, tag: i32, body: impl Message) {
    let reply = MiShareFileSendProtocol { tag, body: body.encode_to_vec(), version: 0 }.encode_to_vec();
    send(stream, &wrap_tlv_tag2_frame(&reply)).unwrap();
}

#[derive(Clone, Copy)]
enum Outcome { Complete, WrongConfirmation, Rejected, Cancelled }

fn roundtrip(outcome: Outcome) {
    let root = tempfile::tempdir().unwrap();
    let engine = FileTransferEngine::new(root.path(), root.path());
    let file = root.path().join("fixture.bin");
    let bytes = (0..350_000).map(|n| (n % 251) as u8).collect::<Vec<_>>();
    std::fs::write(&file, &bytes).unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&file, "fixture-job").unwrap();
    engine.begin_outbound_progress(&meta);
    let client = ChannelRpcClient::new();
    let mut server = ChannelRpcServer::from_connection_private_data(
        &client.connection_private_data("fixture.transfer", 2, 2),
    ).unwrap();
    let response = server.open_response().unwrap();
    let job = server.take_socket_job().unwrap();
    let phone = std::thread::spawn(move || {
        let mut channel = job.accept().unwrap();
        let mut stream = EncryptedChannelStream::new(&mut channel.session, channel.transport_key);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let offer = TlvHandshake {
            port_or_channel: i32::from(listener.local_addr().unwrap().port()),
            service_or_key: vec![7;16], connection_count: 8, ..Default::default()
        };
        send(&mut stream, &TlvExpressFrame::Handshake(offer).encode()).unwrap();
        let TlvExpressFrame::Bytes(req) = next(&mut stream) else { panic!("期望文件清单") };
        let proto = MiShareFileSendProtocol::decode(req.data.as_slice()).unwrap();
        assert_eq!(proto.tag, MISHARE_TAG_FILE_SEND_REQUEST);
        let request = MiShareFileSendRequest::decode(proto.body.as_slice()).unwrap();
        let file = &request.file_info[0];
        assert_eq!(file.size, bytes.len() as i64);
        listener.set_nonblocking(true).unwrap();
        let mut data = (0..8).map(|_| listener.accept().unwrap().0).collect::<Vec<_>>();
        let reject = matches!(outcome, Outcome::Rejected);
        reply(&mut stream, MISHARE_TAG_FILE_SEND_RESPONSE, MiShareFileSendRequestResponse {
            task_id: "fixture-approved".into(), reject_reason: i32::from(reject), ..Default::default()
        });
        if reject {
            let _ = stream.flush_packets(Duration::from_millis(250));
            return;
        }
        let TlvExpressFrame::StreamSnd(start) = next(&mut stream) else { panic!("期望文件流声明") };
        assert_eq!(start.file_tag, file.id);
        assert_eq!(start.content_length, -1);
        let stream_id = start.stream_id;
        if matches!(outcome, Outcome::Cancelled) {
            send(&mut stream, &wrap_tlv_tag2_frame(&encode_mishare_cancel_frame("fixture-approved"))).unwrap();
            let _ = stream.flush_packets(Duration::from_millis(250));
            return;
        }
        send(&mut stream, &TlvExpressFrame::StreamRcvBegin(TlvStreamRcvBegin {
            version: 0, stream_id, status: 2,
        }).encode()).unwrap();
        let socket = &mut data[0];
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let cipher = DataCipher::new(&[7;16]).unwrap();
        let mut received = Vec::new();
        loop {
            let mut header = [0;10];
            socket.read_exact(&mut header).unwrap();
            let mut packet = vec![0;DataCipher::payload_len(&header).unwrap()];
            socket.read_exact(&mut packet).unwrap();
            let chunk = cipher.decode(&mut packet, stream_id, received.len() as i64).unwrap();
            if chunk.is_empty() { break; }
            received.extend_from_slice(chunk);
        }
        assert_eq!(received, bytes);
        send(&mut stream, &TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
            version: 0, stream_id, status: 1,
        }).encode()).unwrap();
        let TlvExpressFrame::Bytes(complete) = next(&mut stream) else { panic!("期望完成请求") };
        let proto = MiShareFileSendProtocol::decode(complete.data.as_slice()).unwrap();
        assert_eq!(proto.tag, MISHARE_TAG_FILE_SEND_COMPLETE);
        let task = if matches!(outcome, Outcome::Complete) { "fixture-approved" } else { "another" };
        reply(&mut stream, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE, MiShareFileSendCompleteResponse {
            task_id: task.into(), ..Default::default()
        });
        let _ = stream.flush_packets(Duration::from_millis(250));
    });
    let mut channel = client.connect_socket(Ipv4Addr::LOCALHOST.into(), &response).unwrap();
    let mut control = EncryptedChannelStream::new(&mut channel.session, channel.transport_key);
    let offer = receive_offer(&mut control, || true).unwrap().unwrap();
    let result = engine.send_negotiated(&meta, &file, "示例电脑", &mut control, offer);
    phone.join().unwrap();
    assert_eq!(result.is_ok(), matches!(outcome, Outcome::Complete), "{result:?}");
    let progress = engine.get_progress("fixture-job").unwrap();
    assert_eq!(progress.is_complete, result.is_ok());
    if matches!(outcome, Outcome::Rejected | Outcome::Cancelled) {
        assert_eq!(progress.transferred_bytes, 0);
    }
}

#[test]
fn wlan_requires_both_permission_and_matching_completion() {
    for outcome in [Outcome::Complete, Outcome::WrongConfirmation, Outcome::Rejected, Outcome::Cancelled] {
        roundtrip(outcome);
    }
}

#[test]
fn noncanonical_control_and_exposed_key_are_not_allowed() {
    let frame = TlvExpressFrame::Handshake(TlvHandshake {
        port_or_channel: 12345, service_or_key: b"fixture-test-key".to_vec(), ..Default::default()
    });
    assert!(!format!("{frame:?}").contains("fixture-test-key"));
    let mut bytes = frame.encode();
    assert_eq!(TlvExpressFrame::decode_control(&bytes).unwrap(), frame);
    bytes.push(0);
    assert!(TlvExpressFrame::decode_control(&bytes).is_err());
}
