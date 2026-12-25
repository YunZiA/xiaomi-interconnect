//! 在回环网卡运行真实 KCP 与通道协商，仅替换平台入组操作。

use super::*;
use crate::transport::p2p::{FakeDriver, P2pPolicy, P2pPreference};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{
        receive_encrypted_business_packet, unwrap_packet_bytes, ChannelRpcClient, ChannelRpcServer,
    },
    driver_api::StopToken,
    service_contract::inline::InlineBusinessRegistry,
    session::ble_business::business_request,
    wire::{
        kcp::{XiaomiKcpListener, XiaomiKcpSession},
        logical_channel::{
            decode_protocol_logical_frame, encode_connected_payload_v2,
            encode_protocol_miconnect_frame,
        },
        netbus_frame::*,
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(3);

struct Services;
impl P2pServices for Services {
    fn accepts(&self, service: &str) -> bool {
        matches!(service, "fixture.primary" | "fixture.secondary")
    }
    fn serve_socket(&self, _: P2pSocket) -> anyhow::Result<()> {
        panic!("未协商数据通道")
    }
    fn renew_on_keepalive(&self, _: &str) -> bool {
        false
    }
    fn shared_link_active(
        &self,
        _: Option<&crate::domain::peer::PeerIdentity>,
        _: SocketAddr,
    ) -> bool {
        false
    }
}

pub(super) fn client() -> P2pClient {
    P2pClient::new(
        Arc::new(P2pPolicy::default()),
        StopToken::default(),
        Arc::new(Services),
        InlineBusinessRegistry::default(),
    )
}

pub(super) fn keys() -> DirectionalD2dKeys {
    DirectionalD2dKeys::from_shared_session_key([7; 32])
}

pub(super) fn frame(local: u8, remote: u8, id: u32, inner: LogiConnInnerFrame) -> LogiConnFrame {
    let bytes = encode_protocol_miconnect_frame(local, remote, id, &inner, Some(&keys())).unwrap();
    decode_miconnect_frame(&bytes)
        .unwrap()
        .frame_v0
        .unwrap()
        .logi_conn_frames
        .remove(0)
}

pub(super) fn request(service: &str, data: Vec<u8>) -> LogiConnRequestFrame {
    business_request(false, service.into(), data, 0x30, 15_000, 128)
}

pub(super) fn policy(restored: Arc<AtomicBool>) -> P2pPolicy {
    P2pPolicy::new(
        Arc::new(FakeDriver {
            joins: Default::default(),
            restored,
            stop_after_join: false,
        }),
        P2pPreference::Always,
    )
}

fn dial<'a>(
    channel: &'a ChannelRpcClient,
    keys: &'a DirectionalD2dKeys,
    resume: bool,
) -> P2pDial<'a> {
    P2pDial {
        opening: if resume {
            P2pOpening::Resume {
                local: 3,
                remote: 8,
                id: 77,
            }
        } else {
            P2pOpening::New { networking: None }
        },
        request: request(
            "fixture.primary",
            channel.connection_private_data("fixture", 2, 2),
        ),
        channel,
        keys: Some(keys),
        peer_key_index: None,
        credential: None,
        identity: None,
        fallback_short_id: [1, 2, 3, 4],
        device_name: "fixture",
        device_type: 4,
    }
}

fn accept_physical(
    listener: XiaomiKcpListener,
    direct: bool,
    device_type: u32,
    result_code: u32,
) -> XiaomiKcpSession {
    let mut session = listener.accept(WAIT).unwrap();
    let msg = session.receive_message(WAIT).unwrap();
    let packet = decode_trans_packet(&msg).unwrap();
    let physical = decode_miconnect_frame(packet.payload)
        .unwrap()
        .frame_v0
        .unwrap()
        .phys_conn_frame
        .unwrap();
    let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)) = physical.frame else {
        panic!("未收到物理同步")
    };
    assert_eq!(
        (request.local_medium_type, request.request_medium_group),
        if direct { (32, 32) } else { (256, 128) }
    );
    assert_eq!(request.device_info.unwrap().device_type, device_type);
    let reply = build_miconnect_physical_sync_response(
        1,
        PhysConnSyncDeviceInfoResponseFrame {
            timestamp_ms: 1,
            result_code,
            device_info: Some(DeviceInfo {
                device_id: "AABBCCDD".into(),
                device_name: "fixture".into(),
                device_type: 4,
                ..Default::default()
            }),
            local_medium_type: 32,
            ..Default::default()
        },
    )
    .unwrap();
    session
        .send_message(&encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &reply).unwrap())
        .unwrap();
    session
}

