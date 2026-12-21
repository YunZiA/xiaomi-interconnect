//! 将具体业务实例装配到通用会话端口。此处不维护线路状态机。

use crate::continuity::channel_rpc::{ClipboardSessionSink, SocketBusinessDispatch};
use crate::continuity::session::bindings::SessionBindings;
use crate::continuity::session::service_events::ServiceEventSink;
use crate::runtime::{plugins::PluginHost, Runtime};
use std::sync::Arc;
use crate::continuity::netbus::session_registry::SessionHandle;

/// 协议工作线程持有的业务端口只可访问其装配时所属的会话代次。
struct GenerationDispatch {
    host: Arc<PluginHost>,
    sessions: SessionHandle,
}

impl SocketBusinessDispatch for GenerationDispatch {
    fn is_registered_stream(&self, service: &str) -> bool {
        self.host.registry.channel_kind(service) == Some(interconnect_core::sdk::ServiceChannelKind::Stream)
    }

    fn serve_registered_client_stream(
        &self,
        channel: crate::continuity::session::client_handlers::ClientChannel<'_>,
    ) -> anyhow::Result<()> {
        use interconnect_core::sdk::{AuthenticatedTrust, ChannelContext, ChannelDirection, MediumKind};
        anyhow::ensure!(self.sessions.is_active(), "客户端流所属运行代次已结束");
        channel.stop.check()?;
        let peer = self.sessions.resolve_authenticated_peer(channel.peer_id)
            .ok_or_else(|| anyhow::anyhow!("客户端流缺少认证对端"))?;
        let guard = self.sessions.routes.register(&peer.short_id.to_string(), channel.service_name);
        self.host.registry.serve_authenticated_borrowed_stream(
            ChannelContext {
                peer,
                service_name: channel.service_name.into(),
                channel_id: channel.channel_id,
                medium: MediumKind::Wlan,
                direction: ChannelDirection::Outbound,
                trust: AuthenticatedTrust::D2d,
                sender: guard.sender(),
            },
            channel.socket,
            channel.transport_key,
            channel.fallback_key,
            channel.stop,
            channel.route_alive.clone(),
        )
    }

    fn serve_registered_stream(
        &self,
        connection: crate::continuity::channel_rpc::ChannelSocketConnection,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> anyhow::Result<()> {
        use interconnect_core::sdk::{AuthenticatedTrust, ChannelContext, ChannelDirection};
        use interconnect_core::sdk::protocol::channel_rpc::ChannelSocketConnection as CoreConnection;
        anyhow::ensure!(self.sessions.is_active(), "流通道所属运行代次已结束");
        let business = connection.business.ok_or_else(|| anyhow::anyhow!("流通道缺少已认证对端"))?;
        business.stop.check()?;
        let peer = &business.peer;
        let guard = self.sessions.routes.register(&peer.short_id.to_string(), &business.service_name);
        let channel_id = connection.server_channel_id;
        let mut socket = CoreConnection {
            session: connection.session,
            transport_key: connection.transport_key,
            server_channel_id: channel_id,
        };
        let authenticated_account = (!business.authenticated_account.is_empty()).then_some(business.authenticated_account);
        self.host.registry.serve_authenticated_stream_for_account(
            ChannelContext {
                peer: business.peer,
                service_name: business.service_name,
                channel_id,
                medium: business.medium,
                direction: ChannelDirection::Inbound,
                trust: if authenticated_account.is_some() { AuthenticatedTrust::SameAccount } else { AuthenticatedTrust::D2d },
                sender: guard.sender(),
            },
            &mut socket,
            stop,
            connection.route_alive,
            authenticated_account.as_deref(),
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
        anyhow::ensure!(self.host.registry.channel_kind(service) == Some(interconnect_core::sdk::ServiceChannelKind::Rpc),
            "已注册 Stream 不可作为 RPC 分发");
        anyhow::ensure!(self.sessions.is_active(), "RPC 所属运行代次已结束");
        let identity = authenticated_peer.cloned().or_else(|| self.sessions.resolve_authenticated_peer(peer))
            .ok_or_else(|| anyhow::anyhow!("RPC 缺少已认证对端"))?;
        anyhow::ensure!(identity.matches(peer), "RPC 对端身份不匹配");
        let sender = sender.ok_or_else(|| anyhow::anyhow!("RPC 发送句柄不存在"))?;
        self.host.registry.attach_authenticated_rpc(ChannelContext {
            peer: identity,
            service_name: service.into(),
            channel_id,
            medium: MediumKind::Wlan,
            direction,
            trust: AuthenticatedTrust::D2d,
            sender,
        }).map(Some)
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
            let key = self.sessions.resolve_authenticated_peer(peer).map_or_else(|| peer.to_string(), |identity| identity.short_id.to_string());
            self.sessions.routes.register(&key, service)
        })
    }
    fn flush_route(&self, peer: &str, service: &str) {
        if matches!(service.rsplit(':').next(), Some("cast" | "car-cast")) {
            self.host.flush_cast_broadcast_for_generation(&self.sessions);
        }
        self.host.flush_route_for_generation(&self.sessions, peer, service);
    }
    fn observe_endpoint(&self, peer: &str, endpoint_ip: &str) {
        if self.sessions.is_active() {
            self.host.mirror_cast.set_peer_ip(peer, endpoint_ip.to_string());
        }
    }
    fn service_enabled(&self, service: &str) -> bool {
        if self.host.registry.contains(service) {
            return self.sessions.is_active() && self.host.registry.is_enabled(service);
        }
        self.sessions.is_active() && match service.rsplit(':').next() {
            Some("cast" | "car-cast" | "miHandoff" | "miplayService") => {
                self.host.is_mirror_relay_enabled()
            }
            Some("NotificationTrans" | "notifi_trans") => self.host.notify_trans.is_relay_enabled(),
            _ => true,
        }
    }
}

