//! 直接业务根线路只能使用已注册的 WLAN 服务；认证后仍须等待加密 Request。

use super::{poll_wait, push_logical_tail, XiaomiKcpSession, StopToken};
use crate::{
    channel_rpc::ChannelRpcServer,
    domain::{
        channel::{AuthenticatedTrust, MediumKind},
        failure::{HandshakeError, HandshakeErrorKind, HandshakeRejectStage},
    },
    service_contract::{ServiceChannelKind, ServiceRegistry},
    session::{constants::MESSAGE_CENTER_SYNC_SERVICE,
        route_validation::validate_request, server_auth::AuthenticatedLogicalContext,
        wlan_rpc::{is_accepted_route_request_params, is_accepted_wire_timeout}},
    wire::{
        netbus_frame::{decode_miconnect_frame, logi_conn_inner_frame::Frame, LogiConnRequestFrame,
            LogiConnUpgradeFrame, TRANS_DATA_TYPE_LOGICAL_PROTOCOL}, trans_packet::decode_trans_packet,
    },
};
use anyhow::{ensure, Context, Result};
use std::{collections::VecDeque, time::Instant};

pub(super) fn validate_root_service(service: &str, timeout: u32, trust: u32, registry: Option<&ServiceRegistry>) -> Result<()> {
    if service == MESSAGE_CENTER_SYNC_SERVICE { return Ok(()); }
    let registry = registry.ok_or_else(|| {
        HandshakeError::local_gate(
            HandshakeErrorKind::NotSupported,
            HandshakeRejectStage::ServiceNotAdmitted,
            "直接业务根需要服务注册表",
        )
    })?;
    registry
        .admitted_spec(service, AuthenticatedTrust::SameAccount, MediumKind::Wlan)
        .map_err(|error| {
            HandshakeError::local_gate(
                HandshakeErrorKind::NotSupported,
                HandshakeRejectStage::ServiceNotAdmitted,
                format!("直接业务根服务未准入: {error:#}"),
            )
        })?;
    let profile = registry.wlan_wire_profile(service).ok_or_else(|| {
        HandshakeError::local_gate(
            HandshakeErrorKind::NotSupported,
            HandshakeRejectStage::ServiceNotAdmitted,
            "直接业务根缺少 WLAN 线路配置",
        )
    })?;
    profile.wire_trust(Some(trust)).map_err(|error| {
        HandshakeError::local_gate(
            HandshakeErrorKind::InvalidArgument,
            HandshakeRejectStage::SyncInfoMismatch,
            format!("直接业务根信任等级不匹配: {error:#}"),
        )
    })?;
    if !is_accepted_wire_timeout(timeout, profile.wire_timeout_ms) {
        return Err(HandshakeError::local_gate(
            HandshakeErrorKind::InvalidArgument,
            HandshakeRejectStage::SyncInfoMismatch,
            "直接业务根使用未登记的线路超时",
        )
        .into());
    }
    Ok(())
}

pub(super) fn validate_root_request(request: &LogiConnRequestFrame, registry: Option<&ServiceRegistry>) -> Result<()> {
    validate_root_request_with_mode(request, &None, registry, true)
}