fn logical(session: &mut XiaomiKcpSession) -> (LogiConnFrame, LogiConnInnerFrame) {
    let msg = session.receive_message(WAIT).unwrap();
    let payload = decode_trans_packet(&msg).unwrap().payload;
    let frame = decode_miconnect_frame(payload)
        .unwrap()
        .frame_v0
        .unwrap()
        .logi_conn_frames
        .remove(0);
    let inner = decode_protocol_logical_frame(&frame, Some(&keys())).unwrap();
    (frame, inner)
}

fn device_info() -> crate::wire::sync_frame::TrustedDeviceInfoFrame {
    crate::wire::sync_frame::TrustedDeviceInfoFrame {
        device_id: "fixture-device".into(),
        adv_key: vec![3; 32],
        ..Default::default()
    }
}

fn exchange_networking(
    control: &mut XiaomiKcpSession,
    root: &LogiConnFrame,
    inner: LogiConnInnerFrame,
    private: &[u8],
    medium: u32,
) -> u8 {
    use crate::{
        session::ble_business::encode_networking_packet,
        wire::{
            logical_channel::encode_logical_transport_packet, sync_frame::build_device_info_reply,
        },
    };
    use logi_conn_inner_frame::Frame;
    let Some(Frame::SyncInfo(sync)) = inner.frame else {
        panic!("缺少根线路快连")
    };
    assert_eq!(
        sync.service_name,
        crate::session::constants::MESSAGE_CENTER_SYNC_SERVICE
    );
    assert_eq!(root.local_id, 1);
    let Some(Frame::Request(request)) = super::handoff::embedded_request(&sync, &keys()).unwrap().frame else {
        panic!("缺少根线路业务请求");
    };
    assert_eq!(request.request_conn_type, medium);
    control
        .send_message(
            &encode_logical_transport_packet(
                8,
                1,
                root.logi_conn_id,
                &super::handoff::accepted_response(),
                Some(&keys()),
            )
            .unwrap(),
        )
        .unwrap();
    let (_, ack) = logical(control);
    assert!(matches!(ack.frame, Some(Frame::ResponseAck(_))));
    let msg = control.receive_message(WAIT).unwrap();
    let request = decode_trans_packet(&msg).unwrap();
    assert_eq!(request.data_type, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2);
    assert_eq!(decode_phys_reuse_payload_v2(request.payload).unwrap().0, 8);
    let reply = build_device_info_reply(0, Some(device_info())).unwrap();
    control
        .send_message(&encode_networking_packet(1, &reply, &keys()).unwrap())
        .unwrap();
    let (child, inner) = logical(control);
    assert_eq!(child.local_id, 2);
    assert_ne!(child.logi_conn_id, root.logi_conn_id);
    let Some(Frame::SyncInfo(sync)) = inner.frame else {
        panic!("缺少子路由快连")
    };
    let request = super::handoff::embedded_request(&sync, &keys()).unwrap();
    let Some(Frame::Request(request)) = request.frame else {
        panic!("缺少业务请求")
    };
    assert_eq!(request.private_data, private);
    assert_eq!(request.request_conn_type, medium);
    assert_eq!((request.trust_level, request.timeout), (48, 15_000));
    child.local_id as u8
}

