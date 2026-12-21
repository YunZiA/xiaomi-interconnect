//! 应用业务 Socket-Proxy 适配器：按已协商服务名选择互传流或通用 RPC。

use crate::continuity::channel_rpc::*;
use crate::continuity::netbus::service::{supported_logical_service, SupportedLogicalService};
use crate::continuity::netbus::session_registry::PluginRouteGuard;
use crate::services::file_transfer::FileTransferEngine;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 工厂只捕获所属运行实例的剪贴板、互传和业务路由能力，不查询全局宿主。
pub(crate) fn build_socket_worker(
    transfer: Arc<FileTransferEngine>,
    history: Arc<dyn ClipboardSessionSink>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
    stop: interconnect_core::driver_api::StopToken,
) -> ChannelSocketWorker {
    Arc::new(move |job| {
        stop.check()?;
        let connection = job.accept(&stop)?;
        stop.check()?;
        let peer_ip = connection.session.peer_addr()?.ip().to_string();
        let peer = connection
            .business
            .as_ref()
            .map(|business| business.peer.short_id.to_string())
            .unwrap_or_else(|| peer_ip.clone());
        dispatch.observe_endpoint(&peer, &peer_ip);
        if connection.business.as_ref().is_some_and(|business| dispatch.is_registered_stream(&business.service_name)) {
            return dispatch.serve_registered_stream(connection, &stop);
        }
        if connection.is_mishare {
            // 未携带完整身份或已知旧裸服务名的兼容入口仍须人工确认，不能走自动接收。
            return super::file_transfer::channel_socket::serve_mishare_socket(
                connection,
                transfer.clone(),
                stop.clone(),
            );
        }
        anyhow::ensure!(connection.business.is_some(), "数据通道缺少已认证逻辑业务身份");
        anyhow::ensure!(
            connection.business.as_ref().is_none_or(|business| supported_logical_service(&business.service_name) != Some(SupportedLogicalService::UniversalClipboard)),
            "剪贴板数据通道未注册",
        );
        let known_service = connection.business.as_ref().and_then(|business| {
            matches!(
                supported_logical_service(&business.service_name),
                Some(SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase)
            )
            .then(|| business.service_name.clone())
        });
        let mut handler = ServiceSocketHandler::new(
            peer,
            peer_ip,
            known_service,
            history.clone(),
            dispatch.clone(),
        );
        if let Some(service) = handler.known_service.as_deref() {
            handler.rpc = dispatch.open_registered_rpc(
                service,
                &handler.peer,
                connection.business.as_ref().map(|business| &business.peer),
                connection.server_channel_id,
                interconnect_core::sdk::ChannelDirection::Inbound,
                handler.sender.as_ref().map(PluginRouteGuard::sender),
            )?;
        }
        serve_rpc_socket(connection, handler, &stop)
    })
}

struct ServiceSocketHandler {
    peer: String,
    peer_ip: String,
    known_service: Option<String>,
    history: Arc<dyn ClipboardSessionSink>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
    sender: Option<PluginRouteGuard>,
    rpc: Option<interconnect_core::sdk::RpcChannel>,
    mirror: bool,
    last_heartbeat: Instant,
}

impl ServiceSocketHandler {
    fn new(
        peer: String,
        peer_ip: String,
        known_service: Option<String>,
        history: Arc<dyn ClipboardSessionSink>,
        dispatch: Arc<dyn SocketBusinessDispatch>,
    ) -> Self {
        let mirror = known_service
            .as_ref()
            .is_some_and(|service| matches!(service.rsplit(':').next(), Some("cast" | "car-cast")));
        let sender = known_service
            .as_ref()
            .and_then(|service| dispatch.register_route_sender(&peer, service));
        Self {
            peer,
            peer_ip,
            known_service,
            history,
            dispatch,
            sender,
            rpc: None,
            mirror,
            last_heartbeat: Instant::now(),
        }
    }

    fn dispatch_service(&self, service: &str, request: &[u8]) -> Vec<ChannelResponse> {
        self.dispatch
            .dispatch(service, &self.peer, request)
            .into_iter()
            .map(ChannelResponse::Bytes)
            .collect()
    }
}

