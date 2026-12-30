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

struct DirectHost;

impl crate::host_api::HostAdapter for DirectHost {
    fn snapshot(&self) -> crate::host_api::HostSnapshot { unreachable!() }
    fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor { unreachable!() }
    fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> { Vec::new() }
    fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity { Default::default() }
    fn allow_explicit_direct_send(&self, service: &str, revision: u64) -> bool {
        service == "fixture.primary" && revision == 7
    }
}

fn explicit_policy(driver: Arc<FakeDriver>) -> P2pPolicy {
    let base = P2pPolicy::new(driver, P2pPreference::Auto).with_host(Arc::new(DirectHost));
    assert!(!base.allow_client_join_for_service("fixture.primary", true));
    base.for_explicit_direct_send("fixture.primary", 7).unwrap()
}

fn round_trip(resume: bool, networking: bool, device_type: u32, explicit_file: bool) {
    use crate::channel_rpc::{EncryptedChannelStream, parse_packet_file_metadata,
        wrap_file_stream_state, wrap_packet_file_metadata, MAX_CHANNEL_BUSINESS_PACKET_LEN};
    // 超出单个业务包上限，必须分块，并覆盖末尾不足一块的数据。
    const FILE_LEN: usize = MAX_CHANNEL_BUSINESS_PACKET_LEN + 17;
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
        if explicit_file {
            let mut stream = EncryptedChannelStream::new(&mut data.session, data.transport_key);
            let meta = parse_packet_file_metadata(&stream.receive_packet(WAIT).unwrap()).unwrap();
            assert_eq!(meta.content_len, FILE_LEN);
            stream.send_packet(&wrap_file_stream_state(meta.packet_id, 2, 0xffff)).unwrap();
            let mut bytes = Vec::with_capacity(FILE_LEN);
            stream.receive_to_writer(meta.packet_id, FILE_LEN, &mut bytes, |_, _| true).unwrap();
            assert!(bytes.into_iter().eq((0..FILE_LEN).map(|i| (i % 251) as u8)));
        }
    });
    let restored = Arc::new(AtomicBool::new(false));
    let policy = if explicit_file {
        explicit_policy(Arc::new(FakeDriver {
            joins: Default::default(), restored: restored.clone(), stop_after_join: false,
        }))
    } else {
        policy(restored.clone())
    };
    let mut data = dial
        .connect(
            &policy,
            &WifiP2pConfig::default(),
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| panic!("不应重复认证"),
        )
        .unwrap();
    assert!(!restored.load(Ordering::Acquire));
    data.send_rpc(b"fixture-data").unwrap();
    if explicit_file {
        assert_eq!(policy.active_p2p_action(), Some(crate::driver_api::wifi_p2p::P2pAction::JoinLegacySwitchSta));
        let mut stream = data.stream();
        stream.send_packet(&wrap_packet_file_metadata(FILE_LEN, "application/octet-stream", "fixture.bin").unwrap()).unwrap();
        let permit = stream.receive_packet(WAIT).unwrap();
        let bytes: Vec<_> = (0..FILE_LEN).map(|i| (i % 251) as u8).collect();
        let written = stream.send_from_reader(&mut bytes.as_slice(), FILE_LEN, &permit, WAIT, |_, _| {
            assert!(!restored.load(Ordering::Acquire));
            true
        }).unwrap();
        assert_eq!(written, FILE_LEN);
    }
    worker.join().unwrap();
    drop(data);
    assert!(!policy.has_active_p2p_association());
    assert!(restored.load(Ordering::Acquire));
}

#[test]
fn standalone_route_negotiates_a_fresh_channel_and_holds_lease() {
    round_trip(false, false, 4, false);
}

#[test]
fn networking_precedes_the_encrypted_business_subroute() {
    round_trip(false, true, 4, false);
}

#[test]
fn explicit_direct_networking_keeps_the_same_medium_and_macbook_identity() {
    round_trip(false, true, 14, false);
}

#[test]
fn resumed_route_reuses_ble_addresses_and_sends_both_introductions() {
    round_trip(true, false, 4, false);
}