pub(super) fn validate_root_request_with_mode(
    request: &LogiConnRequestFrame,
    upgrade: &Option<LogiConnUpgradeFrame>,
    registry: Option<&ServiceRegistry>,
    validate_channel_private_data: bool,
) -> Result<()> {
    validate_root_service(&request.service_name, request.timeout, request.trust_level, registry)?;
    validate_request(request, request.service_name != MESSAGE_CENTER_SYNC_SERVICE, |_| true)
        .map_err(|_| {
            HandshakeError::local_gate(
                HandshakeErrorKind::InvalidArgument,
                HandshakeRejectStage::RequestParamsMismatch,
                "根线路 Request 参数不匹配",
            )
        })?;
    if request.service_name != MESSAGE_CENTER_SYNC_SERVICE {
        let profile = registry
            .and_then(|registry| registry.wlan_wire_profile(&request.service_name))
            .ok_or_else(|| {
                HandshakeError::local_gate(
                    HandshakeErrorKind::NotSupported,
                    HandshakeRejectStage::ServiceNotAdmitted,
                    "直接业务根缺少 WLAN 线路配置",
                )
            })?;
        if !is_accepted_route_request_params(request, upgrade, &profile, true) {
            return Err(HandshakeError::local_gate(
                HandshakeErrorKind::InvalidArgument,
                HandshakeRejectStage::RequestParamsMismatch,
                format!(
                    "直接业务根线路参数不匹配 (service={}, conn_type={}, timeout={}, trust={}, field7={}, options={}, private_data_len={})",
                    request.service_name,
                    request.request_conn_type,
                    request.timeout,
                    request.trust_level,
                    request.field7_enabled,
                    request.options.len(),
                    request.private_data.len()
                ),
            )
            .into());
        }
        if validate_channel_private_data {
            let allow_proxy = registry
                .and_then(|registry| registry.channel_kind(&request.service_name))
                == Some(ServiceChannelKind::Rpc);
            // 支持独立 Socket、RPC 代理通道以及首包留空/业务 JSON 的延迟协商；损坏字节立即拦截。
            ChannelRpcServer::validate_optional_private_data(&request.private_data, allow_proxy)
                .map_err(|error| {
                    HandshakeError::local_gate(
                        HandshakeErrorKind::InvalidArgument,
                        HandshakeRejectStage::RequestParamsMismatch,
                        format!("直接业务根通道协商载荷无效: {error:#}"),
                    )
                })?;
        }
    }
    Ok(())
}

