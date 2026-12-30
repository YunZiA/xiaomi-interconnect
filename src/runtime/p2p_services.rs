//! 将 SDK 交付的 Wi-Fi Direct 通道分发给当前代次的互传、剪贴板与投屏服务。

use crate::continuity::channel_rpc::SocketBusinessDispatch;
use crate::continuity::netbus::service::{supported_logical_service, SupportedLogicalService};
use crate::continuity::netbus::session_registry::SessionHandle;
use crate::runtime::{plugins::PluginHost, Runtime};
use crate::services::channel_socket::ChannelSocketWorker;
use interconnect_core::sdk::protocol::p2p::{P2pClient, P2pServices, P2pSocket};
use std::sync::Arc;

/// 协议工作线程持有的业务端口只可访问其装配时所属的会话代次。
struct GenerationDispatch {
    host: Arc<PluginHost>,
    sessions: SessionHandle,
}

impl SocketBusinessDispatch for GenerationDispatch {
    fn is_registered_stream(&self, service: &str) -> bool {
        self.host.registry.channel_kind(service)
            == Some(interconnect_core::sdk::ServiceChannelKind::Stream)
    }

    fn serve_registered_stream(
        &self,
        mut socket: P2pSocket,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> anyhow::Result<()> {
        use interconnect_core::sdk::{AuthenticatedTrust, ChannelContext, ChannelDirection};
        anyhow::ensure!(self.sessions.is_active(), "流通道所属运行代次已结束");
        let peer = socket
            .peer
            .ok_or_else(|| anyhow::anyhow!("流通道缺少已认证对端"))?;
        stop.check()?;
        let guard = self
            .sessions
            .routes
            .register_inbound_stream(&peer.short_id.to_string(), &socket.service_name);
        self.host.registry.serve_authenticated_stream_for_account(
            ChannelContext {
                peer,
                service_name: socket.service_name,
                channel_id: socket.connection.server_channel_id,
                medium: interconnect_core::sdk::MediumKind::WifiP2p,
                direction: ChannelDirection::Inbound,
                trust: AuthenticatedTrust::D2d,
                sender: guard.sender(),
            },
            &mut socket.connection,
            stop,
            socket.route_alive,
            None,
        )
    }

    fn open_registered_rpc(
        &self,
        service: &str,
        peer: &str,
        authenticated_peer: Option<&crate::continuity::netbus::peer::PeerIdentity>,
        channel_id: u32,
        direction: interconnect_core::sdk::ChannelDirection,
        sender: Option<interconnect_core::sdk::ChannelSender>,
    ) -> anyhow::Result<Option<interconnect_core::sdk::RpcChannel>> {
        use interconnect_core::sdk::{AuthenticatedTrust, ChannelContext, MediumKind};
        if !self.host.registry.contains(service) {
            return Ok(None);
        }
        anyhow::ensure!(
            self.host.registry.channel_kind(service)
                == Some(interconnect_core::sdk::ServiceChannelKind::Rpc),
            "已注册 Stream 不可作为 RPC 分发"
        );
        anyhow::ensure!(self.sessions.is_active(), "RPC 所属运行代次已结束");
        let identity = authenticated_peer
            .cloned()
            .or_else(|| self.sessions.resolve_authenticated_peer(peer))
            .ok_or_else(|| anyhow::anyhow!("RPC 缺少已认证对端"))?;
        anyhow::ensure!(identity.matches(peer), "RPC 对端身份不匹配");
        let sender = sender.ok_or_else(|| anyhow::anyhow!("RPC 发送句柄不存在"))?;
        self.host
            .registry
            .attach_authenticated_rpc(ChannelContext {
                peer: identity,
                service_name: service.into(),
                channel_id,
                medium: MediumKind::WifiP2p,
                direction,
                trust: AuthenticatedTrust::D2d,
                sender,
            })
            .map(Some)
    }

    fn dispatch(&self, service: &str, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        if !self.service_enabled(service) {
            return Vec::new();
        }
        self.host.dispatch(service, peer, payload)
    }
    fn register_route_sender(
        &self,
        peer: &str,
        service: &str,
    ) -> Option<crate::continuity::netbus::session_registry::PluginRouteGuard> {
        self.sessions.is_active().then(|| {
            let key = self.sessions.resolve_authenticated_peer(peer).map_or_else(
                || peer.to_string(),
                |identity| identity.short_id.to_string(),
            );
            self.sessions.routes.register(&key, service)
        })
    }
    fn flush_route(&self, peer: &str, service: &str) {
        if matches!(service.rsplit(':').next(), Some("cast" | "car-cast")) {
            self.host
                .flush_cast_broadcast_for_generation(&self.sessions);
        }
        self.host
            .flush_route_for_generation(&self.sessions, peer, service);
    }
    fn observe_endpoint(&self, peer: &str, endpoint_ip: &str) {
        if self.sessions.is_active() {
            self.host
                .mirror_cast
                .set_peer_ip(peer, endpoint_ip.to_string());
        }
    }
    fn service_enabled(&self, service: &str) -> bool {
        if self.host.registry.contains(service) {
            return self.sessions.is_active() && self.host.registry.is_enabled(service);
        }
        self.sessions.is_active()
            && match service.rsplit(':').next() {
                Some("cast" | "car-cast" | "miHandoff" | "miplayService") => {
                    self.host.is_mirror_relay_enabled()
                }
                Some("NotificationTrans" | "notifi_trans") => {
                    self.host.notify_trans.is_relay_enabled()
                }
                _ => true,
            }
    }
}

struct P2pAdapter {
    dispatch: Arc<GenerationDispatch>,
    worker: ChannelSocketWorker,
    p2p_policy: Arc<interconnect_core::sdk::P2pPolicy>,
    /// 发送和接收复用同一注册项，在蓝牙交接阶段先按本代次的收件归属拦截入站建组。
    receive_files: bool,
}

impl P2pServices for P2pAdapter {
    fn accepts(&self, service: &str) -> bool {
        match supported_logical_service(service) {
            None => false,
            Some(SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare) => {
                self.receive_files && self.dispatch.service_enabled(service)
            }
            Some(_) => self.dispatch.service_enabled(service),
        }
    }