#[test]
fn explicit_file_keeps_the_temporary_group_until_the_encrypted_stream_is_confirmed() {
    round_trip(false, true, 4, true);
}

#[test]
fn physical_rejection_restores_association_before_returning() {
    for explicit in [false, true] {
        physical_rejection(explicit);
    }
}

fn physical_rejection(explicit: bool) {
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let worker =
        std::thread::spawn(move || accept_physical(listener, false, 4, 42).wait_send_drained(WAIT));
    let restored = Arc::new(AtomicBool::new(false));
    let policy = if explicit {
        explicit_policy(Arc::new(FakeDriver {
            joins: Default::default(), restored: restored.clone(), stop_after_join: false,
        }))
    } else {
        policy(restored.clone())
    };
    let error = dial(&ChannelRpcClient::new(), &keys(), false)
        .connect(
            &policy,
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
    for explicit in [false, true] {
        cancel_after_join(explicit);
    }
}

fn cancel_after_join(explicit: bool) {
    let restored = Arc::new(AtomicBool::new(false));
    // 许可可在扫描、重试等阶段多次复查，按模拟驱动的真实入组事件触发取消。
    let driver = Arc::new(FakeDriver {
        joins: Default::default(),
        restored: restored.clone(),
        stop_after_join: false,
    });
    let policy = if explicit { explicit_policy(driver.clone()) } else {
        P2pPolicy::new(driver.clone(), P2pPreference::Always)
    };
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

#[test]
fn network_protection_aborts_p2p_server_session_and_marks_unstable_on_primary_drop() {
    use crate::driver_api::wifi_p2p::{
        CapabilityState, ConnectivityState, NetworkInterfaceId, P2pAssociation, P2pCapabilities,
        P2pJoinConfig, PrimaryNetworkSnapshot, RouteInfo, WifiConcurrencyCapabilities,
        WifiConnectionState, WifiInterfaceInfo, WifiP2pDriver,
    };
    use std::net::IpAddr;

    struct PrimaryDropDriver {
        disconnected: Arc<AtomicBool>,
    }

    impl WifiP2pDriver for PrimaryDropDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: false,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                adapter_fingerprint: "fixture-protection-adapter".into(),
                sta_go: CapabilityState::Advertised,
                ..Default::default()
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: if self.disconnected.load(Ordering::Acquire) {
                    WifiConnectionState::Disconnected
                } else {
                    WifiConnectionState::Connected
                },
                mac_addr: "02:00:00:00:00:12".into(),
                frequency_mhz: 5180,
                interface: Some(NetworkInterfaceId("wlan0".into())),
            })
        }

        fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
            let disconnected = self.disconnected.load(Ordering::Acquire);
            Some(PrimaryNetworkSnapshot {
                connected: !disconnected,
                interface: NetworkInterfaceId("wlan0".into()),
                network_fingerprint: [0x33; 32],
                local_addresses: if disconnected {
                    Vec::new()
                } else {
                    vec![IpAddr::V4("192.0.2.10".parse().unwrap())]
                },
                default_route: (!disconnected).then(|| RouteInfo {
                    interface: NetworkInterfaceId("wlan0".into()),
                    gateway: Some(IpAddr::V4("192.0.2.1".parse().unwrap())),
                    metric: 25,
                }),
                frequency_mhz: (!disconnected).then_some(5180),
                connectivity: if disconnected {
                    ConnectivityState::Disconnected
                } else {
                    ConnectivityState::Online
                },
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("本地 GO 测试不执行入组")
        }
    }

    let disconnected = Arc::new(AtomicBool::new(false));
    let policy = Arc::new(P2pPolicy::new(
        Arc::new(PrimaryDropDriver {
            disconnected: disconnected.clone(),
        }),
        P2pPreference::Auto,
    ));
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let go_released = Arc::new(AtomicBool::new(false));
    let go_released_thread = go_released.clone();
    let holder = std::thread::spawn(move || {
        let _ = release_rx.recv();
        go_released_thread.store(true, Ordering::Release);
    });
    let trigger = disconnected.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        trigger.store(true, Ordering::Release);
    });

    let started = std::time::Instant::now();
    let err = run_wlan_server_upgrade(WlanP2pServerUpgradeRun {
        client: P2pClient::new(
            policy.clone(),
            StopToken::default(),
            Arc::new(Services),
            InlineBusinessRegistry::default(),
        ),
        listener,
        go_guard: LocalP2pGoGuard::new(release_tx, Some(holder)),
        local_id: 2,
        peer_id: 3,
        id: 88,
        short_id: "AABBCCDD".into(),
        name: "测试电脑".into(),
        local_device_type: 4,
        uid: "fixture-account".into(),
        credential: Vec::new(),
        keys: keys(),
        peer: crate::domain::peer::PeerIdentity::from_authenticated(
            Some("11223344"),
            "fixture-cert-did",
            None,
        )
        .unwrap(),
        request: request("fixture.primary", Vec::new()),
    })
    .err()
    .expect("主 Wi-Fi 断开时必须触发止损错误");

    assert!(
        started.elapsed() < Duration::from_secs(3),
        "主网保护应在数百毫秒内立即止损，不应等待 18 秒超时: {err:#}"
    );
    assert!(
        go_released.load(Ordering::Acquire),
        "止损退出后必须同步释放本地 Autonomous GO 守卫"
    );
    assert!(
        policy.primary_interruption_count() >= 1,
        "主网意外中断必须计入主网中断计数"
    );
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Unstable,
        "主网意外中断后 sta_go 必须降级为 Unstable 熔断状态"
    );
}