fn round_trip(resume: bool, networking: bool, device_type: u32) {
    use logi_conn_inner_frame::Frame;
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let mut info = device_info();
    info.device_type = device_type.try_into().unwrap();
    let credential = ("fixture-account".into(), vec![1, 2, 3]);
    let mut dial = dial(&channel, &session_keys, resume);
    let direct = resume || device_type == 14;
    dial.device_type = device_type;
    if device_type == 14 {
        dial.request.request_conn_type = 32;
        dial.request.private_data = channel.connection_private_data_for_device("fixture.mac", 5, 2, 14);
    }
    let medium = dial.request.request_conn_type;
    if networking {
        dial.opening = P2pOpening::New {
            networking: Some(&info),
        };
        dial.credential = Some(&credential);
        dial.peer_key_index = Some(9);
    }
    let private = dial.request.private_data.clone();
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, direct, device_type, 0);
        let (frame, inner) = logical(&mut control);
        let destination = if networking {
            exchange_networking(&mut control, &frame, inner, &private, medium)
        } else if resume {
            assert_eq!(
                (frame.local_id, frame.remote_id, frame.logi_conn_id),
                (3, 8, 77)
            );
            let (ack, second) = logical(&mut control);
            assert_eq!((ack.local_id, ack.remote_id, ack.logi_conn_id), (3, 8, 77));
            assert!(matches!(second.frame, Some(Frame::ResponseAck(_))));
            assert_eq!(inner.upgrade, second.upgrade);
            assert!(inner.upgrade.unwrap().client_introduction.is_some());
            3
        } else {
            assert_eq!((frame.local_id, frame.remote_id), (1, 0));
            let Some(Frame::Request(request)) = inner.frame else {
                panic!("缺少独立路由请求")
            };
            assert_eq!(request.private_data, private);
            assert_eq!(request.request_conn_type, 128);
            1
        };
        let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
        let open = server.open_response().unwrap();
        // 同一物理连接的其他目的地址即使携带合法通道响应，也不能推进本次建链。
        let unrelated = ChannelRpcClient::new().connection_private_data("fixture", 2, 2);
        let wrong = ChannelRpcServer::from_connection_private_data(&unrelated).unwrap();
        let other =
            encode_connected_payload_v2(7, &wrong.open_response().unwrap(), &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &other).unwrap())
            .unwrap();
        let reply = encode_connected_payload_v2(destination, &open, &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reply).unwrap())
            .unwrap();
        let mut data = server.take_socket_job().unwrap().accept().unwrap();
        let msg = receive_encrypted_business_packet(&mut data.session, &data.transport_key, WAIT)
            .unwrap();
        assert_eq!(unwrap_packet_bytes(&msg).unwrap(), b"fixture-data");
    });
    let restored = Arc::new(AtomicBool::new(false));
    let mut data = dial
        .connect(
            &policy(restored.clone()),
            &WifiP2pConfig::default(),
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| panic!("不应重复认证"),
        )
        .unwrap();
    assert!(!restored.load(Ordering::Acquire));
    data.send_rpc(b"fixture-data").unwrap();
    worker.join().unwrap();
    drop(data);
    assert!(restored.load(Ordering::Acquire));
}

#[test]
fn standalone_route_negotiates_a_fresh_channel_and_holds_lease() {
    round_trip(false, false, 4);
}

#[test]
fn networking_precedes_the_encrypted_business_subroute() {
    round_trip(false, true, 4);
}

#[test]
fn explicit_direct_networking_keeps_the_same_medium_and_macbook_identity() {
    round_trip(false, true, 14);
}

#[test]
fn resumed_route_reuses_ble_addresses_and_sends_both_introductions() {
    round_trip(true, false, 4);
}

#[test]
fn physical_rejection_restores_association_before_returning() {
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let worker =
        std::thread::spawn(move || accept_physical(listener, false, 4, 42).wait_send_drained(WAIT));
    let restored = Arc::new(AtomicBool::new(false));
    let error = dial(&ChannelRpcClient::new(), &keys(), false)
        .connect(
            &policy(restored.clone()),
            &WifiP2pConfig::default(),
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| Ok(()),
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("42"), "{error:#}");
    assert!(restored.load(Ordering::Acquire));
    let _ = worker.join().unwrap();
}

