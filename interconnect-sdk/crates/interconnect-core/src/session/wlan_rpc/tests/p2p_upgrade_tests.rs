//! WLAN 入站 P2P 升级（`ServerQuery` / `ServerAvailable` / `run_wlan_upgrade`）与同网 `52020` 回退回归测试。

mod lan_fallback;

use super::*;
use crate::{
    driver_api::{
        network::LocalInterfaceInfo,
        wifi_p2p::{
            NetworkInterfaceId, P2pAssociation, P2pCapabilities, P2pJoinConfig, P2pJoinGuard,
            WifiConnectionState, WifiInterfaceInfo, WifiP2pDriver,
        },
    },
    host_api::{HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor, LocalNetworkIdentity},
    identity::profile::HardwareDescriptor,
    service_contract::inline::InlineBusinessRegistry,
    session::p2p::{run_wlan_upgrade, P2pClient, P2pServices, P2pSocket, WlanP2pUpgradeRun},
    transport::p2p::{P2pPreference, P2P_MEDIUM_TYPE},
    wire::netbus_frame::{
        build_miconnect_physical_sync_response, decode_miconnect_frame,
        logi_conn_inner_frame::Frame, request_inner_frame,
        response_ack_inner_frame, sync_info_inner_frame, upgrade_inner_frame,
        ConnectMediumClientConfig, ConnectMediumServerConfig, KcpConfig,
        LogiConnQueryP2pRolePairFrame, LogiConnResponseAckFrame, LogiConnServerAvailableFrame,
        LogiConnServerQueryFrame, LogiConnSyncInfoFrame, LogiConnUpgradeFrame,
        PhysConnSyncDeviceInfoResponseFrame, UidFeatureInfo, WifiP2pConfig,
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
    },
};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};

const MISHARE_CANONICAL: &str = "com.miui.mishare.connectivity:miShareBasic";
const PCMANAGER_MISHARE: &str = "pcmanager:miLyraShareTransfer";
const NATIVE_MISHARE: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";

struct MockP2pGuard(Arc<AtomicBool>);
impl P2pJoinGuard for MockP2pGuard {}
impl Drop for MockP2pGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct MockP2pDriver {
    restored: Arc<AtomicBool>,
}

impl WifiP2pDriver for MockP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        P2pCapabilities {
            join_legacy_ap: true,
            discover_group: true,
        }
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        Some(WifiInterfaceInfo {
            state: WifiConnectionState::Connected,
            mac_addr: "02:00:00:00:00:01".into(),
            frequency_mhz: 5180,
            interface: Some(NetworkInterfaceId("en0".into())),
        })
    }

    fn join_group(&self, _: &P2pJoinConfig, stop: StopToken) -> Result<P2pAssociation> {
        stop.check()?;
        Ok(P2pAssociation {
            local_addr: "127.0.0.1".parse().unwrap(),
            interface: NetworkInterfaceId("en0".into()),
            guard: Box::new(MockP2pGuard(self.restored.clone())),
        })
    }
}

struct MockLanHost {
    interfaces: Vec<LocalInterfaceInfo>,
}

impl HostAdapter for MockLanHost {
    fn snapshot(&self) -> HostSnapshot {
        HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: "fixture-device".into(),
                device_name: "测试电脑".into(),
                device_type: 4,
                local_ble_short_id: crate::domain::peer::ShortDeviceId::from_bytes([
                    0xAA, 0xBB, 0xCC, 0xDD,
                ]),
                model_name: "测试型号".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: None,
        }
    }

    fn hardware_descriptor(&self) -> HardwareDescriptor {
        HardwareDescriptor::from([
            "fixture-hw".into(),
            "fixture-brand".into(),
            "fixture-product".into(),
            "fixture-model".into(),
        ])
    }

    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
        self.interfaces.clone()
    }

    fn local_network_identity(&self) -> LocalNetworkIdentity {
        LocalNetworkIdentity::default()
    }
}