#[test]
fn inbound_channel_stream_applies_kcp_receive_window_backpressure_without_sleep() {
    use crate::channel_rpc::{
        parse_packet_file_metadata, send_encrypted_packet, wrap_file_stream_state,
        wrap_packet_file_metadata, EncryptedChannelStream,
    };
    use crate::transport::p2p::TransferRateCoordinator;
    use crate::wire::kcp::XIAOMI_KCP_RECEIVE_WINDOW;

    let coordinator = Arc::new(TransferRateCoordinator::default());
    // 模拟投屏播放与主网质量退化并发，促成推荐入站窗口显著收敛。
    coordinator.set_mirror_streaming(true);
    coordinator.notify_primary_quality_degraded(30);
    let throttled_wnd = coordinator.recommended_kcp_receive_window();
    assert!(
        throttled_wnd < XIAOMI_KCP_RECEIVE_WINDOW,
        "投屏/降速状态下推荐 KCP 接收窗口应低于默认 4096，实际: {throttled_wnd}"
    );

    let client = ChannelRpcClient::new();
    let private = client.connection_private_data("fixture.stream", 1, 2);
    let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
    let open = server.open_response().unwrap();
    let job = server.take_socket_job().unwrap();
    let coord_server = coordinator.clone();
    let observed_wnd = Arc::new(std::sync::atomic::AtomicU16::new(XIAOMI_KCP_RECEIVE_WINDOW));
    let observed_wnd_server = observed_wnd.clone();

    let worker = std::thread::spawn(move || {
        let mut connection = job.accept().unwrap();
        // 验证窗口下限钳位到 64。
        connection.session.update_receive_window(8);
        assert_eq!(connection.session.receive_window(), 64);
        connection
            .session
            .update_receive_window(XIAOMI_KCP_RECEIVE_WINDOW);
        let key = connection.transport_key;
        let metadata_packet =
            receive_encrypted_business_packet(&mut connection.session, &key, WAIT).unwrap();
        let metadata = parse_packet_file_metadata(&metadata_packet).unwrap();
        send_encrypted_packet(
            &mut connection.session,
            &key,
            &wrap_file_stream_state(metadata.packet_id, 2, 0xffff),
        )
        .unwrap();
        let mut received = Vec::new();
        let mut stream = EncryptedChannelStream::new(&mut connection.session, key)
            .with_rate_coordinator(Some(coord_server));
        let len = stream
            .receive_to_writer(
                metadata.packet_id,
                metadata.content_len,
                &mut received,
                |_, _| true,
            )
            .unwrap();
        assert_eq!(len, metadata.content_len);
        // 传输结束后窗口应恢复默认值。
        observed_wnd_server.store(connection.session.receive_window(), Ordering::Release);
        received
    });

    let payload: Vec<u8> = (0..180_000u32).map(|i| (i % 251) as u8).collect();
    let mut connection = client
        .connect_socket("127.0.0.1".parse().unwrap(), &open)
        .unwrap();
    let key = connection.transport_key;
    let mut stream = EncryptedChannelStream::new(&mut connection.session, key)
        .with_rate_coordinator(Some(coordinator));
    stream
        .send_packet(
            &wrap_packet_file_metadata(payload.len(), "application/octet-stream", "fixture.bin")
                .unwrap(),
        )
        .unwrap();
    let accept = stream.receive_packet(WAIT).unwrap();
    let mut cursor = std::io::Cursor::new(&payload);
    let sent = stream
        .send_from_reader(&mut cursor, payload.len(), &accept, WAIT, |_, _| true)
        .unwrap();
    assert_eq!(sent, payload.len());
    let received = worker.join().unwrap();
    assert_eq!(received, payload);
    assert_eq!(
        observed_wnd.load(Ordering::Acquire),
        XIAOMI_KCP_RECEIVE_WINDOW
    );
}