    fn serve_socket(&self, socket: P2pSocket) -> anyhow::Result<()> {
        (self.worker)(socket)
    }

    fn renew_on_keepalive(&self, primary: &str) -> bool {
        !matches!(
            supported_logical_service(primary),
            Some(SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare)
        )
    }

    fn shared_link_active(
        &self,
        peer: Option<&crate::continuity::netbus::peer::PeerIdentity>,
        endpoint: std::net::SocketAddr,
    ) -> bool {
        let host = &self.dispatch.host;
        if !self.dispatch.sessions.is_active() {
            return false;
        }
        let active = |target: &str| {
            host.cast.is_device_active(target) || host.mirror_cast.has_session_for(target)
        };
        peer.map_or_else(
            || active(&endpoint.ip().to_string()),
            |peer| {
                active(&peer.short_id.to_string())
                    || (!peer.cert_did.is_empty() && active(&peer.cert_did))
            },
        )
    }
}

impl Runtime {
    pub(super) fn build_p2p_client(
        self: &Arc<Self>,
        stop: crate::continuity::netbus::lifecycle::ServiceStopToken,
        clipboard_history: Arc<crate::services::clipboard::history::OutboundClipboardHistory>,
    ) -> P2pClient {
        let host = self.plugin_host.clone();
        let stop = stop.child();
        // WLAN 认证表仅由 SDK 所有。这里的独立邮箱只装配业务专用数据通道与本地历史。
        let sessions = host.begin_session_generation();
        if stop.is_stopped() {
            sessions.invalidate();
        }
        let dispatch = Arc::new(GenerationDispatch {
            host: host.clone(),
            sessions: sessions.clone(),
        });
        let socket_worker = crate::services::channel_socket::build_socket_worker(
            self.file_transfer.clone(),
            dispatch.clone(),
            stop.clone(),
        );
        let transfer = self.file_transfer.clone();
        let mut inline_business = interconnect_core::sdk::InlineBusinessRegistry::for_generation(
            host.registry.clone(),
            stop.clone(),
            sessions,
        );
        crate::services::file_transfer::channel_adapter::register_inline(
            &mut inline_business,
            transfer,
        )
        .expect("内联业务服务别名应唯一");
        crate::services::clipboard::channel_adapter::register_inline(
            &mut inline_business,
            clipboard_history,
            stop.clone(),
        )
        .expect("剪贴板内联服务别名应唯一");
        P2pClient::new(
            self.p2p_policy.clone(),
            stop,
            Arc::new(P2pAdapter {
                dispatch,
                worker: socket_worker,
                p2p_policy: self.p2p_policy.clone(),
                receive_files: self.owns_business(crate::host::device_profile::Business::Receive)
                    && self.device_mode() != crate::host::device_profile::DeviceMode::OtherPc,
            }),
            inline_business,
        )
    }