#[test]
fn invalid_device_type_stops_before_network_association() {
    let driver = Arc::new(FakeDriver {
        joins: Default::default(),
        restored: Default::default(),
        stop_after_join: false,
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Always);
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let mut dial = dial(&channel, &session_keys, false);
    let (_, identity) = crate::identity::cert_enrol::local_test_identity::TestAuthority::new()
        .identity_with_device_type("fixture-account", 14);
    dial.identity = Some(&identity);
    for kind in [0, 4] {
        dial.device_type = kind;
        let result = dial.connect(
            &policy, &WifiP2pConfig::default(), "127.0.0.1:1".parse().unwrap(),
            &StopToken::default(), || Ok(()), |_| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(driver.joins.load(Ordering::Acquire), 0);
    }
}

#[test]
fn cancellation_after_join_releases_network_without_dialing() {
    let restored = Arc::new(AtomicBool::new(false));
    // 许可可在扫描、重试等阶段多次复查，按模拟驱动的真实入组事件触发取消。
    let driver = Arc::new(FakeDriver {
        joins: Default::default(),
        restored: restored.clone(),
        stop_after_join: false,
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Always);
    let endpoint: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let result = dial(&ChannelRpcClient::new(), &keys(), false).connect(
        &policy,
        &WifiP2pConfig::default(),
        endpoint,
        &StopToken::default(),
        || {
            anyhow::ensure!(driver.joins.load(Ordering::Acquire) == 0, "取消");
            Ok(())
        },
        |_| Ok(()),
    );
    assert!(result.is_err());
    assert_eq!(driver.joins.load(Ordering::Acquire), 1);
    assert!(restored.load(Ordering::Acquire));
}

#[test]
fn resume_with_zero_remote_learns_peer_id_from_intro_ack_and_requests_port() {
    use crate::wire::logical_channel::{
        decode_connected_raw_payload_v2, encode_logical_transport_packet,
    };
    use logi_conn_inner_frame::Frame;

    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let mut dial = dial(&channel, &session_keys, true);
    dial.opening = P2pOpening::Resume {
        local: 2,
        remote: 0,
        id: 77,
    };
    let private = dial.request.private_data.clone();
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, true, 4, 0);
        let (intro, inner) = logical(&mut control);
        assert_eq!((intro.local_id, intro.remote_id, intro.logi_conn_id), (2, 0, 77));
        assert!(inner.upgrade.unwrap().client_introduction.is_some());
        let (_ack, _) = logical(&mut control);

        // 模拟手机在 ClientIntroductionAck 中分配对端逻辑 ID=6，随后等待客户端确认与端口请求。
        let intro_ack = upgrade_inner_frame(LogiConnUpgradeFrame {
            frame_type: 4,
            server_available: None,
            server_query: None,
            client_introduction: None,
            client_introduction_ack: Some(LogiConnClientIntroductionAckFrame {
                device_id: "AABBCCDD".into(),
            }),
        });
        control
            .send_message(
                &encode_logical_transport_packet(6, 2, 77, &intro_ack, Some(&keys())).unwrap(),
            )
            .unwrap();

        let (ack2, ack2_inner) = logical(&mut control);
        assert_eq!((ack2.local_id, ack2.remote_id, ack2.logi_conn_id), (2, 6, 77));
        assert!(matches!(ack2_inner.frame, Some(Frame::ResponseAck(_))));

        let port_req_msg = control.receive_message(WAIT).unwrap();
        let port_req_pkt = decode_trans_packet(&port_req_msg).unwrap();
        assert_eq!(port_req_pkt.data_type, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2);
        let (dest, clear) = decode_connected_raw_payload_v2(port_req_pkt.payload, &keys()).unwrap();
        assert_eq!(dest, 6);
        let mut server = ChannelRpcServer::from_channel_protocol_request(&clear)
            .unwrap()
            .expect("应收到 RequestOfPeerPort");
        let _ = private;
        let reply = encode_connected_payload_v2(2, &server.open_response().unwrap(), &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reply).unwrap())
            .unwrap();

        let mut data = server.take_socket_job().unwrap().accept().unwrap();
        let msg = receive_encrypted_business_packet(&mut data.session, &data.transport_key, WAIT)
            .unwrap();
        assert_eq!(unwrap_packet_bytes(&msg).unwrap(), b"fixture-intro-ack");
    });

    let restored = Arc::new(AtomicBool::new(false));
    let mut data = dial
        .connect(
            &policy(restored.clone()),
            &WifiP2pConfig::default(),
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| panic!("不应重复认证"),
        )
        .unwrap();
    data.send_rpc(b"fixture-intro-ack").unwrap();
    worker.join().unwrap();
    drop(data);
    assert!(restored.load(Ordering::Acquire));
}