pub(super) fn wait_for_request(
    session: &mut XiaomiKcpSession, auth: &mut AuthenticatedLogicalContext,
    pending: &mut VecDeque<Vec<u8>>, stop: &StopToken, deadline: Instant,
) -> Result<(LogiConnRequestFrame, Option<LogiConnUpgradeFrame>)> {
    loop {
        stop.check()?;
        ensure!(
            Instant::now() < deadline,
            std::io::Error::new(std::io::ErrorKind::TimedOut, "直接业务根 Request 等待超时")
        );
        if pending.is_empty() {
            pending.extend(session.poll_messages()?);
        }
        if let Some(message) = pending.pop_front() {
            let packet = decode_trans_packet(&message)?;
            ensure!(packet.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL, "直接业务根确认前收到非逻辑数据");
            let frames = decode_miconnect_frame(packet.payload)?.frame_v0.context("直接业务根缺少逻辑外层")?.logi_conn_frames;
            let mut frames = frames.into_iter();
            let frame = frames.next().context("直接业务根缺少逻辑帧")?;
            ensure!(frame.encrypt && frame.local_id == u32::from(auth.peer_id)
                && frame.remote_id == u32::from(auth.local_id) && frame.logi_conn_id == auth.logi_conn_id,
                "直接业务根 Request 不属于已认证线路");
            let inner = auth.decode_logical_frame(&frame)?;
            let upgrade = inner.upgrade;
            let Some(Frame::Request(request)) = inner.frame else { anyhow::bail!("直接业务根未收到 Request"); };
            let mut tail = VecDeque::new();
            for frame in frames { push_logical_tail(&mut tail, frame)?; }
            tail.append(pending);
            *pending = tail;
            return Ok((request, upgrade));
        }
        poll_wait(stop, deadline)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        channel_rpc::{ChannelRpcClient, send_encrypted_packet, receive_encrypted_business_packet_with_fallback, wrap_packet_bytes, unwrap_packet_bytes},
        identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority, x509::verify_xiaomi_leaf_at},
        sdk::{ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceSpec, TrustPolicy},
        session::{client_auth::ClientAuthSession, constants::WIFI_LAN_MEDIUM_GROUP, identity::IdentityStores, quick_auth::local_credential,
            shared_routes::encode_client_subroute_open, wlan_auth::accept_authenticated_for_services,
            physical::encode_wlan_sync_request, wlan_rpc::WlanRpcSession},
        transport::p2p::P2pPolicy,
        wire::{kcp::XiaomiKcpListener, logical_channel::{decode_protocol_logical_frame, encode_protocol_miconnect_frame, decode_connected_payload_v2},
            netbus_frame::{decode_logi_conn_inner_frame, logi_conn_inner_frame, request_inner_frame, response_ack_inner_frame,
                LogiConnResponseAckFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2},
            sync_frame::TrustedDeviceInfoFrame, trans_packet::encode_trans_packet},
    };
    use std::{sync::Arc, time::Duration};

    const SERVICE: &str = "fixture-direct-rpc";
    struct FixtureHandler;
    impl RpcChannelHandler for FixtureHandler {
        fn on_message(&self, _: &ChannelContext, _: &[u8]) -> Result<Vec<Vec<u8>>> {
            unreachable!("认证阶段不分派业务")
        }
    }
    fn registry() -> ServiceRegistry {
        let registry = ServiceRegistry::default();
        registry.register_rpc(ServiceSpec {
            canonical_name: SERVICE.into(), aliases: Vec::new(), capability_mask: 0,
            profile: ChannelProfile { trust_policy: TrustPolicy::SameAccount,
                medium_policy: MediumPolicy::WlanOnly, idle_timeout: Duration::from_secs(30) },
            mdns_extensions: Vec::new(),
        }, Arc::new(FixtureHandler)).unwrap();
        registry.set_wlan_profile(SERVICE, crate::sdk::WlanChannelProfile {
            allowed_wire_trust_levels: vec![0x28], default_wire_trust: 0x28,
            wire_timeout_ms: 15_000, ..Default::default()
        }).unwrap();
        registry
    }
    fn request() -> LogiConnRequestFrame {
        LogiConnRequestFrame {
            service_name: SERVICE.into(), timeout: 15_000, trust_level: 0x28,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP, field7_enabled: true,
            further_confirm: true, private_data: ChannelRpcClient::new().connection_private_data("fixture.pkg", 2, 2),
            ..Default::default()
        }
    }

    #[test]
    fn direct_root_rejects_unregistered_disabled_wrong_medium_and_missing_socket() {
        let request = request();
        let registry = registry();
        assert!(validate_root_request(&request, Some(&registry)).is_ok());
        assert!(validate_root_request(&request, None).is_err());
        let mut invalid = request.clone();
        invalid.request_conn_type = 0x20;
        assert!(validate_root_request(&invalid, Some(&registry)).is_err());
        invalid = request.clone();
        invalid.trust_level = 0x10;
        assert!(validate_root_request(&invalid, Some(&registry)).is_err());
        invalid = request.clone();
        invalid.private_data = vec![1];
        assert!(validate_root_request(&invalid, Some(&registry)).is_err());
        registry.set_enabled(SERVICE, false).unwrap();
        assert!(validate_root_request(&request, Some(&registry)).is_err());
    }

    #[test]
    fn direct_root_accepts_proxy_and_deferred_for_rpc_while_rejecting_proxy_for_stream() {
        use crate::channel_rpc::{ChannelUserInfo, RequestOfCreateProxyChannel};
        use crate::sdk::{EncryptedChannelStream, StreamChannelHandler, StreamContext};
        use prost::Message;

        struct NoopStream;
        impl StreamChannelHandler for NoopStream {
            fn on_stream(&self, _: StreamContext, _: EncryptedChannelStream<'_>) -> Result<()> {
                Ok(())
            }
        }

        let registry = registry();
        const STREAM_SVC: &str = "fixture-direct-stream";
        registry
            .register_stream(
                ServiceSpec {
                    canonical_name: STREAM_SVC.into(),
                    aliases: Vec::new(),
                    capability_mask: 0,
                    profile: ChannelProfile {
                        trust_policy: TrustPolicy::SameAccount,
                        medium_policy: MediumPolicy::WlanOnly,
                        idle_timeout: Duration::from_secs(30),
                    },
                    mdns_extensions: Vec::new(),
                },
                Arc::new(NoopStream),
            )
            .unwrap();
        registry
            .set_wlan_profile(
                STREAM_SVC,
                crate::sdk::WlanChannelProfile {
                    allowed_wire_trust_levels: vec![0x28],
                    default_wire_trust: 0x28,
                    wire_timeout_ms: 15_000,
                    ..Default::default()
                },
            )
            .unwrap();

        let proxy_private_data = ChannelUserInfo {
            platform_type: 2,
            app_id: "fixture.pkg".into(),
            proxy_channel_request: RequestOfCreateProxyChannel {
                client_channel_id: 9,
                user_security_key: vec![0xAB; 32],
                ..Default::default()
            }
            .encode_to_vec(),
            ..Default::default()
        }
        .encode_to_vec();

        // RPC 服务允许代理通道、空私有数据（延迟协商）及合法业务 JSON。
        let mut rpc_req = request();
        rpc_req.private_data = proxy_private_data.clone();
        assert!(validate_root_request(&rpc_req, Some(&registry)).is_ok());
        rpc_req.private_data = Vec::new();
        assert!(validate_root_request(&rpc_req, Some(&registry)).is_ok());
        rpc_req.private_data = br#"{"nfc":"fixture"}"#.to_vec();
        assert!(validate_root_request(&rpc_req, Some(&registry)).is_ok());

        // Stream 服务必须拒绝代理通道请求，但允许空私有数据进入延迟 Socket 协商。
        let mut stream_req = request();
        stream_req.service_name = STREAM_SVC.into();
        stream_req.private_data = proxy_private_data;
        assert!(validate_root_request(&stream_req, Some(&registry)).is_err());
        stream_req.private_data = Vec::new();
        assert!(validate_root_request(&stream_req, Some(&registry)).is_ok());
    }

    #[test]
    fn direct_root_p2p_fallback_profile_accepts_hyperos_mirror_options_and_rejects_ble() {
        let registry = ServiceRegistry::default();
        registry
            .register_rpc(
                ServiceSpec {
                    canonical_name: SERVICE.into(),
                    aliases: Vec::new(),
                    capability_mask: 0,
                    profile: ChannelProfile {
                        trust_policy: TrustPolicy::SameAccount,
                        medium_policy: MediumPolicy::WlanOnly,
                        idle_timeout: Duration::from_secs(30),
                    },
                    mdns_extensions: Vec::new(),
                },
                Arc::new(FixtureHandler),
            )
            .unwrap();
        registry
            .set_wlan_profile(
                SERVICE,
                crate::sdk::WlanChannelProfile {
                    allowed_wire_trust_levels: vec![0x10, 0x30],
                    default_wire_trust: 0x30,
                    wire_timeout_ms: 20_000,
                    accept_p2p_upgrade_fallback: true,
                    ..Default::default()
                },
            )
            .unwrap();

        let mut mirror_req = request();
        mirror_req.trust_level = 0x30;
        mirror_req.timeout = 20_000;
        mirror_req.options = vec![0x01, 0x02];
        mirror_req.request_conn_type = 32;
        assert!(validate_root_request(&mirror_req, Some(&registry)).is_ok());

        mirror_req.request_conn_type = 160;
        assert!(validate_root_request(&mirror_req, Some(&registry)).is_ok());

        mirror_req.request_conn_type = 2;
        assert!(validate_root_request(&mirror_req, Some(&registry)).is_err());

        mirror_req.request_conn_type = 32;
        mirror_req.trust_level = 0x28;
        assert!(validate_root_request(&mirror_req, Some(&registry)).is_err());
    }

    #[test]
    fn wlan_direct_root_accepts_authenticated_request_from_quick_and_fresh_certificates() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-direct-root-fixture-{}", uuid::Uuid::new_v4()));
        let client_peer = verify_xiaomi_leaf_at(&client_identity.leaf_certificate_der().unwrap(),
            &client_identity.level2_certificate_der().unwrap(), crate::util::clock::unix_seconds()).unwrap();
        let channel_client = ChannelRpcClient::new();
        let mut request = request();
        request.private_data = channel_client.connection_private_data("fixture.pkg", 2, 2);
        for quick in [true, false] {
            let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let endpoint = listener.local_addr().unwrap();
            let registry = registry();
            let stop = StopToken::default();
            let mut stores = IdentityStores::load_for_generation(BootstrapPaths::for_data_dir(&root), &server_identity, stop.clone()).unwrap();
            let fixture_key = [7; 32];
            let quick_keys = crate::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(fixture_key);
            if quick { stores.record_device_auth(&server_identity, &client_peer, 11, 22, fixture_key).unwrap(); }
            std::thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let session = listener.accept(Duration::from_secs(5)).unwrap();
                    let mut authenticated = accept_authenticated_for_services(session, &server_identity, &server_profile, "测试服务端",
                        &mut stores, &P2pPolicy::default(), &stop, Duration::from_secs(5), &registry).unwrap();
                    assert_eq!(authenticated.peer().subject.did, client_identity.did);
                    assert_eq!(authenticated.reused_d2d(), quick);
                    assert!(authenticated.root_connected());
                    assert!(!authenticated.is_message_center_root());
                    let root_request = authenticated.take_accepted_root_request().unwrap();
                    assert_eq!(root_request, request);
                    assert!(authenticated.take_accepted_root_request().is_none());
                    assert!(!authenticated.is_message_center_root());
                    let mut router = WlanRpcSession::new(&mut authenticated);
                    assert!(router.initialize_direct_root(&mut authenticated, root_request, &registry).unwrap().is_none());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let job = loop {
                        let jobs = router.poll(&mut authenticated, &server_identity.uid,
                            &TrustedDeviceInfoFrame::default(), &registry, Vec::new(), &stop).unwrap();
                        if let Some(job) = jobs.into_iter().next() { break job; }
                        assert!(Instant::now() < deadline, "直接业务根 Socket 路由超时");
                        std::thread::sleep(Duration::from_millis(5));
                    };
                    assert_eq!(job.service_name, SERVICE);
                    assert_eq!(job.direction, crate::sdk::ChannelDirection::Inbound);
                    let mut socket = job.job.complete(&stop).unwrap();
                    let request = receive_encrypted_business_packet_with_fallback(&mut socket.session,
                        &socket.transport_key, None, Duration::from_secs(5)).unwrap();
                    assert_eq!(unwrap_packet_bytes(&request).unwrap(), b"fixture direct request");
                    send_encrypted_packet(&mut socket.session, &socket.transport_key,
                        &wrap_packet_bytes(b"fixture direct response").unwrap()).unwrap();
                    socket.session.wait_send_drained(Duration::from_secs(2)).unwrap();
                    drop(router);
                    authenticated
                });
                let mut client_auth = ClientAuthSession::new(&client_identity, None).unwrap();
                let initial = if quick {
                    let local_info = TrustedDeviceInfoFrame { trusted_group: Some(local_credential(&client_identity).unwrap()), ..Default::default() };
                    encode_client_subroute_open(client_auth.local_id, client_auth.logi_conn_id, 11, &client_identity.uid,
                        &local_info, request.clone(), &quick_keys).unwrap()
                } else {
                    let initial = client_auth.initial_private_data(&client_identity.uid).unwrap();
                    let frame = decode_miconnect_frame(&initial).unwrap().frame_v0.unwrap().logi_conn_frames.remove(0);
                    let mut inner = decode_logi_conn_inner_frame(&frame.data).unwrap();
                    let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = inner.frame.as_mut() else { unreachable!() };
                    sync.service_name = SERVICE.into(); sync.timeout = request.timeout; sync.trust_level = request.trust_level;
                    encode_protocol_miconnect_frame(client_auth.local_id, 0, client_auth.logi_conn_id, &inner, None).unwrap()
                };
                let mut session = XiaomiKcpSession::connect(endpoint).unwrap();
                session.send_message(&encode_wlan_sync_request("测试客户端", &client_profile.device_id_short_hex(),
                    &client_identity, &initial, Some(true), &P2pPolicy::default()).unwrap()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut sent_request = quick;
                let mut saw_reciprocal = false;
                let mut server_route_id = None;
                let mut accepted = false;
                while !accepted {
                    for packet in session.poll_messages().unwrap() {
                        let packet = decode_trans_packet(&packet).unwrap();
                        if packet.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL { continue; }
                        for frame in decode_miconnect_frame(packet.payload).unwrap().frame_v0.unwrap().logi_conn_frames {
                            if quick || sent_request {
                                let keys = if quick { &quick_keys } else { client_auth.keys.as_ref().unwrap() };
                                let inner = decode_protocol_logical_frame(&frame, Some(keys)).unwrap();
                                match inner.frame.unwrap() {
                                    Frame::SyncInfo(sync) => { assert_eq!(sync.service_name, SERVICE); assert_eq!(sync.timeout, request.timeout);
                                        assert_eq!(sync.trust_level, request.trust_level); saw_reciprocal = true; server_route_id = Some(frame.local_id as u8); }
                                    Frame::Response(response) => { assert!(frame.encrypt); assert_eq!(response.status, 0); accepted = true; }
                                    _ => unreachable!(),
                                }
                            } else {
                                if let Some(Frame::SyncInfo(sync)) = decode_logi_conn_inner_frame(&frame.data).unwrap().frame {
                                    assert_eq!(sync.service_name, SERVICE); assert_eq!(sync.timeout, request.timeout);
                                    assert_eq!(sync.trust_level, request.trust_level); saw_reciprocal = true; server_route_id = Some(frame.local_id as u8);
                                }
                                client_auth.handle_logical(&mut session, frame, &client_identity.uid).unwrap();
                            }
                        }
                    }
                    if !sent_request && client_auth.is_complete() {
                        let outer = encode_protocol_miconnect_frame(client_auth.local_id, client_auth.peer_id.unwrap(), client_auth.logi_conn_id,
                            &request_inner_frame(request.clone()), client_auth.keys.as_ref()).unwrap();
                        session.send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer).unwrap()).unwrap();
                        sent_request = true;
                    }
                    assert!(Instant::now() < deadline, "直接业务根认证或接受超时");
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(saw_reciprocal);
                let client_keys = if quick { &quick_keys } else { client_auth.keys.as_ref().unwrap() };
                let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                    status: 0, private_data: Vec::new(), first_sequence: 0, options: None,
                });
                let outer = encode_protocol_miconnect_frame(client_auth.local_id, server_route_id.unwrap(),
                    client_auth.logi_conn_id, &ack, Some(client_keys)).unwrap();
                session.send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer).unwrap()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let port_response = 'wait: loop {
                    for message in session.poll_messages().unwrap() {
                        let packet = decode_trans_packet(&message).unwrap();
                        if packet.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                            let (destination, payload) = decode_connected_payload_v2(packet.payload, client_keys).unwrap();
                            assert_eq!(destination, client_auth.local_id);
                            break 'wait payload;
                        }
                    }
                    assert!(Instant::now() < deadline, "直接业务根端口应答超时");
                    std::thread::sleep(Duration::from_millis(5));
                };
                let mut socket = channel_client.connect_socket(endpoint.ip(), &port_response).unwrap();
                send_encrypted_packet(&mut socket.session, &socket.transport_key,
                    &wrap_packet_bytes(b"fixture direct request").unwrap()).unwrap();
                let reply = receive_encrypted_business_packet_with_fallback(&mut socket.session,
                    &socket.transport_key, None, Duration::from_secs(5)).unwrap();
                assert_eq!(unwrap_packet_bytes(&reply).unwrap(), b"fixture direct response");
                let authenticated = server.join().unwrap();
                assert!(authenticated.keys().inbound == client_keys.outbound);
            });
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