impl Runtime {
    /// 为一次服务运行创建独立绑定。业务实例可以共享，事件与剪贴板目录按运行代次注入。
    pub(crate) fn build_session_bindings(
        self: &Arc<Self>,
        events: ServiceEventSink,
        stop: crate::continuity::netbus::lifecycle::ServiceStopToken,
    ) -> SessionBindings {
        let host = self.plugin_host.clone();
        // WLAN 认证表仅由 SDK 所有。这里的独立邮箱只装配业务专用数据通道与本地历史。
        let sessions = host.begin_session_generation();
        if stop.is_stopped() {
            sessions.invalidate();
        }
        let dispatch: Arc<dyn SocketBusinessDispatch> = Arc::new(GenerationDispatch {
            host: host.clone(),
            sessions: sessions.clone(),
        });
        let clipboard_history = Arc::new(
            crate::services::clipboard::history::OutboundClipboardHistory::with_data_dir(
                &self.config.data_dir,
            ),
        );
        let clipboard: Arc<dyn ClipboardSessionSink> = clipboard_history.clone();
        host.clipboard_stream.install_generation(clipboard.clone(), stop.clone());
        let socket_worker = crate::services::channel_socket::build_socket_worker(
            self.file_transfer.clone(),
            clipboard.clone(),
            dispatch.clone(),
            stop.clone(),
        );
        let mut client_channels =
            crate::continuity::session::client_handlers::ClientChannelHandlers::default();
        let local_remote = host.remote_file.clone();
        crate::services::notify_trans::channel_adapter::register(
            &mut client_channels,
            host.notify_trans.clone(),
            Arc::new(move || local_remote.local_device_id()),
            dispatch.clone(),
        );
        crate::services::mirror::channel_adapter::register(
            &mut client_channels,
            host.cast.clone(),
            host.mirror_cast.clone(),
            dispatch.clone(),
        );
        crate::services::remote_file::channel_adapter::register(
            &mut client_channels,
            host.remote_file.clone(),
            dispatch.clone(),
        );
        crate::services::ringfind::channel_adapter::register(
            &mut client_channels,
            dispatch.clone(),
        );
        let transfer = self.file_transfer.clone();
        let mut inline_business = crate::continuity::session::inline_business::InlineBusinessRegistry::for_generation(
            host.registry.clone(), stop.clone(), sessions.clone(),
        );
        crate::services::file_transfer::channel_adapter::register_inline(&mut inline_business, transfer)
            .expect("内联业务服务别名应唯一");
        crate::services::clipboard::channel_adapter::register_inline(&mut inline_business, clipboard_history, stop.clone())
            .expect("剪贴板内联服务别名应唯一");
        let remote_service = host.remote_file.clone();
        let route_handlers = client_channels.clone();
        let route_orchestrator: crate::continuity::session::route_orchestration::RouteOrchestratorFactory =
            Arc::new(move || Box::new(crate::services::remote_file::orchestrator::RemoteFileRouteOrchestrator::with_service(
                remote_service.clone(), route_handlers.clone(),
            )));
        let flush_host = host.clone();
        let flush_sessions = sessions.clone();
        let mut route_activities = crate::continuity::session::route_activity::RouteActivityRegistry::default();
        crate::services::notify_trans::session_activity::register(&mut route_activities, host.notify_trans.clone());
        SessionBindings {
            p2p: Arc::new(crate::continuity::transport::p2p::P2pTransport::new(
                self.p2p_policy.clone(),
                stop,
            )),
            events,
            clipboard,
            topics: self.engine.topics().clone(),
            socket_worker,
            dispatch,
            client_channels,
            sessions,
            route_activities,
            route_orchestrator,
            inline_business,
            flush_peer: Arc::new(move |peer| {
                flush_host.flush_outbound_for_generation(&flush_sessions, peer);
            }),
        }
    }