#[test]
fn p2p_data_channel_attaches_rate_coordinator_and_watchdog_aborts_on_mid_transfer_primary_drop() {
    run_concurrent_gc_watchdog(false);
}

#[test]
fn same_lan_auto_uses_independent_gc_and_protects_the_original_network() {
    run_concurrent_gc_watchdog(true);
}

fn run_concurrent_gc_watchdog(same_lan: bool) {
    use crate::driver_api::wifi_p2p::{
        CapabilityState, ConnectivityState, NetworkInterfaceId, P2pAssociation, P2pCapabilities,
        P2pJoinConfig, P2pJoinGuard, PrimaryNetworkSnapshot, RouteInfo,
        WifiConcurrencyCapabilities, WifiInterfaceInfo, WifiP2pDriver,
    };

    struct DropFlagGuard(Arc<AtomicBool>);
    impl P2pJoinGuard for DropFlagGuard {}
    impl Drop for DropFlagGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct ConcurrentGcDriver {
        primary_connected: Arc<AtomicBool>,
        restored: Arc<AtomicBool>,
    }

    struct ConcurrentHost;
    impl crate::host_api::HostAdapter for ConcurrentHost {
        fn snapshot(&self) -> crate::host_api::HostSnapshot { unreachable!() }
        fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor { unreachable!() }
        fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> { Vec::new() }
        fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity { Default::default() }
        fn network_advanced_settings(&self) -> crate::driver_api::wifi_p2p::NetworkAdvancedSettings {
            crate::driver_api::wifi_p2p::NetworkAdvancedSettings { prefer_lan_when_concurrent: false, ..Default::default() }
        }
        fn allow_p2p_upgrade(&self, service: &str, peer_on_lan: bool) -> bool {
            peer_on_lan && service == "fixture.primary"
        }
    }

    impl WifiP2pDriver for ConcurrentGcDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: false,
                discover_group: true,
                host_autonomous_go: false,
            }
        }

        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                adapter_fingerprint: "fixture-concurrent-gc-watchdog".into(),
                sta_gc: CapabilityState::Advertised,
                same_channel: CapabilityState::Advertised,
                ..Default::default()
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            None
        }

        fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
            let up = self.primary_connected.load(Ordering::Acquire);
            Some(PrimaryNetworkSnapshot {
                connected: up,
                interface: NetworkInterfaceId("wlan0".into()),
                network_fingerprint: [0x22; 32],
                local_addresses: vec!["192.0.2.10".parse().unwrap()],
                default_route: up.then(|| RouteInfo {
                    interface: NetworkInterfaceId("wlan0".into()),
                    gateway: Some("192.0.2.1".parse().unwrap()),
                    metric: 20,
                }),
                frequency_mhz: Some(5745),
                connectivity: if up {
                    ConnectivityState::Online
                } else {
                    ConnectivityState::Disconnected
                },
            })
        }

        fn join_group(
            &self,
            _: &P2pJoinConfig,
            _: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("并发 GC 场景不应退化到物理切网")
        }

        fn join_concurrent_group(
            &self,
            _: &P2pJoinConfig,
            _: StopToken,
            _: &dyn Fn() -> bool,
        ) -> anyhow::Result<P2pAssociation> {
            Ok(P2pAssociation {
                local_addr: "127.0.0.1".parse().unwrap(),
                interface: NetworkInterfaceId("p2pgc0".into()),
                guard: Box::new(DropFlagGuard(self.restored.clone())),
            })
        }
    }

    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let dial_req = dial(&channel, &session_keys, false);
    let private = dial_req.request.private_data.clone();
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, false, 4, 0);
        let (frame, _inner) = logical(&mut control);
        assert_eq!((frame.local_id, frame.remote_id), (1, 0));
        let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
        let open = server.open_response().unwrap();
        let reply = encode_connected_payload_v2(1, &open, &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reply).unwrap())
            .unwrap();
        let _data = server.take_socket_job().unwrap().accept().unwrap();
    });

    let primary_connected = Arc::new(AtomicBool::new(true));
    let restored = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(ConcurrentGcDriver {
        primary_connected: primary_connected.clone(),
        restored: restored.clone(),
    });
    let base = if same_lan {
        P2pPolicy::new(driver, P2pPreference::Auto).with_host(Arc::new(ConcurrentHost))
    } else {
        P2pPolicy::new(driver, P2pPreference::Always)
    };
    let policy = if same_lan {
        base.concurrent_before_lan(&dial_req.request.service_name).unwrap()
    } else {
        base.clone()
    };
    let parent_stop = StopToken::default();
    let mut data = dial_req
        .connect(
            &policy,
            &WifiP2pConfig::default(),
            endpoint,
            &parent_stop,
            || Ok(()),
            |_| Ok(()),
        )
        .unwrap();
    worker.join().unwrap();

    assert!(data.stream().rate_coordinator().is_some());
    assert!(data.stream().is_open());

    // 模拟长耗时大文件出站传输中途主 Wi-Fi 意外断开，后台巡检看门狗必须在数百毫秒内止损。
    primary_connected.store(false, Ordering::Release);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while data.stream().is_open() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !data.stream().is_open(),
        "传输中途主 Wi-Fi 断开后，后台巡检看门狗必须立即关闭 P2pDataChannel 数据流"
    );
    assert!(
        !parent_stop.is_stopped(),
        "单次 P2P 止损不得波及宿主主引擎代次 StopToken"
    );
    assert!(policy.primary_interruption_count() >= 1);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_gc,
        CapabilityState::Unstable
    );
    drop(data);
    assert!(restored.load(Ordering::Acquire));
    if same_lan {
        assert!(base.concurrent_before_lan(&dial_req.request.service_name).is_none());
        assert_eq!(base.primary_interruption_count(), policy.primary_interruption_count());
    }
}

