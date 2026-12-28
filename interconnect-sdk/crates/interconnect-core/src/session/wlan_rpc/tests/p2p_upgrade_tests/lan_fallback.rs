//! 用真实回环 KCP 传递两阶段请求，验证同网试探只撤销 P2P 子路由。

use super::*;

#[test]
fn repeated_pcmanager_probes_reject_only_p2p_and_accept_a_subsequent_wlan_request() {
    use crate::sdk::LanFallbackProbeStatus;

    for (status, expected) in [
        (LanFallbackProbeStatus::ChannelNotSupported, 52020),
        (LanFallbackProbeStatus::P2pInUse, 26009),
        (LanFallbackProbeStatus::P2pCreatedByOther, 15035),
        (LanFallbackProbeStatus::LocalApInUse, 26013),
    ] {
        check_pcmanager_probe(status, expected);
    }
}

fn check_pcmanager_probe(status: crate::sdk::LanFallbackProbeStatus, expected: u32) {
    let policy = Arc::new(P2pPolicy::new(
        Arc::new(MockP2pDriver {
            restored: Arc::new(AtomicBool::new(false)),
        }),
        P2pPreference::Auto,
    ));
    let local = Ipv4Addr::new(192, 0, 2, 10);
    let host = Arc::new(MockLanHost {
        interfaces: vec![LocalInterfaceInfo {
            name: "wlan0".into(),
            address: local,
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            running: true,
            point_to_point: false,
        }],
    });
    let (root, server_identity, client_identity, mut server, mut client, mut router) =
        setup_wlan_pair(policy.clone(), host);
    server.test_lan_ips = Some((local.into(), Ipv4Addr::new(192, 0, 2, 20).into()));
    let mut info = local_info(&server_identity);
    info.ip = local.to_string();
    info.kcp_port = 52117;
    info.device_type = 4;
    let registry = mishare_registry();
    let mut profile = registry.wlan_profile(MISHARE_CANONICAL).unwrap();
    profile.lan_fallback_probe_wire_service = Some(PCMANAGER_MISHARE.into());
    profile.lan_fallback_probe_status = status;
    registry
        .set_wlan_profile(MISHARE_CANONICAL, profile)
        .unwrap();
    let stop = StopToken::default();
    let client_id = (1..=u8::MAX)
        .find(|id| router.peer_id_available(*id))
        .unwrap();
    let parent_id = server.route_ids().2;
    let device_key = server.key_indices().0;
    let ids = (1..=u32::MAX).filter(|id| *id != parent_id);
    let exchange =
        |router: &mut WlanRpcSession,
         server: &mut AuthenticatedWlan,
         client: &mut AuthenticatedWlan,
         frame: &[u8]| {
            send_packet(client, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, frame).unwrap();
            let incoming = recv_logical(server);
            let job = router
                .handle_logical(
                    server,
                    &server_identity.uid,
                    &info,
                    &registry,
                    incoming,
                    &stop,
                )
                .unwrap();
            assert!(job.is_none());
            recv_logical(client)
        };

    // 前两次模拟对端坚持 P2P。最后一次由测试端主动改用 WLAN，不能据此推断真机支持回退。
    for (id, medium) in ids.zip([P2P_MEDIUM_TYPE, P2P_MEDIUM_TYPE, WIFI_LAN_MEDIUM_GROUP]) {
        let sync = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 15_000,
            trust_level: 0x30,
            device_key,
            service_name: PCMANAGER_MISHARE.into(),
            uid_feature: Some(UidFeatureInfo::for_account_uid(&client_identity.uid).unwrap()),
            ..Default::default()
        });
        let open = encode_protocol_miconnect_frame(client_id, 0, id, &sync, None).unwrap();
        let reciprocal = exchange(&mut router, &mut server, &mut client, &open);
        let server_id = u8::try_from(reciprocal.local_id).unwrap();
        let is_p2p = medium == P2P_MEDIUM_TYPE;
        let mut request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: PCMANAGER_MISHARE.into(),
            private_data: if is_p2p {
                br#"{"protocol":"nfc"}"#.to_vec()
            } else {
                ChannelRpcClient::new().connection_private_data("fixture.pkg", 2, 2)
            },
            trust_level: 0x30,
            timeout: 15_000,
            request_conn_type: medium,
            field7_enabled: true,
            options: Vec::new(),
        });
        request.upgrade = is_p2p.then(sample_server_query);
        let frame = encode_protocol_miconnect_frame(
            client_id,
            server_id,
            id,
            &request,
            Some(client.keys()),
        )
        .unwrap();
        let reply = exchange(&mut router, &mut server, &mut client, &frame);
        assert!(reply.encrypt);
        assert_eq!(reply.logi_conn_id, id);
        let inner = decode_protocol_logical_frame(&reply, Some(client.keys())).unwrap();
        assert!(inner.upgrade.is_none());
        let Some(Frame::Response(response)) = inner.frame else {
            panic!("试探和后续 WLAN 通道均应收到逻辑应答");
        };
        assert!(router.take_p2p_upgrades().is_empty());
        assert!(policy.p2p_advertise_medium_for(Some(true)));
        if is_p2p {
            assert_eq!(response.status, expected);
            assert!(!router.routes.contains_key(&id));
            let events = router.take_route_events();
            assert!(
                matches!(
                    events.as_slice(),
                    [EngineEvent::InboundLanFallbackTriggered {
                        service_name,
                        wire_service,
                        ..
                    }] if service_name == MISHARE_CANONICAL && wire_service == PCMANAGER_MISHARE
                ),
                "同网回复 {expected} 时应发出 InboundLanFallbackTriggered 事件，实际: {events:?}"
            );
            // 模拟对端收到拒绝后回发带非零 remote_id 的加密 ResponseAck，
            // 已移除路由的迟到确认帧应静默忽略，不得触发「新建逻辑线路 ID 冲突」。
            let late_ack = encode_protocol_miconnect_frame(
                client_id,
                server_id,
                id,
                &response_ack_inner_frame(LogiConnResponseAckFrame {
                    status: 0,
                    private_data: Vec::new(),
                    first_sequence: 0,
                    options: None,
                }),
                Some(client.keys()),
            )
            .unwrap();
            send_packet(&mut client, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &late_ack).unwrap();
            let incoming_ack = recv_logical(&mut server);
            assert!(router
                .handle_logical(
                    &mut server,
                    &server_identity.uid,
                    &info,
                    &registry,
                    incoming_ack,
                    &stop,
                )
                .unwrap()
                .is_none());
        } else {
            assert_eq!(response.status, 0);
            assert!(router.take_route_events().is_empty());
            assert!(matches!(
                router.routes[&id].stage,
                RouteStage::Handshaking(AuthPhase::AwaitingAck(_))
            ));
        }
    }
    let _ = std::fs::remove_dir_all(root);
}
