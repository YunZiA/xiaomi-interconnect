//! WLAN 入站 P2P 升级（`ServerQuery` / `ServerAvailable` / `run_wlan_upgrade`）与同网 `52020` 回退回归测试。

mod lan_fallback;

use super::*;
use crate::{
    driver_api::{
        network::LocalInterfaceInfo,
        wifi_p2p::{
            NetworkInterfaceId, P2pAssociation, P2pCapabilities, P2pHostConfig, P2pHostedGroup,
            P2pJoinConfig, P2pJoinGuard, WifiConnectionState, WifiInterfaceInfo, WifiP2pDriver,
        },
    },
    host_api::{HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor, LocalNetworkIdentity},
    identity::profile::HardwareDescriptor,
    service_contract::inline::InlineBusinessRegistry,
    session::p2p::{
        run_wlan_server_upgrade, run_wlan_upgrade, P2pClient, P2pServices, P2pSocket,
        WlanP2pServerUpgradeRun, WlanP2pUpgradeRun,
    },
    transport::p2p::{
        client_introduction, encode_physical_sync, P2pPhysicalInfo, P2pPreference, P2P_MEDIUM_TYPE,
    },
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
            host_autonomous_go: false,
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

    fn wifi_direct_mode(&self) -> crate::driver_api::wifi_p2p::WifiDirectMode {
        crate::driver_api::wifi_p2p::WifiDirectMode::AllowSwitch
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
        let [conn_id] = test_subroute_conn_ids(&client_auth, 77_001);
        let [client_local_id] = test_subroute_local_ids(&client_auth);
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

    let [conn_id] = test_subroute_conn_ids(&client_auth, 77_002);
    let [client_local_id] = test_subroute_local_ids(&client_auth);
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
    let [conn_id] = test_subroute_conn_ids(&client_auth, 77_003);
    let [client_local_id] = test_subroute_local_ids(&client_auth);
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
    let [client_local_id] = test_subroute_local_ids(&client_auth);
    let [conn_id] = test_subroute_conn_ids(&client_auth, 77_004);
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
    let resp = recv_logical(&mut client_auth);
    let decoded = decode_protocol_logical_frame(&resp, Some(client_auth.keys())).unwrap();
    assert!(decoded.upgrade.is_none());

    // 非 AwaitingP2pServerAvailable 阶段收到 ServerAvailable 必须被拒绝。
    let rogue = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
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
    let [client_local_id2] = test_subroute_local_ids(&client_auth2);
    let [conn_id2] = test_subroute_conn_ids(&client_auth2, 77_005);
    let open2 =
        encode_protocol_miconnect_frame(client_local_id2, 0, conn_id2, &sync2, None).unwrap();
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
        client_local_id2,
        server_local_id2,
        conn_id2,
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
        client_local_id2,
        server_local_id2,
        conn_id2,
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

#[test]
fn autonomous_go_server_full_loop_transfers_data_and_releases_guard() {
    struct MockAutonomousGoDriver {
        hosted_released: Arc<AtomicBool>,
    }

    impl WifiP2pDriver for MockAutonomousGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "02:00:00:00:00:09".into(),
                frequency_mhz: 5180,
                interface: Some(NetworkInterfaceId("wfd0".into())),
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> Result<P2pAssociation> {
            anyhow::bail!("本地 Autonomous GO 场景不应触发客户端入组")
        }

        fn host_group(&self, _: &P2pHostConfig, stop: StopToken) -> Result<P2pHostedGroup> {
            stop.check()?;
            Ok(P2pHostedGroup {
                ssid: "DIRECT-XM-FIXTURE".into(),
                passphrase: "fixture-go-pass".into(),
                local_addr: Ipv4Addr::LOCALHOST,
                interface: NetworkInterfaceId("wfd0".into()),
                channel_or_freq: 5180,
                mac_addr: "02:00:00:00:00:09".into(),
                guard: Box::new(MockP2pGuard(self.hosted_released.clone())),
            })
        }
    }

    let hosted_released = Arc::new(AtomicBool::new(false));
    let p2p = Arc::new(P2pPolicy::new(
        Arc::new(MockAutonomousGoDriver {
            hosted_released: hosted_released.clone(),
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
    server_info.device_type = 4;

    // 1) 手机发两阶段 SyncInfo。
    let [conn_id] = test_subroute_conn_ids(&client_auth, 77_101);
    let [client_local_id] = test_subroute_local_ids(&client_auth);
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while router
        .poll(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            Vec::new(),
            &stop,
        )
        .unwrap()
        .is_empty()
    {
        if router.routes.contains_key(&conn_id) {
            break;
        }
        assert!(Instant::now() < deadline, "等待两阶段 SyncInfo 受理超时");
        thread::sleep(Duration::from_millis(5));
    }
    let reciprocal = recv_logical(&mut client_auth);
    let server_local_id = u8::try_from(reciprocal.local_id).unwrap();

    // 2) 手机发加密 Request(conn_type=32, further_confirm=true, ServerQuery(can_be_client=true))。
    let mut req_inner = request_inner_frame(LogiConnRequestFrame {
        further_confirm: true,
        service_name: PCMANAGER_MISHARE.into(),
        private_data: br#"{"deviceName":"fixture-phone","protocol":"nfc"}"#.to_vec(),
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

    // 轮询 WlanRpcSession 直到后台 Autonomous GO 建组完成并发送 Response(0, upgrade=None)。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        if matches!(
            router.routes.get(&conn_id).map(|r| &r.stage),
            Some(RouteStage::AwaitingAckForLocalP2pGo(_))
        ) {
            break;
        }
        assert!(Instant::now() < deadline, "等待本地 Autonomous GO 准备完成超时");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(p2p.has_active_p2p_association(), "持有本地 Autonomous GO 时应计入活跃 P2P 关联");

    let resp_frame = recv_logical(&mut client_auth);
    assert!(resp_frame.encrypt);
    let resp_inner =
        decode_protocol_logical_frame(&resp_frame, Some(client_auth.keys())).unwrap();
    assert!(matches!(resp_inner.frame, Some(Frame::Response(ref r)) if r.status == 0));
    assert!(resp_inner.upgrade.is_none(), "本地 GO 建组成功后首包 Response 不夹带 ServerQuery");

    // 3) 手机发送加密 ResponseAck，服务端下发独立加密 ServerAvailable 并交接 WlanP2pServerUpgrade。
    let ack_outer = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &response_ack_inner_frame(LogiConnResponseAckFrame::default()),
        Some(client_auth.keys()),
    )
    .unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_outer).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let handoff = loop {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        let mut server_upgrades = router.take_p2p_server_upgrades();
        if let Some(handoff) = server_upgrades.pop() {
            break handoff;
        }
        assert!(Instant::now() < deadline, "等待本地 Autonomous GO 交接超时");
        thread::sleep(Duration::from_millis(5));
    };

    let avail_frame = recv_logical(&mut client_auth);
    assert!(avail_frame.encrypt);
    let avail_inner =
        decode_protocol_logical_frame(&avail_frame, Some(client_auth.keys())).unwrap();
    assert!(avail_inner.frame.is_none());
    let avail_upgrade = avail_inner.upgrade.expect("应下发独立加密 ServerAvailable");
    assert_eq!(avail_upgrade.frame_type, 1);
    let avail = avail_upgrade.server_available.expect("缺少 server_available");
    assert!(avail.can_be_server);
    assert_eq!(avail.role_select_type, 1);
    let role_info = avail
        .p2p_role_pair
        .and_then(|rp| rp.role_pair_info)
        .expect("应回传匹配的 P2P 角色对");
    assert_eq!(role_info.role_pair_type, 1);
    assert!(!role_info.can_be_client);
    assert!(role_info.can_be_server);
    let p2p_cfg = avail
        .server_config
        .and_then(|sc| sc.wifi_p2p_config)
        .expect("缺少 wifi_p2p_config");
    assert_eq!(p2p_cfg.ssid, "DIRECT-XM-FIXTURE");
    assert_eq!(p2p_cfg.pwd, "fixture-go-pass");
    let kcp_srv = p2p_cfg.kcp_server.expect("缺少 kcp_server");
    let go_addr = SocketAddr::new(
        kcp_srv.ip_addr.parse().unwrap(),
        u16::try_from(kcp_srv.port).unwrap(),
    );

    // 4) 模拟手机连入电脑 Autonomous GO KCP 控制端口 -> PhysConnSync -> ClientIntroduction ->
    //    ClientIntroductionAck -> RequestOfPeerPort -> ResponseOfPeerPort -> 数据交换 -> Disconnect。
    let (tx, rx) = mpsc::channel();
    let client_keys = client_auth.keys().clone();
    let mock_phone = thread::spawn(move || {
        let mut phone_kcp = crate::wire::kcp::XiaomiKcpSession::connect(go_addr).unwrap();
        let sync_req = encode_physical_sync(&P2pPhysicalInfo {
            device_id: "11223344",
            device_name: "测试手机",
            device_type: 1,
            account_hash: "",
            wifi_capabilities: 0x0078_BCEF,
            timestamp_ms: 1,
        })
        .unwrap();
        phone_kcp.send_message(&sync_req).unwrap();

        let phys_reply = phone_kcp.receive_message(Duration::from_secs(5)).unwrap();
        let phys_pkt = decode_trans_packet(&phys_reply).unwrap();
        assert_eq!(phys_pkt.data_type, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL);
        let phys_frame = decode_miconnect_frame(phys_pkt.payload)
            .unwrap()
            .frame_v0
            .unwrap()
            .phys_conn_frame
            .unwrap()
            .frame;
        assert!(matches!(
            phys_frame,
            Some(crate::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoResponse(ref r))
            if r.result_code == 0 && r.local_medium_type == P2P_MEDIUM_TYPE
        ));

        let intro = client_introduction(
            "11223344",
            "127.0.0.1",
            5180,
            0x0078_BCEF,
            "02:00:00:00:00:02",
        );
        let intro_outer = encode_protocol_miconnect_frame(
            client_local_id,
            server_local_id,
            conn_id,
            &upgrade_inner_frame(intro),
            Some(&client_keys),
        )
        .unwrap();
        phone_kcp
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &intro_outer).unwrap())
            .unwrap();

        let intro_ack_msg = phone_kcp.receive_message(Duration::from_secs(5)).unwrap();
        let intro_ack_pkt = decode_trans_packet(&intro_ack_msg).unwrap();
        assert_eq!(intro_ack_pkt.data_type, TRANS_DATA_TYPE_LOGICAL_PROTOCOL);
        let intro_ack_frame = decode_miconnect_frame(intro_ack_pkt.payload)
            .unwrap()
            .frame_v0
            .unwrap()
            .logi_conn_frames
            .remove(0);
        assert!(intro_ack_frame.encrypt);
        let intro_ack_inner =
            decode_protocol_logical_frame(&intro_ack_frame, Some(&client_keys)).unwrap();
        let intro_ack_upgrade = intro_ack_inner
            .upgrade
            .expect("服务端应回复 ClientIntroductionAck");
        assert_eq!(intro_ack_upgrade.frame_type, 4);
        assert_eq!(
            intro_ack_upgrade
                .client_introduction_ack
                .expect("缺少 client_introduction_ack")
                .device_id,
            "AABBCCDD"
        );

        let channel_client = ChannelRpcClient::new();
        let port_req = channel_client.peer_port_request_protocol().unwrap();
        let payload =
            encode_connected_payload_v2(server_local_id, &port_req, &client_keys).unwrap();
        phone_kcp
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap())
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let port_response = loop {
            assert!(Instant::now() < deadline, "等待本地 GO ResponseOfPeerPort 超时");
            let msg = phone_kcp.receive_message(Duration::from_secs(2)).unwrap();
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

        let disc = crate::wire::netbus_frame::disconnect_inner_frame(Default::default());
        let disc_bytes = encode_protocol_miconnect_frame(
            client_local_id,
            server_local_id,
            conn_id,
            &disc,
            Some(&client_keys),
        )
        .unwrap();
        phone_kcp
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &disc_bytes).unwrap())
            .unwrap();
        phone_kcp.wait_send_drained(Duration::from_secs(2)).unwrap();
    });

    let p2p_client = P2pClient::new(
        p2p.clone(),
        stop.clone(),
        Arc::new(CaptureP2pServices { tx }),
        InlineBusinessRegistry::new(Arc::new(registry)),
    );
    run_wlan_server_upgrade(WlanP2pServerUpgradeRun {
        client: p2p_client,
        listener: handoff.listener,
        go_guard: handoff.go_guard,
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
    mock_phone.join().unwrap();

    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        b"fixture-mishare-file"
    );
    assert!(
        hosted_released.load(Ordering::Acquire),
        "本地 Autonomous GO 会话退出后必须同步释放建组守卫"
    );
    assert!(
        !p2p.has_active_p2p_association(),
        "建组守卫释放后活跃 P2P 关联计数必须归零"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn autonomous_go_failure_and_apipa_fall_back_to_client_mode_transfer() {
    #[derive(Clone, Copy)]
    enum FailureMode {
        HostError,
        ApipaAddress,
    }

    struct MockFallbackGoDriver {
        mode: FailureMode,
        apipa_guard_released: Arc<AtomicBool>,
        client_restored: Arc<AtomicBool>,
    }

    impl WifiP2pDriver for MockFallbackGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "02:00:00:00:00:01".into(),
                frequency_mhz: 5180,
                interface: Some(NetworkInterfaceId("wlan0".into())),
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, stop: StopToken) -> Result<P2pAssociation> {
            stop.check()?;
            Ok(P2pAssociation {
                local_addr: "127.0.0.1".parse().unwrap(),
                interface: NetworkInterfaceId("wlan0".into()),
                guard: Box::new(MockP2pGuard(self.client_restored.clone())),
            })
        }

        fn host_group(&self, _: &P2pHostConfig, stop: StopToken) -> Result<P2pHostedGroup> {
            stop.check()?;
            match self.mode {
                FailureMode::HostError => anyhow::bail!("模拟本地虚拟网卡建组失败（ResourceInUse）"),
                FailureMode::ApipaAddress => Ok(P2pHostedGroup {
                    ssid: "DIRECT-XM-APIPA".into(),
                    passphrase: "fixture-apipa-pass".into(),
                    local_addr: Ipv4Addr::new(169, 254, 10, 1),
                    interface: NetworkInterfaceId("wfd0".into()),
                    channel_or_freq: 5180,
                    mac_addr: "02:00:00:00:00:09".into(),
                    guard: Box::new(MockP2pGuard(self.apipa_guard_released.clone())),
                }),
            }
        }
    }

    for mode in [FailureMode::HostError, FailureMode::ApipaAddress] {
        let apipa_guard_released = Arc::new(AtomicBool::new(false));
        let client_restored = Arc::new(AtomicBool::new(false));
        let p2p = Arc::new(P2pPolicy::new(
            Arc::new(MockFallbackGoDriver {
                mode,
                apipa_guard_released: apipa_guard_released.clone(),
                client_restored: client_restored.clone(),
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
        server_info.device_type = 4;

        let [conn_id] = test_subroute_conn_ids(&client_auth, 77_102);
        let [client_local_id] = test_subroute_local_ids(&client_auth);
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
        let open =
            encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();

        // 轮询 WlanRpcSession，验证本地 GO 失败或 APIPA 后无缝回落至 AwaitingP2pServerAvailable。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            router
                .poll(
                    &mut server_auth,
                    &server_identity.uid,
                    &server_info,
                    &registry,
                    Vec::new(),
                    &stop,
                )
                .unwrap();
            if matches!(
                router.routes.get(&conn_id).map(|r| &r.stage),
                Some(RouteStage::AwaitingP2pServerAvailable(_))
            ) {
                break;
            }
            assert!(Instant::now() < deadline, "等待本地 GO 失败回退至客户端模式超时");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(router.take_p2p_server_upgrades().is_empty());
        if matches!(mode, FailureMode::ApipaAddress) {
            assert!(
                apipa_guard_released.load(Ordering::Acquire),
                "APIPA 地址回退时必须立即释放已建 GO 守卫"
            );
        }

        let reciprocal = recv_logical(&mut client_auth);
        let server_local_id = u8::try_from(reciprocal.local_id).unwrap();
        let resp_frame = recv_logical(&mut client_auth);
        assert!(resp_frame.encrypt);
        let resp_inner =
            decode_protocol_logical_frame(&resp_frame, Some(client_auth.keys())).unwrap();
        assert!(matches!(resp_inner.frame, Some(Frame::Response(ref r)) if r.status == 0));
        let reply_query = resp_inner
            .upgrade
            .and_then(|u| u.server_query)
            .expect("回退后应回复客户端能力 ServerQuery");
        assert!(reply_query.can_be_client);
        assert_eq!(reply_query.can_be_server, Some(false));

        // 手机改由自身担当 GO 并通过 ResponseAck 下发 ServerAvailable，验证客户端入组完成传输。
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

        let deadline = Instant::now() + Duration::from_secs(5);
        let handoff = loop {
            router
                .poll(
                    &mut server_auth,
                    &server_identity.uid,
                    &server_info,
                    &registry,
                    Vec::new(),
                    &stop,
                )
                .unwrap();
            let mut upgrades = router.take_p2p_upgrades();
            if let Some(handoff) = upgrades.pop() {
                break handoff;
            }
            assert!(Instant::now() < deadline, "等待回退客户端 P2P 交接超时");
            thread::sleep(Duration::from_millis(5));
        };

        let (tx, rx) = mpsc::channel();
        let client_keys = client_auth.keys().clone();
        let p2p_go = thread::spawn(move || {
            let mut go_session = go_listener.accept(Duration::from_secs(5)).unwrap();
            let phys = go_session.receive_message(Duration::from_secs(5)).unwrap();
            assert_eq!(
                decode_trans_packet(&phys).unwrap().data_type,
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL
            );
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

            let intro_msg = go_session.receive_message(Duration::from_secs(5)).unwrap();
            assert_eq!(
                decode_trans_packet(&intro_msg).unwrap().data_type,
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL
            );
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

            let deadline = Instant::now() + Duration::from_secs(5);
            let port_response = loop {
                assert!(Instant::now() < deadline, "等待回退客户端 ResponseOfPeerPort 超时");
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
            client_restored.load(Ordering::Acquire),
            "回退客户端模式结束后必须释放入组守卫"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

/// 模拟手机端连入电脑本地 Autonomous GO 控制端口并完成 `ClientIntroduction` 与加密数据交换。
fn run_mock_phone_p2p_server_transfer(
    go_addr: SocketAddr,
    client_local_id: u8,
    server_local_id: u8,
    conn_id: u32,
    keys: DirectionalD2dKeys,
) {
    let mut phone_kcp = crate::wire::kcp::XiaomiKcpSession::connect(go_addr).unwrap();
    let sync_req = encode_physical_sync(&P2pPhysicalInfo {
        device_id: "11223344",
        device_name: "测试手机",
        device_type: 1,
        account_hash: "",
        wifi_capabilities: 0x0078_BCEF,
        timestamp_ms: 1,
    })
    .unwrap();
    phone_kcp.send_message(&sync_req).unwrap();

    let phys_reply = phone_kcp.receive_message(Duration::from_secs(5)).unwrap();
    let phys_pkt = decode_trans_packet(&phys_reply).unwrap();
    assert_eq!(phys_pkt.data_type, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL);
    let phys_frame = decode_miconnect_frame(phys_pkt.payload)
        .unwrap()
        .frame_v0
        .unwrap()
        .phys_conn_frame
        .unwrap()
        .frame;
    assert!(matches!(
        phys_frame,
        Some(crate::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoResponse(ref r))
        if r.result_code == 0 && r.local_medium_type == P2P_MEDIUM_TYPE
    ));

    let intro = client_introduction(
        "11223344",
        "127.0.0.1",
        5180,
        0x0078_BCEF,
        "02:00:00:00:00:02",
    );
    let intro_outer = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &upgrade_inner_frame(intro),
        Some(&keys),
    )
    .unwrap();
    phone_kcp
        .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &intro_outer).unwrap())
        .unwrap();

    let intro_ack_msg = phone_kcp.receive_message(Duration::from_secs(5)).unwrap();
    let intro_ack_pkt = decode_trans_packet(&intro_ack_msg).unwrap();
    assert_eq!(intro_ack_pkt.data_type, TRANS_DATA_TYPE_LOGICAL_PROTOCOL);
    let intro_ack_frame = decode_miconnect_frame(intro_ack_pkt.payload)
        .unwrap()
        .frame_v0
        .unwrap()
        .logi_conn_frames
        .remove(0);
    assert!(intro_ack_frame.encrypt);
    let intro_ack_inner = decode_protocol_logical_frame(&intro_ack_frame, Some(&keys)).unwrap();
    let intro_ack_upgrade = intro_ack_inner
        .upgrade
        .expect("服务端应回复 ClientIntroductionAck");
    assert_eq!(intro_ack_upgrade.frame_type, 4);
    assert_eq!(
        intro_ack_upgrade
            .client_introduction_ack
            .expect("缺少 client_introduction_ack")
            .device_id,
        "AABBCCDD"
    );

    let channel_client = ChannelRpcClient::new();
    let port_req = channel_client.peer_port_request_protocol().unwrap();
    let payload = encode_connected_payload_v2(server_local_id, &port_req, &keys).unwrap();
    phone_kcp
        .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap())
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let port_response = loop {
        assert!(Instant::now() < deadline, "等待本地 GO ResponseOfPeerPort 超时");
        let msg = phone_kcp.receive_message(Duration::from_secs(2)).unwrap();
        let pkt = decode_trans_packet(&msg).unwrap();
        if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
            let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
            assert!(encrypted);
            break keys.open_inbound(body).unwrap();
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

    let disc = crate::wire::netbus_frame::disconnect_inner_frame(Default::default());
    let disc_bytes = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &disc,
        Some(&keys),
    )
    .unwrap();
    phone_kcp
        .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &disc_bytes).unwrap())
        .unwrap();
    phone_kcp.wait_send_drained(Duration::from_secs(2)).unwrap();
}

#[test]
fn preparing_local_p2p_go_inbound_auth_rotates_keys_and_completes_server_session() {
    use crate::{
        auth::{chain::SameAccountClientHandshake, trusted_auth::TrustedPeerCredential},
        wire::netbus_frame::{auth_handshake_inner_frame, AuthHandshakeFrame},
    };

    struct MockGatedAutonomousGoDriver {
        release_rx: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
        hosted_released: Arc<AtomicBool>,
    }

    impl WifiP2pDriver for MockGatedAutonomousGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "02:00:00:00:00:09".into(),
                frequency_mhz: 5180,
                interface: Some(NetworkInterfaceId("wfd0".into())),
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> Result<P2pAssociation> {
            anyhow::bail!("本地 Autonomous GO 场景不应触发客户端入组")
        }

        fn host_group(&self, _: &P2pHostConfig, stop: StopToken) -> Result<P2pHostedGroup> {
            if let Some(rx) = self.release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            stop.check()?;
            Ok(P2pHostedGroup {
                ssid: "DIRECT-XM-FIXTURE-PREP".into(),
                passphrase: "fixture-go-pass".into(),
                local_addr: Ipv4Addr::LOCALHOST,
                interface: NetworkInterfaceId("wfd0".into()),
                channel_or_freq: 5180,
                mac_addr: "02:00:00:00:00:09".into(),
                guard: Box::new(MockP2pGuard(self.hosted_released.clone())),
            })
        }
    }

    let (release_go_tx, release_go_rx) = mpsc::channel();
    let hosted_released = Arc::new(AtomicBool::new(false));
    let p2p = Arc::new(P2pPolicy::new(
        Arc::new(MockGatedAutonomousGoDriver {
            release_rx: std::sync::Mutex::new(Some(release_go_rx)),
            hosted_released: hosted_released.clone(),
        }),
        P2pPreference::Auto,
    ));
    let host: Arc<dyn HostAdapter> = Arc::new(MockLanHost {
        interfaces: Vec::new(),
    });
    let (root, server_identity, client_identity, mut server_auth, mut client_auth, _) =
        setup_wlan_pair(p2p.clone(), host.clone());
    let mut router = WlanRpcSession::with_auth_context(
        &server_auth,
        server_identity.clone(),
        BootstrapPaths::for_data_dir(&root.join("server")),
    )
    .with_p2p(p2p.clone(), host);
    let registry = mishare_registry();
    let stop = StopToken::default();
    let mut server_info = local_info(&server_identity);
    server_info.ip = "192.0.2.10".into();
    server_info.kcp_port = 52117;
    server_info.device_id_short = "AABBCCDD".into();
    server_info.device_name = "测试电脑".into();
    server_info.device_type = 4;

    // 1) 手机发两阶段 SyncInfo，电脑回 reciprocal SyncInfo。
    let [conn_id] = test_subroute_conn_ids(&client_auth, 77_201);
    let [client_local_id] = test_subroute_local_ids(&client_auth);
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !router.routes.contains_key(&conn_id) {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待两阶段 SyncInfo 受理超时");
        thread::sleep(Duration::from_millis(5));
    }
    let reciprocal = recv_logical(&mut client_auth);
    let server_local_id = u8::try_from(reciprocal.local_id).unwrap();

    // 2) 手机用原物理密钥发 Request，触发桌面端进入 PreparingLocalP2pGo。
    let req_frame_data = LogiConnRequestFrame {
        further_confirm: true,
        service_name: PCMANAGER_MISHARE.into(),
        private_data: br#"{"deviceName":"fixture-phone","protocol":"nfc"}"#.to_vec(),
        trust_level: 0x30,
        timeout: 15_000,
        request_conn_type: P2P_MEDIUM_TYPE,
        field7_enabled: true,
        options: Vec::new(),
    };
    let mut req_inner = request_inner_frame(req_frame_data.clone());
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        router.routes.get(&conn_id).map(|r| &r.stage),
        Some(RouteStage::PreparingLocalP2pGo(_))
    ) {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待进入 PreparingLocalP2pGo 超时");
        thread::sleep(Duration::from_millis(5));
    }

    // 3) 桌面端处于 PreparingLocalP2pGo 期间，手机发起 AuthHandshake 回退换钥（AuthThenRequest）。
    let trusted = Some(TrustedPeerCredential::from_verified(client_auth.peer()));
    let mut client_hs =
        SameAccountClientHandshake::new(client_identity.clone(), vec![], trusted).unwrap();
    let mut hs_data = client_hs.start().unwrap();
    for step in 0..2 {
        let hs_outer = encode_protocol_miconnect_frame(
            client_local_id,
            server_local_id,
            conn_id,
            &auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: 41,
                data: hs_data,
            }),
            None,
        )
        .unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &hs_outer).unwrap();

        let frame = recv_logical(&mut server_auth);
        assert!(router
            .handle_logical(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                frame,
                &stop,
            )
            .unwrap()
            .is_none());
        assert!(matches!(
            router.routes.get(&conn_id).map(|r| &r.stage),
            Some(RouteStage::InboundAuth(InboundAuthTarget::PreparingLocalGo(_), _))
        ));

        let reply_frame = recv_logical(&mut client_auth);
        let Some(Frame::AuthHandshake(reply_hs)) =
            decode_protocol_logical_frame(&reply_frame, None)
                .unwrap()
                .frame
        else {
            panic!("应收到入站认证回复帧");
        };
        let next = client_hs.handle_server_payload(&reply_hs.data).unwrap();
        if step + 1 == 2 {
            break;
        }
        hs_data = next.unwrap();
    }
    client_hs.complete_after_auth().unwrap();
    let new_keys = DirectionalD2dKeys::from_shared_session_key(*client_hs.session_key().unwrap());

    // 4) 手机用新密钥重放相同 Request，桌面端恢复 PreparingLocalP2pGo（不中断后台 GO 建组）。
    let replay_outer = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &req_inner,
        Some(&new_keys),
    )
    .unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &replay_outer).unwrap();
    let replay_frame = recv_logical(&mut server_auth);
    assert!(router
        .handle_logical(
            &mut server_auth,
            &server_identity.uid,
            &server_info,
            &registry,
            replay_frame,
            &stop,
        )
        .unwrap()
        .is_none());
    assert!(matches!(
        router.routes.get(&conn_id).map(|r| &r.stage),
        Some(RouteStage::PreparingLocalP2pGo(_))
    ));

    // 5) 放行后台 Autonomous GO 建组，验证 Response(0) 与 ServerAvailable 均使用新密钥加密。
    release_go_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        router.routes.get(&conn_id).map(|r| &r.stage),
        Some(RouteStage::AwaitingAckForLocalP2pGo(_))
    ) {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待后台 Autonomous GO 建组完成超时");
        thread::sleep(Duration::from_millis(5));
    }

    let resp_frame = recv_logical(&mut client_auth);
    assert!(resp_frame.encrypt);
    assert!(
        decode_protocol_logical_frame(&resp_frame, Some(client_auth.keys())).is_err(),
        "换钥后的 Response(0) 不得能被旧物理根密钥解密"
    );
    let resp_inner = decode_protocol_logical_frame(&resp_frame, Some(&new_keys)).unwrap();
    assert!(matches!(resp_inner.frame, Some(Frame::Response(ref r)) if r.status == 0));
    assert!(resp_inner.upgrade.is_none());

    // 手机用新密钥发送 ResponseAck，收取新密钥加密的 ServerAvailable。
    let ack_outer = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &response_ack_inner_frame(LogiConnResponseAckFrame::default()),
        Some(&new_keys),
    )
    .unwrap();
    send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_outer).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let handoff = loop {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        let mut server_upgrades = router.take_p2p_server_upgrades();
        if let Some(handoff) = server_upgrades.pop() {
            break handoff;
        }
        assert!(Instant::now() < deadline, "等待本地 Autonomous GO 交接超时");
        thread::sleep(Duration::from_millis(5));
    };

    let avail_frame = recv_logical(&mut client_auth);
    assert!(avail_frame.encrypt);
    assert!(
        decode_protocol_logical_frame(&avail_frame, Some(client_auth.keys())).is_err(),
        "换钥后的 ServerAvailable 不得能被旧物理根密钥解密"
    );
    let avail_inner = decode_protocol_logical_frame(&avail_frame, Some(&new_keys)).unwrap();
    let kcp_srv = avail_inner
        .upgrade
        .and_then(|u| u.server_available)
        .and_then(|a| a.server_config)
        .and_then(|sc| sc.wifi_p2p_config)
        .and_then(|cfg| cfg.kcp_server)
        .expect("ServerAvailable 应携带本地 GO KCP 地址");
    let go_addr = SocketAddr::new(
        kcp_srv.ip_addr.parse().unwrap(),
        u16::try_from(kcp_srv.port).unwrap(),
    );

    // 6) 跑通 P2pServerSession 完整数据面并验证 GO 守卫释放。
    let (tx, rx) = mpsc::channel();
    let phone_keys = new_keys.clone();
    let mock_phone = thread::spawn(move || {
        run_mock_phone_p2p_server_transfer(
            go_addr,
            client_local_id,
            server_local_id,
            conn_id,
            phone_keys,
        );
    });
    let p2p_client = P2pClient::new(
        p2p.clone(),
        stop.clone(),
        Arc::new(CaptureP2pServices { tx }),
        InlineBusinessRegistry::new(Arc::new(registry)),
    );
    run_wlan_server_upgrade(WlanP2pServerUpgradeRun {
        client: p2p_client,
        listener: handoff.listener,
        go_guard: handoff.go_guard,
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
    mock_phone.join().unwrap();

    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        b"fixture-mishare-file"
    );
    assert!(
        hosted_released.load(Ordering::Acquire),
        "本地 Autonomous GO 会话退出后必须释放建组守卫"
    );
    assert!(
        !p2p.has_active_p2p_association(),
        "建组守卫释放后活跃 P2P 关联计数必须归零"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn awaiting_ack_for_local_p2p_go_account_pair_rotates_keys_and_completes_server_session() {
    use crate::{
        auth::chain::SameAccountClientHandshake,
        wire::netbus_frame::{auth_handshake_inner_frame, AuthHandshakeFrame},
    };

    struct MockFastAutonomousGoDriver {
        hosted_released: Arc<AtomicBool>,
    }

    impl WifiP2pDriver for MockFastAutonomousGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "02:00:00:00:00:09".into(),
                frequency_mhz: 5180,
                interface: Some(NetworkInterfaceId("wfd0".into())),
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> Result<P2pAssociation> {
            anyhow::bail!("本地 Autonomous GO 场景不应触发客户端入组")
        }

        fn host_group(&self, _: &P2pHostConfig, stop: StopToken) -> Result<P2pHostedGroup> {
            stop.check()?;
            Ok(P2pHostedGroup {
                ssid: "DIRECT-XM-FIXTURE-ACK".into(),
                passphrase: "fixture-go-pass".into(),
                local_addr: Ipv4Addr::LOCALHOST,
                interface: NetworkInterfaceId("wfd0".into()),
                channel_or_freq: 5180,
                mac_addr: "02:00:00:00:00:09".into(),
                guard: Box::new(MockP2pGuard(self.hosted_released.clone())),
            })
        }
    }

    let hosted_released = Arc::new(AtomicBool::new(false));
    let p2p = Arc::new(P2pPolicy::new(
        Arc::new(MockFastAutonomousGoDriver {
            hosted_released: hosted_released.clone(),
        }),
        P2pPreference::Auto,
    ));
    let host: Arc<dyn HostAdapter> = Arc::new(MockLanHost {
        interfaces: Vec::new(),
    });
    let (root, server_identity, client_identity, mut server_auth, mut client_auth, _) =
        setup_wlan_pair(p2p.clone(), host.clone());
    let mut router = WlanRpcSession::with_auth_context(
        &server_auth,
        server_identity.clone(),
        BootstrapPaths::for_data_dir(&root.join("server")),
    )
    .with_p2p(p2p.clone(), host);
    let registry = mishare_registry();
    let stop = StopToken::default();
    let mut server_info = local_info(&server_identity);
    server_info.ip = "192.0.2.10".into();
    server_info.kcp_port = 52117;
    server_info.device_id_short = "AABBCCDD".into();
    server_info.device_name = "测试电脑".into();
    server_info.device_type = 4;

    // 1) 手机发两阶段 SyncInfo + 加密 Request，待桌面端本地 GO 建组就绪并进入 AwaitingAckForLocalP2pGo。
    let [conn_id] = test_subroute_conn_ids(&client_auth, 77_202);
    let [client_local_id] = test_subroute_local_ids(&client_auth);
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !router.routes.contains_key(&conn_id) {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待两阶段 SyncInfo 受理超时");
        thread::sleep(Duration::from_millis(5));
    }
    let reciprocal = recv_logical(&mut client_auth);
    let server_local_id = u8::try_from(reciprocal.local_id).unwrap();

    let mut req_inner = request_inner_frame(LogiConnRequestFrame {
        further_confirm: true,
        service_name: PCMANAGER_MISHARE.into(),
        private_data: br#"{"deviceName":"fixture-phone","protocol":"nfc"}"#.to_vec(),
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        router.routes.get(&conn_id).map(|r| &r.stage),
        Some(RouteStage::AwaitingAckForLocalP2pGo(_))
    ) {
        router
            .poll(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                Vec::new(),
                &stop,
            )
            .unwrap();
        assert!(Instant::now() < deadline, "等待进入 AwaitingAckForLocalP2pGo 超时");
        thread::sleep(Duration::from_millis(5));
    }
    let initial_resp = recv_logical(&mut client_auth);
    assert!(matches!(
        decode_protocol_logical_frame(&initial_resp, Some(client_auth.keys()))
            .unwrap()
            .frame,
        Some(Frame::Response(ref r)) if r.status == 0
    ));

    // 2) 桌面端处于 AwaitingAckForLocalP2pGo 期间，手机触发 AccountPair 换钥（PairThenAck）。
    let mut client_hs =
        SameAccountClientHandshake::new(client_identity.clone(), vec![], None).unwrap();
    let mut hs_data = client_hs.start().unwrap();
    for step in 0..2 {
        let hs_outer = encode_protocol_miconnect_frame(
            client_local_id,
            server_local_id,
            conn_id,
            &auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: 42,
                data: hs_data,
            }),
            None,
        )
        .unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &hs_outer).unwrap();

        let frame = recv_logical(&mut server_auth);
        assert!(router
            .handle_logical(
                &mut server_auth,
                &server_identity.uid,
                &server_info,
                &registry,
                frame,
                &stop,
            )
            .unwrap()
            .is_none());
        assert!(matches!(
            router.routes.get(&conn_id).map(|r| &r.stage),
            Some(RouteStage::InboundAuth(InboundAuthTarget::AwaitingLocalGoAck(_), _))
        ));

        let reply_frame = recv_logical(&mut client_auth);
        let Some(Frame::AuthHandshake(reply_hs)) =
            decode_protocol_logical_frame(&reply_frame, None)
                .unwrap()
                .frame
        else {
            panic!("应收到 AccountPair 认证回复帧");
        };
        let next = client_hs.handle_server_payload(&reply_hs.data).unwrap();
        if step + 1 == 2 {
            break;
        }
        hs_data = next.unwrap();
    }
    let new_keys = DirectionalD2dKeys::from_shared_session_key(*client_hs.session_key().unwrap());

    // 3) 手机用新密钥发送 ResponseAck，桌面端用新密钥下发 ServerAvailable 并交接 GO 会话。
    let ack_outer = encode_protocol_miconnect_frame(
        client_local_id,
        server_local_id,
        conn_id,
        &response_ack_inner_frame(LogiConnResponseAckFrame::default()),
        Some(&new_keys),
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
    let mut server_upgrades = router.take_p2p_server_upgrades();
    assert_eq!(server_upgrades.len(), 1);
    let handoff = server_upgrades.remove(0);

    let avail_frame = recv_logical(&mut client_auth);
    assert!(avail_frame.encrypt);
    assert!(
        decode_protocol_logical_frame(&avail_frame, Some(client_auth.keys())).is_err(),
        "AccountPair 换钥后的 ServerAvailable 不得能被旧物理根密钥解密"
    );
    let avail_inner = decode_protocol_logical_frame(&avail_frame, Some(&new_keys)).unwrap();
    let kcp_srv = avail_inner
        .upgrade
        .and_then(|u| u.server_available)
        .and_then(|a| a.server_config)
        .and_then(|sc| sc.wifi_p2p_config)
        .and_then(|cfg| cfg.kcp_server)
        .expect("ServerAvailable 应携带本地 GO KCP 地址");
    let go_addr = SocketAddr::new(
        kcp_srv.ip_addr.parse().unwrap(),
        u16::try_from(kcp_srv.port).unwrap(),
    );

    // 4) 跑通 P2pServerSession 完整数据面并验证 GO 守卫释放。
    let (tx, rx) = mpsc::channel();
    let phone_keys = new_keys.clone();
    let mock_phone = thread::spawn(move || {
        run_mock_phone_p2p_server_transfer(
            go_addr,
            client_local_id,
            server_local_id,
            conn_id,
            phone_keys,
        );
    });
    let p2p_client = P2pClient::new(
        p2p.clone(),
        stop.clone(),
        Arc::new(CaptureP2pServices { tx }),
        InlineBusinessRegistry::new(Arc::new(registry)),
    );
    run_wlan_server_upgrade(WlanP2pServerUpgradeRun {
        client: p2p_client,
        listener: handoff.listener,
        go_guard: handoff.go_guard,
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
    mock_phone.join().unwrap();

    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        b"fixture-mishare-file"
    );
    assert!(
        hosted_released.load(Ordering::Acquire),
        "本地 Autonomous GO 会话退出后必须释放建组守卫"
    );
    assert!(
        !p2p.has_active_p2p_association(),
        "建组守卫释放后活跃 P2P 关联计数必须归零"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn local_p2p_go_failure_respects_switch_policy_and_never_sends_unauthorized_client_reply() {
    use crate::driver_api::wifi_p2p::{
        CapabilityState, P2pAction, WifiConcurrencyCapabilities, WifiDirectMode,
    };

    struct FailingGoDriver;
    impl WifiP2pDriver for FailingGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                adapter_fingerprint: "fixture-failing-go-adapter".into(),
                sta_go: CapabilityState::Advertised,
                sta_gc: CapabilityState::Unsupported,
                ..Default::default()
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "02:00:00:00:00:11".into(),
                frequency_mhz: 5180,
                interface: Some(NetworkInterfaceId("wfd0".into())),
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> Result<P2pAssociation> {
            anyhow::bail!("不应在本单测直接执行物理入组")
        }

        fn host_group(&self, _: &P2pHostConfig, _: StopToken) -> Result<P2pHostedGroup> {
            anyhow::bail!("模拟虚拟 GO 建组失败")
        }
    }

    struct PolicyModeHost {
        mode: WifiDirectMode,
    }
    impl HostAdapter for PolicyModeHost {
        fn snapshot(&self) -> HostSnapshot {
            MockLanHost {
                interfaces: Vec::new(),
            }
            .snapshot()
        }

        fn hardware_descriptor(&self) -> HardwareDescriptor {
            MockLanHost {
                interfaces: Vec::new(),
            }
            .hardware_descriptor()
        }

        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
            Vec::new()
        }

        fn local_network_identity(&self) -> LocalNetworkIdentity {
            LocalNetworkIdentity::default()
        }

        fn wifi_direct_mode(&self) -> WifiDirectMode {
            self.mode
        }

        fn allow_p2p_action(&self, _service: &str, _peer_on_lan: bool, action: P2pAction) -> bool {
            match self.mode {
                WifiDirectMode::LanOnly => false,
                WifiDirectMode::ConcurrentOnly => matches!(
                    action,
                    P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc
                ),
                WifiDirectMode::AllowSwitch => true,
            }
        }
    }

    for (mode, expect_client_reply) in [
        (WifiDirectMode::ConcurrentOnly, false),
        (WifiDirectMode::AllowSwitch, true),
    ] {
        let host: Arc<dyn HostAdapter> = Arc::new(PolicyModeHost { mode });
        let p2p = Arc::new(
            P2pPolicy::new(Arc::new(FailingGoDriver), P2pPreference::Auto).with_host(host.clone()),
        );
        let (root, server_identity, client_identity, mut server_auth, mut client_auth, mut router) =
            setup_wlan_pair(p2p, host);
        let registry = mishare_registry();
        let stop = StopToken::default();
        let mut server_info = local_info(&server_identity);
        server_info.ip = "192.0.2.10".into();
        server_info.kcp_port = 52117;
        server_info.device_type = 4;

        let [conn_id] = test_subroute_conn_ids(&client_auth, 77_301);
        let [client_local_id] = test_subroute_local_ids(&client_auth);
        let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 15_000,
            trust_level: 0x30,
            device_key: server_auth.key_indices().0,
            service_name: PCMANAGER_MISHARE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
            ..Default::default()
        });
        let sync_outer =
            encode_protocol_miconnect_frame(client_local_id, 0, conn_id, &sync, None).unwrap();
        send_packet(&mut client_auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &sync_outer).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !router.routes.contains_key(&conn_id) {
            router
                .poll(
                    &mut server_auth,
                    &server_identity.uid,
                    &server_info,
                    &registry,
                    Vec::new(),
                    &stop,
                )
                .unwrap();
            assert!(Instant::now() < deadline, "等待 SyncInfo 受理超时");
            thread::sleep(Duration::from_millis(5));
        }
        let reciprocal = recv_logical(&mut client_auth);
        let server_local_id = u8::try_from(reciprocal.local_id).unwrap();

        let mut req_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: PCMANAGER_MISHARE.into(),
            private_data: br#"{"protocol":"nfc"}"#.to_vec(),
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

        // 驱动轮询直至后台失败的 GO 建组线程回报并完成路由裁决。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            router
                .poll(
                    &mut server_auth,
                    &server_identity.uid,
                    &server_info,
                    &registry,
                    Vec::new(),
                    &stop,
                )
                .unwrap();
            let stage = router.routes.get(&conn_id).map(|r| stage_name(&r.stage));
            if expect_client_reply {
                if stage == Some("AwaitingP2pServerAvailable") {
                    break;
                }
            } else if stage.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "等待失败 GO 回退裁决超时 (stage={stage:?})");
            thread::sleep(Duration::from_millis(10));
        }

        if expect_client_reply {
            let reply_frame = recv_logical(&mut client_auth);
            let inner =
                decode_protocol_logical_frame(&reply_frame, Some(client_auth.keys())).unwrap();
            assert!(matches!(inner.frame, Some(Frame::Response(ref r)) if r.status == 0));
            let query = inner
                .upgrade
                .and_then(|u| u.server_query)
                .expect("允许切网模式回落时应返回客户端能力应答");
            assert!(query.can_be_client);
        } else {
            assert!(
                !router.routes.contains_key(&conn_id),
                "禁止切网时虚拟 GO 失败必须立即丢弃升级路由"
            );
            assert!(
                client_auth
                    .transport()
                    .receive_message(Duration::from_millis(120))
                    .is_err(),
                "禁止切网时绝不能回发 can_be_client = true 诱发手机 15 秒等待黑洞"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