#[test]
fn revoking_active_p2p_sessions_aborts_data_channel_without_marking_unstable() {
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let dial_req = dial(&channel, &session_keys, false);
    let private = dial_req.request.private_data.clone();
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, false, 4, 0);
        let _ = logical(&mut control);
        let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
        let open = server.open_response().unwrap();
        let reply = encode_connected_payload_v2(1, &open, &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reply).unwrap())
            .unwrap();
        let _data = server.take_socket_job().unwrap().accept().unwrap();
    });

    let restored = Arc::new(AtomicBool::new(false));
    let policy = policy(restored.clone());
    let parent_stop = StopToken::default();
    let mut data = dial_req
        .connect(
            &policy,
            &WifiP2pConfig::default(),
            endpoint,
            &parent_stop,
            || Ok(()),
            |_| Ok(()),
        )
        .unwrap();
    worker.join().unwrap();

    assert!(data.stream().is_open());
    policy.revoke_active_p2p_sessions();
    assert!(
        !data.stream().is_open(),
        "切换至 LanOnly 触发 revoke_active_p2p_sessions 后必须立即中止活跃 P2P 数据流"
    );
    assert!(!parent_stop.is_stopped());
    assert_eq!(policy.primary_interruption_count(), 0);
    drop(data);
    assert!(restored.load(Ordering::Acquire));
}