    pub(super) fn p2p_client(&self) -> anyhow::Result<P2pClient> {
        let generation = self
            .transport
            .current_generation()
            .ok_or_else(|| anyhow::anyhow!("SDK 业务代次尚未装配"))?;
        generation.p2p_client.stop_token().check()?;
        Ok(generation.p2p_client.clone())
    }
}

#[cfg(test)]
mod clipboard_stream_tests {
    use super::*;
    use crate::continuity::channel_rpc::*;
    use crate::continuity::netbus::peer::PeerIdentity;
    use crate::services::clipboard::{history::OutboundClipboardHistory, topic_payload::MimeCode};
    use interconnect_core::sdk::protocol::channel_rpc::ChannelRpcServer;
    use prost::Message;
    use std::time::Duration;

    #[test]
    fn transfer_keepalive_requires_a_cast_on_the_same_peer_and_generation() {
        let host = PluginHost::new("fixture-host");
        let sessions = host.begin_session_generation();
        let p2p_policy = Arc::new(interconnect_core::sdk::P2pPolicy::default());
        let mut adapter = P2pAdapter {
            dispatch: Arc::new(GenerationDispatch {
                host: host.clone(),
                sessions: sessions.clone(),
            }),
            worker: Arc::new(|_| panic!("不应打开数据通道")),
            p2p_policy: p2p_policy.clone(),
            receive_files: true,
        };
        assert!(adapter.accepts("pcmanager:miLyraShareTransfer"));
        adapter.receive_files = false;
        assert!(!adapter.accepts("pcmanager:miLyraShareTransfer"));
        assert!(!adapter.accepts("fixture:CrossFileShare"));
        let endpoint = "192.0.2.1:12345".parse().unwrap();
        let peer =
            PeerIdentity::from_authenticated(Some("AABBCCDD"), "fixture-peer", None).unwrap();
        let other =
            PeerIdentity::from_authenticated(Some("11223344"), "fixture-other", None).unwrap();
        assert!(!adapter.renew_on_keepalive("pcmanager:miLyraShareTransfer"));
        assert!(!adapter.renew_on_keepalive("fixture:CrossFileShare"));
        assert!(adapter.renew_on_keepalive("fixture:cast"));
        assert!(!adapter.shared_link_active(Some(&peer), endpoint));
        // 同对端物理直连共享租约由 SDK `P2pPolicy::has_other_shared_peer_lease` 排除自身计数判定，
        // `shared_link_active` 仅反映独立应用层会话（如投屏），避免单会话自身租约将 35s 空闲释放延长至 30 分钟。
        let lease1 = p2p_policy.acquire_peer_link_lease(peer.short_id, endpoint);
        assert!(!adapter.shared_link_active(Some(&peer), endpoint));
        assert!(!p2p_policy.has_other_shared_peer_lease(Some(&peer), endpoint, 1));
        assert!(p2p_policy.has_other_shared_peer_lease(Some(&peer), endpoint, 0));
        let lease2 = p2p_policy.acquire_peer_link_lease(peer.short_id, endpoint);
        assert!(p2p_policy.has_other_shared_peer_lease(Some(&peer), endpoint, 1));
        assert!(!p2p_policy.has_other_shared_peer_lease(
            Some(&other),
            "192.0.2.2:12345".parse().unwrap(),
            0
        ));
        drop(lease2);
        assert!(!p2p_policy.has_other_shared_peer_lease(Some(&peer), endpoint, 1));
        drop(lease1);
        assert!(!p2p_policy.has_other_shared_peer_lease(Some(&peer), endpoint, 0));
        let operation = host
            .cast
            .begin_operation(&["AABBCCDD"], &Default::default());
        assert!(adapter.shared_link_active(Some(&peer), endpoint));
        assert!(!adapter.shared_link_active(Some(&other), endpoint));
        sessions.invalidate();
        assert!(!adapter.shared_link_active(Some(&peer), endpoint));
        host.cast.finish_operation(&operation);
    }