struct CaptureP2pServices {
    tx: mpsc::Sender<Vec<u8>>,
}

impl P2pServices for CaptureP2pServices {
    fn accepts(&self, service: &str) -> bool {
        matches!(
            service,
            MISHARE_CANONICAL | PCMANAGER_MISHARE | NATIVE_MISHARE
        )
    }

    fn serve_socket(&self, mut socket: P2pSocket) -> Result<()> {
        let packet = receive_encrypted_business_packet_with_fallback(
            &mut socket.connection.session,
            &socket.connection.transport_key,
            None,
            Duration::from_secs(5),
        )?;
        let bytes = unwrap_packet_bytes(&packet)?.to_vec();
        self.tx.send(bytes).unwrap();
        send_encrypted_packet(
            &mut socket.connection.session,
            &socket.connection.transport_key,
            &wrap_packet_bytes(b"fixture-p2p-ack")?,
        )?;
        socket
            .connection
            .session
            .wait_send_drained(Duration::from_secs(2))?;
        Ok(())
    }

    fn renew_on_keepalive(&self, _: &str) -> bool {
        false
    }

    fn shared_link_active(&self, _: Option<&crate::domain::peer::PeerIdentity>, _: SocketAddr) -> bool {
        false
    }
}

fn mishare_registry() -> ServiceRegistry {
    let registry = ServiceRegistry::default();
    registry
        .register_rpc(
            ServiceSpec {
                canonical_name: MISHARE_CANONICAL.into(),
                aliases: vec!["miLyraShareTransfer".into(), "miShareBasic".into()],
                capability_mask: 0,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::Authenticated,
                    medium_policy: MediumPolicy::Any,
                    idle_timeout: Duration::from_secs(30),
                },
                mdns_extensions: Vec::new(),
            },
            Arc::new(FixtureHandler),
        )
        .unwrap();
    registry
        .set_wlan_profile(
            MISHARE_CANONICAL,
            WlanChannelProfile {
                platform_type: 2,
                allowed_wire_trust_levels: vec![0x10, 0x28, 0x30],
                default_wire_trust: 0x30,
                wire_timeout_ms: 15_000,
                further_confirm: false,
                compatible_socket_response: true,
                accept_p2p_upgrade_fallback: true,
                allow_p2p_upgrade: true,
                lan_fallback_wire_service: Some(NATIVE_MISHARE.into()),
                ..Default::default()
            },
        )
        .unwrap();
    registry
}

fn sample_server_query() -> LogiConnUpgradeFrame {
    let roles = hex::decode("082010201a0c080110051801200130014001").unwrap();
    LogiConnUpgradeFrame {
        frame_type: 2,
        server_available: None,
        server_query: Some(LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: P2P_MEDIUM_TYPE,
                frequency: 5180,
                ..Default::default()
            }),
            can_be_client: true,
            can_be_server: Some(true),
            role_select_type: 1,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame::decode(&roles[..]).unwrap()),
        }),
        client_introduction: None,
        client_introduction_ack: None,
    }
}