#[test]
fn outbound_connect_with_role_forwards_soft_ap_role_and_rejects_unsupported_driver() {
    use crate::driver_api::wifi_p2p::{
        NetworkInterfaceId, P2pAssociation, P2pCapabilities, P2pJoinConfig, P2pJoinGuard,
        WifiConnectionState, WifiInterfaceInfo, WifiP2pDriver, ROLE_PAIR_GC_GO,
        ROLE_PAIR_STA_SOFT_AP,
    };
    use std::sync::atomic::AtomicI32;

    struct DummyGuard;
    impl P2pJoinGuard for DummyGuard {}

    struct RecordingDriver {
        allow_soft_ap: bool,
        seen_role: Arc<AtomicI32>,
    }

    impl WifiP2pDriver for RecordingDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: false,
            }
        }
        fn supports_role_pair_type(&self, role_pair_type: i32) -> bool {
            role_pair_type == ROLE_PAIR_GC_GO
                || (self.allow_soft_ap && role_pair_type == ROLE_PAIR_STA_SOFT_AP)
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                frequency_mhz: 5180,
                ..Default::default()
            })
        }
        fn join_group(
            &self,
            cfg: &P2pJoinConfig,
            stop: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            stop.check()?;
            self.seen_role.store(cfg.role_pair_type, Ordering::Release);
            Ok(P2pAssociation {
                local_addr: "127.0.0.1".parse().unwrap(),
                interface: NetworkInterfaceId("wlan0".into()),
                guard: Box::new(DummyGuard),
            })
        }
    }

    // 1. 驱动不支持角色 4 时，connect_with_role 必须在入组前拒绝。
    let unsupported_seen = Arc::new(AtomicI32::new(0));
    let unsupported_policy = P2pPolicy::new(
        Arc::new(RecordingDriver {
            allow_soft_ap: false,
            seen_role: unsupported_seen.clone(),
        }),
        P2pPreference::Always,
    );
    let channel = ChannelRpcClient::new();
    let session_keys = keys();
    let dial_req = dial(&channel, &session_keys, false);
    let err = dial_req
        .connect_with_role(
            &unsupported_policy,
            &WifiP2pConfig::default(),
            ROLE_PAIR_STA_SOFT_AP,
            "127.0.0.1:52117".parse().unwrap(),
            &StopToken::default(),
            || Ok(()),
            |_| Ok(()),
        )
        .err()
        .expect("驱动不支持 SoftAP 角色时应拒绝入组");
    assert!(err.to_string().contains("4"));
    assert_eq!(unsupported_seen.load(Ordering::Acquire), 0);

    // 2. 驱动支持角色 4 时，P2pJoinConfig 必须原样携带 role_pair_type = 4。
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let private = dial_req.request.private_data.clone();
    let worker = std::thread::spawn(move || {
        let mut control = accept_physical(listener, false, 4, 0);
        let _ = logical(&mut control);
        let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
        let open = server.open_response().unwrap();
        let reply = encode_connected_payload_v2(1, &open, &keys()).unwrap();
        control
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reply).unwrap())
            .unwrap();
        let _data = server.take_socket_job().unwrap().accept().unwrap();
    });
    let supported_seen = Arc::new(AtomicI32::new(0));
    let supported_policy = P2pPolicy::new(
        Arc::new(RecordingDriver {
            allow_soft_ap: true,
            seen_role: supported_seen.clone(),
        }),
        P2pPreference::Always,
    );
    let data = dial_req
        .connect_with_role(
            &supported_policy,
            &WifiP2pConfig::default(),
            ROLE_PAIR_STA_SOFT_AP,
            endpoint,
            &StopToken::default(),
            || Ok(()),
            |_| Ok(()),
        )
        .unwrap();
    worker.join().unwrap();
    assert_eq!(supported_seen.load(Ordering::Acquire), ROLE_PAIR_STA_SOFT_AP);
    drop(data);
}