#[test]
fn resume_proactively_requests_peer_port_after_quiet_window() {
    use crate::wire::logical_channel::decode_connected_raw_payload_v2;

    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let dial = dial(&channel, &session_keys, true);
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, true, 4, 0);
        let _ = logical(&mut control);
        let _ = logical(&mut control);

        // 模拟手机在收到引入帧后静默等待客户端主动发送 RequestOfPeerPort。
        let port_req_msg = control.receive_message(Duration::from_secs(4)).unwrap();
        let port_req_pkt = decode_trans_packet(&port_req_msg).unwrap();
        assert_eq!(port_req_pkt.data_type, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2);
        let (dest, clear) = decode_connected_raw_payload_v2(port_req_pkt.payload, &keys()).unwrap();
        assert_eq!(dest, 8);
        let mut server = ChannelRpcServer::from_channel_protocol_request(&clear)
            .unwrap()
            .expect("静默窗口后应收到 RequestOfPeerPort");
        let reply = encode_connected_payload_v2(3, &server.open_response().unwrap(), &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reply).unwrap())
            .unwrap();

        let mut data = server.take_socket_job().unwrap().accept().unwrap();
        let msg = receive_encrypted_business_packet(&mut data.session, &data.transport_key, WAIT)
            .unwrap();
        assert_eq!(unwrap_packet_bytes(&msg).unwrap(), b"fixture-quiet-port");
    });

    let restored = Arc::new(AtomicBool::new(false));
    let mut data = dial
        .connect(
            &policy(restored.clone()),
            &WifiP2pConfig::default(),
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| panic!("不应重复认证"),
        )
        .unwrap();
    data.send_rpc(b"fixture-quiet-port").unwrap();
    worker.join().unwrap();
    drop(data);
    assert!(restored.load(Ordering::Acquire));
}

#[test]
fn resume_surfaces_plaintext_rejection_immediately_without_waiting_port_timeout() {
    use crate::wire::logical_channel::encode_logical_transport_packet;

    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let dial = dial(&channel, &session_keys, true);
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, true, 4, 0);
        let _ = logical(&mut control);
        let _ = logical(&mut control);

        let reject = response_inner_frame(LogiConnResponseFrame {
            status: 52019,
            ..Default::default()
        });
        // 不传密钥以构造 HyperOS 拒绝时可能返回的明文非零 Response。
        control
            .send_message(&encode_logical_transport_packet(8, 3, 77, &reject, None).unwrap())
            .unwrap();
        let _ = control.wait_send_drained(WAIT);
    });

    let started = std::time::Instant::now();
    let restored = Arc::new(AtomicBool::new(false));
    let error = dial
        .connect(
            &policy(restored.clone()),
            &WifiP2pConfig::default(),
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| Ok(()),
        )
        .err()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3), "不应等待 15s 超时");
    assert!(error.to_string().contains("52019"), "{error:#}");
    assert!(restored.load(Ordering::Acquire));
    worker.join().unwrap();
}