fn sample_server_available(go_addr: SocketAddr) -> LogiConnUpgradeFrame {
    LogiConnUpgradeFrame {
        frame_type: 1,
        server_available: Some(LogiConnServerAvailableFrame {
            server_config: Some(ConnectMediumServerConfig {
                medium_type: P2P_MEDIUM_TYPE,
                wifi_p2p_config: Some(WifiP2pConfig {
                    ssid: "DIRECT-fixture-go".into(),
                    pwd: "fixture-passphrase".into(),
                    channel: 36,
                    kcp_server: Some(KcpConfig {
                        ip_addr: go_addr.ip().to_string(),
                        port: u32::from(go_addr.port()),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        server_query: None,
        client_introduction: None,
        client_introduction_ack: None,
    }
}

fn recv_logical(auth: &mut AuthenticatedWlan) -> LogiConnFrame {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Ok(msg) = auth.transport().receive_message(remaining.min(Duration::from_millis(200))) {
            let pkt = decode_trans_packet(&msg).unwrap();
            if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                let mut frames = decode_miconnect_frame(pkt.payload)
                    .unwrap()
                    .frame_v0
                    .unwrap()
                    .logi_conn_frames;
                if let Some(frame) = frames.pop() {
                    return frame;
                }
            }
        }
    }
    panic!("等待逻辑控制帧超时");
}

fn setup_wlan_pair(
    p2p: Arc<P2pPolicy>,
    host: Arc<dyn HostAdapter>,
) -> (
    std::path::PathBuf,
    DeviceIdentity,
    DeviceIdentity,
    AuthenticatedWlan,
    AuthenticatedWlan,
    WlanRpcSession,
) {
    let authority = TestAuthority::new();
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-wlan-p2p-{}", uuid::Uuid::new_v4()));
    let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let stop = StopToken::default();
    let server_dir = root.join("server");
    let client_dir = root.join("client");
    let p2p_server = p2p.clone();
    let (server_auth, client_auth) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_dir),
                &server_identity,
                stop.clone(),
            )
            .unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            accept_authenticated(
                socket,
                &server_identity,
                &server_profile,
                "测试服务端",
                &mut stores,
                &p2p_server,
                &stop,
                Duration::from_secs(5),
            )
            .unwrap()
        });
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_dir),
            &client_identity,
            stop.clone(),
        )
        .unwrap();
        let client = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &stop,
            Duration::from_secs(5),
        )
        .unwrap();
        (server.join().unwrap(), client)
    });
    let session = WlanRpcSession::new(&server_auth).with_p2p(p2p, host);
    (root, server_identity, client_identity, server_auth, client_auth, session)
}