    fn attach_fixture(
        server: &mut ChannelRpcServer,
        worker: ChannelSocketWorker,
        peer: PeerIdentity,
        service: &'static str,
    ) {
        server
            .start_socket_worker(Arc::new(move |job| {
                worker(P2pSocket {
                    connection: job.accept()?,
                    peer: Some(peer.clone()),
                    service_name: service.into(),
                    route_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                })
            }))
            .unwrap();
    }

    /// 从应用原有 Socket worker 进入注册表。测试夹具交付已认证上下文，
    /// 完整的证书认证与实际传输组合由 SDK 双 Engine 测试另行覆盖。
    #[test]
    fn legacy_socket_worker_serves_registered_clipboard_text_and_multiblock_stream() {
        let host = PluginHost::new("fixture-host");
        let sessions = host.begin_session_generation();
        let stop = interconnect_core::driver_api::StopToken::default();
        let history = Arc::new(OutboundClipboardHistory::new());
        let (text_sequence, _, _) = history.prepare_text_for_command(1, "fixture clipboard text");
        let bytes: Vec<u8> = (0..150_000u32).map(|value| (value % 251) as u8).collect();
        let (file_sequence, _, _) = history
            .prepare_file_for_command(
                2,
                MimeCode::OctetStream,
                "application/octet-stream",
                "fixture.bin",
                bytes.clone(),
                Vec::new(),
            )
            .unwrap();
        host.clipboard_stream
            .install_generation(history, stop.clone());
        let dispatch: Arc<dyn SocketBusinessDispatch> = Arc::new(GenerationDispatch {
            host: host.clone(),
            sessions: sessions.clone(),
        });
        let root =
            std::env::temp_dir().join(format!("clipboard-stream-fixture-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(crate::services::file_transfer::FileTransferEngine::new(
            &root, &root,
        ));
        let worker =
            crate::services::channel_socket::build_socket_worker(transfer, dispatch, stop.clone());
        let client = ChannelRpcClient::new();
        let mut server =
            ChannelRpcServer::from_connection_private_data(&client.connection_private_data())
                .unwrap();
        let open = server.open_response().unwrap();
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"),
            "fixture-certificate",
            Some("127.0.0.1:12345".parse().unwrap()),
        )
        .unwrap();
        let _registered = sessions.register(&peer).unwrap();
        attach_fixture(
            &mut server,
            worker,
            peer,
            "com.milink.service:UniversalClipboard",
        );
        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        assert_eq!(
            client
                .fetch_text_item_from_session(
                    &mut connection.session,
                    text_sequence,
                    0,
                    TEXT_MIME_CODE as u8
                )
                .unwrap(),
            "fixture clipboard text",
        );
        let request = ChannelMessage {
            message_type: MessageType::RequestFileContent as i32,
            body: Some(channel_message::Body::RequestFileContent(
                RequestFileContent {
                    sequence_id: i32::from(file_sequence),
                    item_id: 0,
                },
            )),
        };
        let mut stream =
            EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        stream
            .send_packet(&wrap_packet_bytes(&request.encode_to_vec()).unwrap())
            .unwrap();
        let metadata =
            parse_packet_file_metadata(&stream.receive_packet(Duration::from_secs(3)).unwrap())
                .unwrap();
        assert_eq!(metadata.content_len, bytes.len());
        assert_eq!(metadata.content_type, "application/octet-stream");
        stream
            .send_packet(&wrap_file_stream_state(metadata.packet_id, 2, 0xffff))
            .unwrap();
        let mut received = Vec::new();
        stream
            .receive_to_writer(
                metadata.packet_id,
                metadata.content_len,
                &mut received,
                |_, _| true,
            )
            .unwrap();
        assert_eq!(received, bytes);
        host.registry
            .set_enabled("universalClipboard", false)
            .unwrap();
        stop.request_stop();
        drop(server);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn registered_remote_file_data_handler_receives_compatible_unknown_length_index() {
        use interconnect_core::sdk::protocol::channel_rpc as core;
        use interconnect_core::sdk::{
            AuthenticatedTrust, ChannelContext, ChannelDirection, MediumKind,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Instant;
        let host = PluginHost::new("fixture-host");
        let sessions = host.begin_session_generation();
        let stop = interconnect_core::driver_api::StopToken::default();
        let route_alive = Arc::new(AtomicBool::new(true));
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"),
            "fixture-certificate",
            Some("127.0.0.1:12345".parse().unwrap()),
        )
        .unwrap();
        let peer_id = peer.short_id.to_string();
        let _registered = sessions.register(&peer).unwrap();
        // 数据服务只消费已开通的连接；先控后数及 52019 重试由既有编排回归覆盖。
        host.remote_file
            .register_peer(&peer_id, "fixture", "127.0.0.1");
        let registry = host.registry.clone();
        let client = core::ChannelRpcClient::new();
        let mut server = core::ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.remote", 2, 2),
        )
        .unwrap();
        let open = server.open_response().unwrap();
        let response =
            core::ResponseOfPeerPort::decode(core::decode_channel_protocol(&open).unwrap().payload)
                .unwrap();
        let fallback = core::derive_proxy_channel_secret_key(
            &client.user_security_key(),
            &response.user_security_key,
        );
        let job = server.take_socket_job().unwrap();
        let payload = serde_json::json!([{
            "_id": "fixture-entry",
            "_data": "/sdcard/Fixture/file.txt",
            "_size": 17,
            "_fixture_padding": "v".repeat(150_000),
        }])
        .to_string()
        .into_bytes();
        let sender = std::thread::spawn(move || {
            let mut connection = job.accept().unwrap();
            let mut metadata = wrap_packet_file_metadata_with_tag(
                payload.len(),
                "application/json",
                "fixture.json",
                r#"{"file_type":"android_type_DB"}"#,
            )
            .unwrap();
            // Packet::FromFile 元数据的首个 u64 内容长度字段。
            metadata[68..76].copy_from_slice(&u64::MAX.to_be_bytes());
            send_encrypted_packet(&mut connection.session, &fallback, &metadata).unwrap();
            let mut stream =
                EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let acceptance = stream.receive_packet(Duration::from_secs(3)).unwrap();
            stream
                .send_from_reader(
                    &mut std::io::Cursor::new(&payload),
                    payload.len(),
                    &acceptance,
                    Duration::from_secs(3),
                    |_, _| true,
                )
                .unwrap();
        });
        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let worker_alive = route_alive.clone();
        let worker_stop = stop.clone();
        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let service_name = "com.milink.service:DistributedFileServer";
            let guard = sessions
                .routes
                .register(&peer.short_id.to_string(), service_name);
            let _ = registry.serve_authenticated_borrowed_stream(
                ChannelContext {
                    peer,
                    service_name: service_name.into(),
                    channel_id: connection.server_channel_id,
                    medium: MediumKind::Wlan,
                    direction: ChannelDirection::Outbound,
                    trust: AuthenticatedTrust::D2d,
                    sender: guard.sender(),
                },
                &mut connection.session,
                &connection.transport_key,
                Some(&fallback),
                &worker_stop,
                worker_alive,
            );
            done.send(()).unwrap();
        });
        sender.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if host
                .remote_file
                .list_directory(&peer_id, "/sdcard/Fixture")
                .is_ok_and(|items| {
                    items
                        .iter()
                        .any(|item| item.name == "file.txt" && item.size == 17)
                })
            {
                break;
            }
            assert!(Instant::now() < deadline, "已注册远程数据流未导入测试索引");
            std::thread::sleep(Duration::from_millis(10));
        }
        route_alive.store(false, Ordering::Release);
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert!(!host.remote_file.is_data_channel_ready(&peer_id));
    }

    #[test]
    fn registered_mishare_stream_keeps_confirmation_denial_before_file_stream_admission() {
        use crate::services::file_transfer::protocol::{
            MiShareFileInfo, MiShareFileSendProtocol, MiShareFileSendRequest,
            MiShareFileSendRequestResponse, MISHARE_TAG_FILE_SEND_REQUEST,
            MISHARE_TAG_FILE_SEND_RESPONSE,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let host = PluginHost::new("fixture-host");
        let sessions = host.begin_session_generation();
        let stop = interconnect_core::driver_api::StopToken::default();
        let root =
            std::env::temp_dir().join(format!("mishare-registry-fixture-{}", uuid::Uuid::new_v4()));
        let registered = Arc::new(crate::services::file_transfer::FileTransferEngine::new(
            root.join("inbound"),
            &root,
        ));
        crate::services::file_transfer::channel_adapter::register(
            &host.registry,
            registered.clone(),
        )
        .unwrap();
        // 旧 fallback 引擎装有同意处理器；本测试必须经 Registry 选择未装处理器的真实业务实例。
        let fallback = Arc::new(crate::services::file_transfer::FileTransferEngine::new(
            root.join("fallback"),
            &root,
        ));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let calls = fallback_calls.clone();
        fallback.install_confirmation_handler(Arc::new(move |request| {
            calls.fetch_add(1, Ordering::Relaxed);
            if let Some(reply) = request.reply {
                reply.decide(true);
            }
        }));
        let dispatch: Arc<dyn SocketBusinessDispatch> = Arc::new(GenerationDispatch {
            host: host.clone(),
            sessions: sessions.clone(),
        });
        let worker =
            crate::services::channel_socket::build_socket_worker(fallback, dispatch, stop.clone());
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data_for_app("com.miui.mishare.connectivity"),
        )
        .unwrap();
        let open = server.open_response().unwrap();
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"),
            "fixture-certificate",
            Some("127.0.0.1:12345".parse().unwrap()),
        )
        .unwrap();
        let _registered_peer = sessions.register(&peer).unwrap();
        attach_fixture(&mut server, worker, peer, "pcmanager:miLyraShareTransfer");
        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let request = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            version: 1,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: "fixture-sender".into(),
                job_id: "fixture-job".into(),
                file_info: vec![MiShareFileInfo {
                    name: "fixture.bin".into(),
                    size: 5,
                    id: "fixture-item".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec(),
        };
        let mut stream =
            EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        stream
            .send_control_packet(&wrap_packet_bytes(&request.encode_to_vec()).unwrap())
            .unwrap();
        let response = loop {
            let packet = stream.receive_packet(Duration::from_secs(3)).unwrap();
            let Ok(payload) = unwrap_packet_bytes(&packet) else {
                continue;
            };
            let Ok(reply) = MiShareFileSendProtocol::decode(payload) else {
                continue;
            };
            if reply.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                break MiShareFileSendRequestResponse::decode(reply.body.as_slice()).unwrap();
            }
        };
        assert_eq!(response.reject_reason, 1);
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 0);
        // 迟到的数据流元数据不能重开拒绝的接收闸门。
        stream
            .send_control_packet(
                &wrap_packet_file_metadata_with_tag(
                    5,
                    "application/octet-stream",
                    "fixture.bin",
                    "fixture-item",
                )
                .unwrap(),
            )
            .unwrap();
        let rejection = wrap_file_stream_state(0, 4, 0xffff);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("互传流拒绝超时");
            if stream.receive_packet(remaining).unwrap() == rejection {
                break;
            }
        }
        assert!(registered.get_progress("inbound-fixture-job").is_none());
        assert!(std::fs::read_dir(root.join("inbound"))
            .unwrap()
            .next()
            .is_none());
        stop.request_stop();
        drop(server);
        let _ = std::fs::remove_dir_all(root);
    }
}