impl SocketRpcHandler for ServiceSocketHandler {
    fn poll(&mut self) -> Option<SocketPoll> {
        if self.rpc.as_ref().is_some_and(|rpc| !rpc.is_open()) {
            return None;
        }
        if self
            .sender
            .as_ref()
            .is_some_and(|sender| !sender.is_current())
        {
            return None;
        }
        let service = self
            .known_service
            .as_deref()
            .or(self.mirror.then_some("cast"));
        if service.is_some_and(|service| !self.dispatch.service_enabled(service)) {
            return None;
        }
        let mut outbound = Vec::new();
        if self.mirror && self.last_heartbeat.elapsed() >= Duration::from_secs(2) {
            self.last_heartbeat = Instant::now();
            outbound.push(super::mirror::protocol::MirrorCastMessage::Heartbeat.encode());
        }
        if let (Some(sender), Some(service)) = (&self.sender, service) {
            self.dispatch.flush_route(&self.peer, service);
            outbound.extend(sender.take_pending());
        }
        // 保留投屏反控 2ms 的轮询频率，其他业务按 50ms 等待。
        Some(SocketPoll {
            outbound,
            receive_timeout: Duration::from_millis(if self.mirror { 2 } else { 50 }),
        })
    }

    fn handle_request(&mut self, request: &[u8]) -> anyhow::Result<Vec<ChannelResponse>> {
        if let Some(rpc) = &self.rpc {
            return Ok(rpc.on_message(request)?.into_iter().map(ChannelResponse::Bytes).collect());
        }
        if let Some(service) = &self.known_service {
            return Ok(self.dispatch_service(service, request));
        }
        let clipboard_response = if self.dispatch.service_enabled("universalClipboard") {
            self.history.handle_channel_request(request)
        } else {
            Err(anyhow::anyhow!("剪贴板同步已禁用"))
        };
        match clipboard_response {
            Ok(response) => Ok(response.into_iter().collect()),
            Err(error) => {
                // 旧对端可能没有在认证路由上指明业务名。兼容试解码只在上层适配器执行，
                // 已协商业务始终直接分派，不通过启发式识别。
                let Some(service) = legacy_service_for_payload(request) else {
                    return Err(error);
                };
                if service == "cast" {
                    self.mirror = true;
                    self.dispatch.observe_endpoint(&self.peer, &self.peer_ip);
                    if self.sender.is_none() {
                        self.sender = self.dispatch.register_route_sender(&self.peer, service);
                    }
                }
                Ok(self.dispatch_service(service, request))
            }
        }
    }
}

fn legacy_service_for_payload(request: &[u8]) -> Option<&'static str> {
    if super::kv_sync::proto::Packet::decode(request).is_ok() {
        Some("DistDatabaseService")
    } else if super::notify_trans::MessageEntity::decode(request).is_ok() {
        Some("notifi_trans")
    } else if super::shared_channel::protocol::unwrap_caller_payload(request).is_some() {
        Some("shared_channel")
    } else if super::mirror::signaling::LyraTransMessage::decode(request).is_ok() {
        Some("miplayService")
    } else if super::mirror::protocol::MirrorCastMessage::decode(request).is_ok() {
        Some("cast")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, String, Vec<u8>)>>);
    impl SocketBusinessDispatch for Recorder {
        fn dispatch(&self, service: &str, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
            self.0
                .lock()
                .unwrap()
                .push((service.into(), peer.into(), payload.to_vec()));
            vec![b"reply".to_vec()]
        }
    }

    #[test]
    fn negotiated_service_dispatch_is_instance_scoped() {
        let own = Arc::new(Recorder::default());
        let other = Arc::new(Recorder::default());
        let mut handler = ServiceSocketHandler::new(
            "fixture-peer".into(),
            "192.0.2.1".into(),
            Some("cast".into()),
            Arc::new(()),
            own.clone(),
        );
        let responses = handler.handle_request(b"request").unwrap();
        assert!(matches!(&responses[..], [ChannelResponse::Bytes(bytes)] if bytes == b"reply"));
        assert_eq!(
            handler.poll().unwrap().receive_timeout,
            Duration::from_millis(2)
        );
        assert_eq!(own.0.lock().unwrap()[0].0, "cast");
        assert!(other.0.lock().unwrap().is_empty());
    }
}