#[test]
fn two_stage_pcmanager_mishare_upgrades_over_p2p_with_channel_user_info_and_nfc_json() {
    for with_channel_user_info in [true, false] {
        let restored = Arc::new(AtomicBool::new(false));
        let p2p = Arc::new(P2pPolicy::new(
            Arc::new(MockP2pDriver {
                restored: restored.clone(),
            }),
            P2pPreference::Auto,
        ));
        let host: Arc<dyn HostAdapter> = Arc::new(MockLanHost {
            interfaces: Vec::new(),
        });
        let (root, server_identity, client_identity, mut server_auth, mut client_auth, mut router) =
            setup_wlan_pair(p2p.clone(), host);
        let registry = mishare_registry();
        let stop = StopToken::default();
        let mut server_info = local_info(&server_identity);
        server_info.ip = "192.0.2.10".into();
        server_info.kcp_port = 52117;
        server_info.device_id_short = "AABBCCDD".into();
        server_info.device_name = "测试电脑".into();

        // 1) 手机发两阶段 SyncInfo（field8 为空）。
        let conn_id = 77_001u32;
        let client_local_id = 14u8;
        let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 15_000,
            trust_level: 0x30,
            device_key: server_auth.key_indices().0,
            service_name: PCMANAGER_MISHARE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let sync_outer =
            encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &sync_outer).unwrap();

        let sync_frame = recv_logical(&mut server_auth);
        assert!(router
            .handle_logical(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                sync_frame,
                &stop,
            )
            .unwrap()
            .is_none());
        let reciprocal = recv_logical(&mut client_auth);
        let server_local_id = u8::try_from(reciprocal.local_id).unwrap();

        // 2) 手机发加密 Request(conn_type=32, ServerQuery)，覆盖 ChannelUserInfo 与 NfcShareClientInfo JSON。
        let channel_client = ChannelRpcClient::new();
        let private_data = if with_channel_user_info {
            channel_client.connection_private_data("com.miui.mishare.connectivity", 2, 2)
        } else {
            br#"{"deviceName":"fixture-phone","protocol":"nfc"}"#.to_vec()
        };
        let mut req_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: PCMANAGER_MISHARE.into(),
            private_data,
            trust_level: 0x30,
            timeout: 15_000,
            request_conn_type: P2P_MEDIUM_TYPE,
            field7_enabled: true,
            options: Vec::new(),
        });
        req_inner.upgrade = Some(sample_server_query());
        let req_outer = encode_protocol_miconnect_frame(
            client_local_id,
            server_local_id,
            conn_id,
            &req_inner,
            Some(client_auth.keys()),
        )
        .unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_outer).unwrap();

        let req_frame = recv_logical(&mut server_auth);
        assert!(router
            .handle_logical(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                req_frame,
                &stop,
            )
            .unwrap()
            .is_none());
        assert!(matches!(
            router.routes.get(&conn_id).map(|r| &r.stage),
            Some(RouteStage::AwaitingP2pServerAvailable(_))
        ));

        // 验证服务端回了加密 Response(status=0, ServerQuery reply)。
        let resp_frame = recv_logical(&mut client_auth);
        assert!(resp_frame.encrypt);
        let resp_inner =
            decode_protocol_logical_frame(&resp_frame, Some(client_auth.keys())).unwrap();
        assert!(matches!(resp_inner.frame, Some(Frame::Response(ref r)) if r.status == 0));
        let reply_query = resp_inner
            .upgrade
            .and_then(|u| u.server_query)
            .expect("服务端应携带 P2P ServerQuery 能力应答");
        assert!(reply_query.can_be_client);
        assert_eq!(reply_query.can_be_server, Some(false));

        // 3) 手机建立本地回环 GO 监听，并在加密 ResponseAck 中下发 ServerAvailable。
        let go_listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let go_addr = go_listener.local_addr().unwrap();
        let mut ack_inner = response_ack_inner_frame(LogiConnResponseAckFrame::default());
        ack_inner.upgrade = Some(sample_server_available(go_addr));
        let ack_outer = encode_protocol_miconnect_frame(
            client_local_id,
            server_local_id,
            conn_id,
            &ack_inner,
            Some(client_auth.keys()),
        )
        .unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_outer).unwrap();

        let ack_frame = recv_logical(&mut server_auth);
        assert!(router
            .handle_logical(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                ack_frame,
                &stop,
            )
            .unwrap()
            .is_none());
        assert!(!router.routes.contains_key(&conn_id));
        let mut upgrades = router.take_p2p_upgrades();
        assert_eq!(upgrades.len(), 1);
        let handoff = upgrades.remove(0);

        // 4) 跑通 run_wlan_upgrade：物理同步 -> ClientIntroduction -> 数据 Socket 传输 -> 守卫释放。
        let (tx, rx) = mpsc::channel();
        let client_keys = client_auth.keys().clone();
        let p2p_go = thread::spawn(move || {
            let mut go_session = go_listener.accept(Duration::from_secs(5)).unwrap();
            // 收到物理同步请求并回复 result_code = 0。
            let phys = go_session.receive_message(Duration::from_secs(5)).unwrap();
            let pkt = decode_trans_packet(&phys).unwrap();
            assert_eq!(pkt.data_type, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL);
            let sync_resp = build_miconnect_physical_sync_response(
                1,
                PhysConnSyncDeviceInfoResponseFrame {
                    timestamp_ms: 1,
                    device_info: Some(crate::wire::netbus_frame::DeviceInfo {
                        device_id: "11223344".into(),
                        device_name: "测试手机".into(),
                        device_type: 1,
                        ..Default::default()
                    }),
                    local_medium_type: P2P_MEDIUM_TYPE,
                    result_code: 0,
                    ..Default::default()
                },
            )
            .unwrap();
            go_session
                .send_message(&encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &sync_resp).unwrap())
                .unwrap();

            // 收到 ClientIntroduction 升级帧。
            let intro_msg = go_session.receive_message(Duration::from_secs(5)).unwrap();
            let intro_pkt = decode_trans_packet(&intro_msg).unwrap();
            assert_eq!(intro_pkt.data_type, TRANS_DATA_TYPE_LOGICAL_PROTOCOL);
            let intro_frame = decode_miconnect_frame(intro_pkt.payload)
                .unwrap()
                .frame_v0
                .unwrap()
                .logi_conn_frames
                .remove(0);
            let intro_inner =
                decode_protocol_logical_frame(&intro_frame, Some(&client_keys)).unwrap();
            assert!(intro_inner
                .upgrade
                .and_then(|u| u.client_introduction)
                .is_some());

            // 触发 open_primary：回复确认帧；若首包是 NfcShareClientInfo JSON，则再发 RequestOfPeerPort。
            let ack = response_ack_inner_frame(LogiConnResponseAckFrame::default());
            let ack_bytes = encode_protocol_miconnect_frame(
                client_local_id,
                server_local_id,
                conn_id,
                &ack,
                Some(&client_keys),
            )
            .unwrap();
            go_session
                .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_bytes).unwrap())
                .unwrap();
            if !with_channel_user_info {
                let port_req = channel_client.peer_port_request_protocol().unwrap();
                let payload =
                    encode_connected_payload_v2(server_local_id, &port_req, &client_keys).unwrap();
                go_session
                    .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap())
                    .unwrap();
            }

            // 等待 ResponseOfPeerPort 并通过数据 Socket 交换业务报文。
            let deadline = Instant::now() + Duration::from_secs(5);
            let port_response = loop {
                assert!(Instant::now() < deadline, "等待 P2P ResponseOfPeerPort 超时");
                let msg = go_session.receive_message(Duration::from_secs(2)).unwrap();
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                    let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                    assert!(encrypted);
                    break client_keys.open_inbound(body).unwrap();
                }
            };
            let mut data = channel_client
                .connect_socket(go_addr.ip(), &port_response)
                .unwrap();
            send_encrypted_packet(
                &mut data.session,
                &data.transport_key,
                &wrap_packet_bytes(b"fixture-mishare-file").unwrap(),
            )
            .unwrap();
            let reply = receive_encrypted_business_packet_with_fallback(
                &mut data.session,
                &data.transport_key,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            assert_eq!(unwrap_packet_bytes(&reply).unwrap(), b"fixture-p2p-ack");

            // 传输完成后发送逻辑 Disconnect，促成 P2P 升级会话立即退出并释放入组守卫。
            let disc = crate::wire::netbus_frame::disconnect_inner_frame(Default::default());
            let disc_bytes = encode_protocol_miconnect_frame(
                client_local_id,
                server_local_id,
                conn_id,
                &disc,
                Some(&client_keys),
            )
            .unwrap();
            go_session
                .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &disc_bytes).unwrap())
                .unwrap();
            go_session.wait_send_drained(Duration::from_secs(2)).unwrap();
        });

        let p2p_client = P2pClient::new(
            p2p,
            stop.clone(),
            Arc::new(CaptureP2pServices { tx }),
            InlineBusinessRegistry::new(Arc::new(registry)),
        );
        run_wlan_upgrade(WlanP2pUpgradeRun {
            peer_on_lan: handoff.peer_on_lan,
            client: p2p_client,
            config: handoff.config,
            local_id: handoff.local_id,
            peer_id: handoff.peer_id,
            id: handoff.logi_conn_id,
            short_id: server_info.device_id_short.clone(),
            name: server_info.device_name.clone(),
            local_device_type: 4,
            uid: server_identity.uid.clone(),
            credential: server_info.trusted_group.unwrap().encode_to_vec(),
            keys: handoff.keys,
            peer: server_auth.peer_identity().unwrap(),
            request: handoff.request,
        })
        .unwrap();
        p2p_go.join().unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            b"fixture-mishare-file"
        );
        assert!(
            restored.load(Ordering::Acquire),
            "P2P 升级结束后必须释放入组守卫以恢复原 Wi-Fi"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn standalone_encrypted_server_available_after_plain_response_ack_hands_off_p2p_upgrade() {
    let restored = Arc::new(AtomicBool::new(false));
    let p2p = Arc::new(P2pPolicy::new(
        Arc::new(MockP2pDriver { restored }),
        P2pPreference::Auto,
    ));
    let host: Arc<dyn HostAdapter> = Arc::new(MockLanHost {
        interfaces: Vec::new(),
    });
    let (root, server_identity, client_identity, mut server_auth, mut client_auth, mut router) =
        setup_wlan_pair(p2p, host);
    let registry = mishare_registry();
    let stop = StopToken::default();
    let server_info = local_info(&server_identity);

    let conn_id = 77_002u32;
    let client_local_id = 15u8;
    let mut req_inner = request_inner_frame(LogiConnRequestFrame {
        further_confirm: true,
        service_name: PCMANAGER_MISHARE.into(),
        private_data: br#"{"nfc":true}"#.to_vec(),
        trust_level: 0x30,
        timeout: 15_000,
        request_conn_type: P2P_MEDIUM_TYPE,
        field7_enabled: true,
        options: Vec::new(),
    });
    req_inner.upgrade = Some(sample_server_query());
    let req_bytes = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&req_inner).unwrap();
    let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: 15_000,
        trust_level: 0x30,
        device_key: server_auth.key_indices().0,
        service_name: PCMANAGER_MISHARE.into(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
        encrypted_cred: client_auth
            .keys()
            .seal_outbound(&local_info(&client_identity).trusted_group.unwrap().encode_to_vec())
            .unwrap(),
        field7_unknown: 0,
        field8_unknown: client_auth.keys().seal_outbound(&req_bytes).unwrap(),
    });
    let open = encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();

    let open_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            open_frame,
            &stop,
        )
        .unwrap()
        .is_none());
    let reciprocal = recv_logical(&mut client_auth);
    let server_local_id = u8::try_from(reciprocal.local_id).unwrap();
    let _resp = recv_logical(&mut client_auth);

    // 先发不带 ServerAvailable 的加密 ResponseAck，路由应继续等待独立升级帧。
    let plain_ack = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &response_ack_inner_frame(LogiConnResponseAckFrame::default()),
        Some(client_auth.keys()),
    )
    .unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &plain_ack).unwrap();
    let ack_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            ack_frame,
            &stop,
        )
        .unwrap()
        .is_none());
    assert!(router.take_p2p_upgrades().is_empty());

    // 再发独立加密 ServerAvailable 帧。
    let go_addr: SocketAddr = "192.0.2.1:54321".parse().unwrap();
    let standalone = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &upgrade_inner_frame(sample_server_available(go_addr)),
        Some(client_auth.keys()),
    )
    .unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &standalone).unwrap();
    let standalone_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            standalone_frame,
            &stop,
        )
        .unwrap()
        .is_none());
    let upgrades = router.take_p2p_upgrades();
    assert_eq!(upgrades.len(), 1);
    assert_eq!(upgrades[0].logi_conn_id, conn_id);
    assert_eq!(upgrades[0].wire_service, PCMANAGER_MISHARE);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn native_mishare_over_loopback_does_not_claim_lan_fallback() {
    let restored = Arc::new(AtomicBool::new(false));
    let p2p = Arc::new(P2pPolicy::new(
        Arc::new(MockP2pDriver { restored }),
        P2pPreference::Auto,
    ));
    let host: Arc<dyn HostAdapter> = Arc::new(MockLanHost {
        interfaces: vec![LocalInterfaceInfo {
            name: "eth0".into(),
            address: Ipv4Addr::new(192, 0, 2, 10),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            running: true,
            point_to_point: false,
        }],
    });
    let (root, server_identity, client_identity, mut server_auth, mut client_auth, mut router) =
        setup_wlan_pair(p2p, host);
    let registry = mishare_registry();
    let stop = StopToken::default();
    let mut server_info = local_info(&server_identity);
    server_info.ip = "192.0.2.10".into();
    server_info.kcp_port = 52117;

    // 仅有通告地址属于物理 LAN，实际控制连接是回环，不能据此拒绝 P2P。
    let conn_id = 77_003u32;
    let client_local_id = 16u8;
    let mut req_inner = request_inner_frame(LogiConnRequestFrame {
        further_confirm: true,
        service_name: NATIVE_MISHARE.into(),
        private_data: br#"{"nfc":true}"#.to_vec(),
        trust_level: 0x30,
        timeout: 15_000,
        request_conn_type: P2P_MEDIUM_TYPE,
        field7_enabled: true,
        options: Vec::new(),
    });
    req_inner.upgrade = Some(sample_server_query());
    let req_bytes = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&req_inner).unwrap();
    let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: 15_000,
        trust_level: 0x30,
        device_key: server_auth.key_indices().0,
        service_name: NATIVE_MISHARE.into(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
        encrypted_cred: Vec::new(),
        field7_unknown: 0,
        field8_unknown: client_auth.keys().seal_outbound(&req_bytes).unwrap(),
    });
    let open = encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();
    let open_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            open_frame,
            &stop,
        )
        .unwrap()
        .is_none());
    let _reciprocal = recv_logical(&mut client_auth);
    let resp = recv_logical(&mut client_auth);
    let decoded = decode_protocol_logical_frame(&resp, Some(client_auth.keys())).unwrap();
    assert!(matches!(decoded.frame, Some(Frame::Response(ref r)) if r.status == 0));
    assert!(decoded.upgrade.and_then(|u| u.server_query).is_some());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn p2p_server_available_security_and_unsupported_driver_guards() {
    // 1) 无 P2P 驱动时不返回 ServerQuery 升级，也不进入 AwaitingP2pServerAvailable。
    let p2p_none = Arc::new(P2pPolicy::default());
    let host: Arc<dyn HostAdapter> = Arc::new(MockLanHost {
        interfaces: Vec::new(),
    });
    let (root, server_identity, client_identity, mut server_auth, mut client_auth, mut router) =
        setup_wlan_pair(p2p_none, host.clone());
    let registry = mishare_registry();
    let stop = StopToken::default();
    let server_info = local_info(&server_identity);
    let channel_client = ChannelRpcClient::new();
    let mut req_inner = request_inner_frame(LogiConnRequestFrame {
        further_confirm: true,
        service_name: PCMANAGER_MISHARE.into(),
        private_data: channel_client.connection_private_data("com.miui.mishare.connectivity", 2, 2),
        trust_level: 0x30,
        timeout: 15_000,
        request_conn_type: P2P_MEDIUM_TYPE,
        field7_enabled: true,
        options: Vec::new(),
    });
    req_inner.upgrade = Some(sample_server_query());
    let req_bytes = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&req_inner).unwrap();
    let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: 15_000,
        trust_level: 0x30,
        device_key: server_auth.key_indices().0,
        service_name: PCMANAGER_MISHARE.into(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
        encrypted_cred: Vec::new(),
        field7_unknown: 0,
        field8_unknown: client_auth.keys().seal_outbound(&req_bytes).unwrap(),
    });
    let open = encode_protocol_miconnect_frame(17, 0, 77_004, &sync, None).unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();
    let open_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            open_frame,
            &stop,
        )
        .unwrap()
        .is_none());
    let reciprocal = recv_logical(&mut client_auth);
    let server_local_id = u8::try_from(reciprocal.local_id).unwrap();
    let resp = recv_logical(&mut client_auth);
    let decoded = decode_protocol_logical_frame(&resp, Some(client_auth.keys())).unwrap();
    assert!(decoded.upgrade.is_none());

    // 非 AwaitingP2pServerAvailable 阶段收到 ServerAvailable 必须被拒绝。
    let rogue = encode_protocol_miconnect_frame(
        17,
        server_local_id,
        77_004,
        &upgrade_inner_frame(sample_server_available("192.0.2.1:54321".parse().unwrap())),
        Some(client_auth.keys()),
    )
    .unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &rogue).unwrap();
    let rogue_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            rogue_frame,
            &stop,
        )
        .is_err());
    let _ = std::fs::remove_dir_all(root);

    // 2) AwaitingP2pServerAvailable 阶段：明文 ServerAvailable 或缺少 wifi_p2p_config 必须被拒绝。
    let restored = Arc::new(AtomicBool::new(false));
    let p2p_ok = Arc::new(P2pPolicy::new(
        Arc::new(MockP2pDriver { restored }),
        P2pPreference::Auto,
    ));
    let (root2, server_identity2, client_identity2, mut server_auth2, mut client_auth2, mut router2) =
        setup_wlan_pair(p2p_ok, host);
    let server_info2 = local_info(&server_identity2);
    let req_bytes2 = crate::wire::netbus_frame::encode_logi_conn_inner_frame(&req_inner).unwrap();
    let sync2 = sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: 15_000,
        trust_level: 0x30,
        device_key: server_auth2.key_indices().0,
        service_name: PCMANAGER_MISHARE.into(),
        uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity2.uid).unwrap()),
        encrypted_cred: Vec::new(),
        field7_unknown: 0,
        field8_unknown: client_auth2.keys().seal_outbound(&req_bytes2).unwrap(),
    });
    let open2 = encode_protocol_miconnect_frame(18, 0, 77_005, &sync2, None).unwrap();
    send_packet(&mut client_auth2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open2).unwrap();
    let open_frame2 = recv_logical(&mut server_auth2);
    assert!(router2
        .handle_logical(
            &mut server_auth2,
            &server_identity2.uid,
            &server_info2,
            &registry,
            open_frame2,
            &stop,
        )
        .unwrap()
        .is_none());
    let reciprocal2 = recv_logical(&mut client_auth2);
    let server_local_id2 = u8::try_from(reciprocal2.local_id).unwrap();
    let _resp2 = recv_logical(&mut client_auth2);

    // 明文 ServerAvailable 必拒。
    let plain_avail = encode_protocol_miconnect_frame(
        18,
        server_local_id2,
        77_005,
        &upgrade_inner_frame(sample_server_available("192.0.2.1:54321".parse().unwrap())),
        None,
    )
    .unwrap();
    send_packet(&mut client_auth2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &plain_avail).unwrap();
    let plain_frame = recv_logical(&mut server_auth2);
    assert!(router2
        .handle_logical(
            &mut server_auth2,
            &server_identity2.uid,
            &server_info2,
            &registry,
            plain_frame,
            &stop,
        )
        .is_err());

    // 缺少 wifi_p2p_config 的加密 ServerAvailable 必拒。
    let empty_avail = LogiConnUpgradeFrame {
        frame_type: 1,
        server_available: Some(LogiConnServerAvailableFrame::default()),
        server_query: None,
        client_introduction: None,
        client_introduction_ack: None,
    };
    let mut bad_ack = response_ack_inner_frame(LogiConnResponseAckFrame::default());
    bad_ack.upgrade = Some(empty_avail);
    let bad_ack_bytes = encode_protocol_miconnect_frame(
        18,
        server_local_id2,
        77_005,
        &bad_ack,
        Some(client_auth2.keys()),
    )
    .unwrap();
    send_packet(&mut client_auth2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &bad_ack_bytes).unwrap();
    let bad_ack_frame = recv_logical(&mut server_auth2);
    assert!(router2
        .handle_logical(
            &mut server_auth2,
            &server_identity2.uid,
            &server_info2,
            &registry,
            bad_ack_frame,
            &stop,
        )
        .is_err());
    assert!(router2.take_p2p_upgrades().is_empty());
    let _ = std::fs::remove_dir_all(root2);
}