    pub(crate) fn session_bindings(self: &Arc<Self>) -> anyhow::Result<SessionBindings> {
        let slot = self
            .session_bindings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bindings = slot.as_ref().ok_or_else(|| anyhow::anyhow!("SDK 业务代次尚未装配"))?;
        bindings.p2p.stop.check()?;
        Ok(bindings.clone())
    }
}

#[cfg(test)]
mod clipboard_stream_tests {
    use super::*;
    use crate::continuity::channel_rpc::*;
    use crate::continuity::netbus::peer::PeerIdentity;
    use crate::services::clipboard::{history::OutboundClipboardHistory, topic_payload::MimeCode};
    use std::time::Duration;
    use prost::Message;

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
        let (file_sequence, _, _) = history.prepare_file_for_command(
            2, MimeCode::OctetStream, "application/octet-stream", "fixture.bin", bytes.clone(), Vec::new(),
        ).unwrap();
        host.clipboard_stream.install_generation(history, stop.clone());
        let dispatch: Arc<dyn SocketBusinessDispatch> = Arc::new(GenerationDispatch { host: host.clone(), sessions: sessions.clone() });
        let root = std::env::temp_dir().join(format!("clipboard-stream-fixture-{}", uuid::Uuid::new_v4()));
        let transfer = Arc::new(crate::services::file_transfer::FileTransferEngine::new(&root, &root));
        // 故意不向旧 Socket 分派器注入历史，证明真实应答来自已注册 Stream Handler。
        let worker = crate::services::channel_socket::build_socket_worker(transfer, Arc::new(()), dispatch, stop.clone());
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data_for_service(
            &client.connection_private_data(), false,
        ).unwrap();
        let open = server.open_response().unwrap();
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"), "fixture-certificate", Some("127.0.0.1:12345".parse().unwrap()),
        ).unwrap();
        let _registered = sessions.register(&peer).unwrap();
        server.start_socket_worker_for(worker, Some(ChannelBusinessContext {
            peer,
            service_name: "com.milink.service:UniversalClipboard".into(),
            authenticated_account: "fixture-account".into(),
            stop: stop.clone(),
            medium: interconnect_core::sdk::MediumKind::Wlan,
        })).unwrap();
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &open).unwrap();
        assert_eq!(
            client.fetch_text_item_from_session(&mut connection.session, text_sequence, 0, TEXT_MIME_CODE as u8).unwrap(),
            "fixture clipboard text",
        );
        let request = ChannelMessage {
            message_type: MessageType::RequestFileContent as i32,
            body: Some(channel_message::Body::RequestFileContent(RequestFileContent {
                sequence_id: i32::from(file_sequence),
                item_id: 0,
            })),
        };
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        stream.send_packet(&wrap_packet_bytes(&request.encode_to_vec()).unwrap()).unwrap();
        let metadata = parse_packet_file_metadata(&stream.receive_packet(Duration::from_secs(3)).unwrap()).unwrap();
        assert_eq!(metadata.content_len, bytes.len());
        assert_eq!(metadata.content_type, "application/octet-stream");
        stream.send_packet(&wrap_file_stream_state(metadata.packet_id, 2, 0xffff)).unwrap();
        let mut received = Vec::new();
        stream.receive_to_writer(metadata.packet_id, metadata.content_len, &mut received, |_, _| true).unwrap();
        assert_eq!(received, bytes);
        host.registry.set_enabled("universalClipboard", false).unwrap();
        stop.request_stop();
        drop(server);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn registered_remote_file_data_handler_receives_compatible_unknown_length_index() {
        use crate::continuity::session::client_handlers::{ClientChannel, ClientChannelHandlers};
        use std::sync::{atomic::{AtomicBool, Ordering}, mpsc};
        use std::time::Instant;
        use interconnect_core::sdk::protocol::channel_rpc as core;
        let host = PluginHost::new("fixture-host");
        let sessions = host.begin_session_generation();
        let stop = interconnect_core::driver_api::StopToken::default();
        let route_alive = Arc::new(AtomicBool::new(true));
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"), "fixture-certificate", Some("127.0.0.1:12345".parse().unwrap()),
        ).unwrap();
        let peer_id = peer.short_id.to_string();
        let _registered = sessions.register(&peer).unwrap();
        // 数据服务只消费已开通的连接；先控后数及 52019 重试由既有编排回归覆盖。
        host.remote_file.register_peer(&peer_id, "fixture", "127.0.0.1");
        let dispatch: Arc<dyn SocketBusinessDispatch> = Arc::new(GenerationDispatch { host: host.clone(), sessions });
        let mut handlers = ClientChannelHandlers::default();
        crate::services::remote_file::channel_adapter::register(&mut handlers, host.remote_file.clone(), dispatch);
        let handler = handlers.select("com.milink.service:DistributedFileServer", &[], false).unwrap();
        let client = core::ChannelRpcClient::new();
        let mut server = core::ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.remote", 2, 2),
        ).unwrap();
        let open = server.open_response().unwrap();
        let response = core::ResponseOfPeerPort::decode(core::decode_channel_protocol(&open).unwrap().payload).unwrap();
        let fallback = core::derive_proxy_channel_secret_key(&client.user_security_key(), &response.user_security_key);
        let job = server.take_socket_job().unwrap();
        let payload = serde_json::json!([{
            "_id": "fixture-entry",
            "_data": "/sdcard/Fixture/file.txt",
            "_size": 17,
            "_fixture_padding": "v".repeat(150_000),
        }]).to_string().into_bytes();
        let sender = std::thread::spawn(move || {
            let mut connection = job.accept().unwrap();
            let mut metadata = wrap_packet_file_metadata_with_tag(
                payload.len(), "application/json", "fixture.json", r#"{"file_type":"android_type_DB"}"#,
            ).unwrap();
            // Packet::FromFile 元数据的首个 u64 内容长度字段。
            metadata[68..76].copy_from_slice(&u64::MAX.to_be_bytes());
            send_encrypted_packet(&mut connection.session, &fallback, &metadata).unwrap();
            let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let acceptance = stream.receive_packet(Duration::from_secs(3)).unwrap();
            stream.send_from_reader(
                &mut std::io::Cursor::new(&payload), payload.len(), &acceptance,
                Duration::from_secs(3), |_, _| true,
            ).unwrap();
        });
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &open).unwrap();
        let worker_peer = peer_id.clone();
        let worker_alive = route_alive.clone();
        let worker_stop = stop.clone();
        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            handler.run(ClientChannel {
                socket: &mut connection.session,
                transport_key: &connection.transport_key,
                fallback_key: Some(&fallback),
                peer_id: &worker_peer,
                peer_ip: "127.0.0.1".parse().unwrap(),
                service_name: "com.milink.service:DistributedFileServer",
                channel_id: connection.server_channel_id,
                log_side: "测试",
                stop: &worker_stop,
                route_alive: &worker_alive,
            });
            done.send(()).unwrap();
        });
        sender.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if host.remote_file.list_directory(&peer_id, "/sdcard/Fixture").is_ok_and(|items| {
                items.iter().any(|item| item.name == "file.txt" && item.size == 17)
            }) { break; }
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
            MiShareFileSendRequest, MiShareFileSendRequestResponse, MiShareFileInfo, MiShareFileSendProtocol,
            MISHARE_TAG_FILE_SEND_REQUEST, MISHARE_TAG_FILE_SEND_RESPONSE,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let host = PluginHost::new("fixture-host");
        let sessions = host.begin_session_generation();
        let stop = interconnect_core::driver_api::StopToken::default();
        let root = std::env::temp_dir().join(format!("mishare-registry-fixture-{}", uuid::Uuid::new_v4()));
        let registered = Arc::new(crate::services::file_transfer::FileTransferEngine::new(root.join("inbound"), &root));
        crate::services::file_transfer::channel_adapter::register(&host.registry, registered.clone()).unwrap();
        // 旧 fallback 引擎装有同意处理器；本测试必须经 Registry 选择未装处理器的真实业务实例。
        let fallback = Arc::new(crate::services::file_transfer::FileTransferEngine::new(root.join("fallback"), &root));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let calls = fallback_calls.clone();
        fallback.install_confirmation_handler(Arc::new(move |request| {
            calls.fetch_add(1, Ordering::Relaxed);
            if let Some(reply) = request.reply { reply.decide(true); }
        }));
        let dispatch: Arc<dyn SocketBusinessDispatch> = Arc::new(GenerationDispatch { host: host.clone(), sessions: sessions.clone() });
        let worker = crate::services::channel_socket::build_socket_worker(fallback, Arc::new(()), dispatch, stop.clone());
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data_for_service(
            &client.connection_private_data_for_app("com.miui.mishare.connectivity"), true,
        ).unwrap();
        let open = server.open_response().unwrap();
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"), "fixture-certificate", Some("127.0.0.1:12345".parse().unwrap()),
        ).unwrap();
        let _registered_peer = sessions.register(&peer).unwrap();
        server.start_socket_worker_for(worker, Some(ChannelBusinessContext {
            peer,
            service_name: "pcmanager:miLyraShareTransfer".into(),
            authenticated_account: "fixture-account".into(),
            stop: stop.clone(),
            medium: interconnect_core::sdk::MediumKind::Wlan,
        })).unwrap();
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &open).unwrap();
        let request = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            version: 1,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: "fixture-sender".into(),
                job_id: "fixture-job".into(),
                file_info: vec![MiShareFileInfo {
                    name: "fixture.bin".into(), size: 5, id: "fixture-item".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }.encode_to_vec(),
        };
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        stream.send_control_packet(&wrap_packet_bytes(&request.encode_to_vec()).unwrap()).unwrap();
        let response = loop {
            let packet = stream.receive_packet(Duration::from_secs(3)).unwrap();
            let Ok(payload) = unwrap_packet_bytes(&packet) else { continue; };
            let Ok(reply) = MiShareFileSendProtocol::decode(payload) else { continue; };
            if reply.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                break MiShareFileSendRequestResponse::decode(reply.body.as_slice()).unwrap();
            }
        };
        assert_eq!(response.reject_reason, 1);
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 0);
        // 迟到的数据流元数据不能重开拒绝的接收闸门。
        stream.send_control_packet(&wrap_packet_file_metadata_with_tag(
            5, "application/octet-stream", "fixture.bin", "fixture-item",
        ).unwrap()).unwrap();
        let rejection = wrap_file_stream_state(0, 4, 0xffff);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.checked_duration_since(std::time::Instant::now()).expect("互传流拒绝超时");
            if stream.receive_packet(remaining).unwrap() == rejection { break; }
        }
        assert!(registered.get_progress("inbound-fixture-job").is_none());
        assert!(std::fs::read_dir(root.join("inbound")).unwrap().next().is_none());
        stop.request_stop();
        drop(server);
        let _ = std::fs::remove_dir_all(root);
    }
}
