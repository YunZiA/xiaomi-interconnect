//! 应用业务 Socket-Proxy 适配器：按已协商服务名选择互传流或通用 RPC。

use crate::continuity::channel_rpc::*;
use crate::continuity::netbus::service::{supported_logical_service, SupportedLogicalService};
use crate::continuity::netbus::session_registry::PluginRouteGuard;
use crate::services::file_transfer::FileTransferEngine;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) type ChannelSocketWorker = Arc<dyn Fn(P2pSocket) -> anyhow::Result<()> + Send + Sync>;

/// 剪贴板历史由已注册的 Stream 处理器持有，兼容入口只接收明确协商的服务。
pub(crate) fn build_socket_worker(
    transfer: Arc<FileTransferEngine>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
    stop: interconnect_core::driver_api::StopToken,
) -> ChannelSocketWorker {
    Arc::new(move |socket| {
        stop.check()?;
        let peer_ip = socket.connection.session.peer_addr()?.ip().to_string();
        let peer = socket
            .peer
            .as_ref()
            .map(|peer| peer.short_id.to_string())
            .unwrap_or_else(|| peer_ip.clone());
        dispatch.observe_endpoint(&peer, &peer_ip);
        if socket.peer.is_some() && dispatch.is_registered_stream(&socket.service_name) {
            return dispatch.serve_registered_stream(socket, &stop);
        }
        let service = supported_logical_service(&socket.service_name);
        if matches!(
            service,
            Some(SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare)
        ) {
            // 未携带完整身份或已知旧裸服务名的兼容入口仍须人工确认，不能走自动接收。
            return super::file_transfer::channel_socket::serve_mishare_socket(
                socket,
                transfer.clone(),
                stop.clone(),
            );
        }
        anyhow::ensure!(socket.peer.is_some(), "数据通道缺少已认证逻辑业务身份");
        anyhow::ensure!(
            matches!(
                service,
                Some(SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase)
            ),
            "未协商可用的 RPC 服务"
        );
        let mut handler = ServiceSocketHandler::new(peer, socket.service_name, dispatch.clone());
        handler.rpc = dispatch.open_registered_rpc(
            &handler.service,
            &handler.peer,
            socket.peer.as_ref(),
            socket.connection.server_channel_id,
            interconnect_core::sdk::ChannelDirection::Inbound,
            handler.sender.as_ref().map(PluginRouteGuard::sender),
        )?;
        interconnect_core::sdk::protocol::channel_rpc::serve_rpc_socket_while(
            socket.connection,
            handler,
            || {
                !stop.is_stopped()
                    && socket
                        .route_alive
                        .load(std::sync::atomic::Ordering::Acquire)
            },
        )
    })
}

struct ServiceSocketHandler {
    peer: String,
    service: String,
    dispatch: Arc<dyn SocketBusinessDispatch>,
    sender: Option<PluginRouteGuard>,
    rpc: Option<interconnect_core::sdk::RpcChannel>,
    mirror: bool,
    last_heartbeat: Instant,
}

impl ServiceSocketHandler {
    fn new(peer: String, service: String, dispatch: Arc<dyn SocketBusinessDispatch>) -> Self {
        let mirror = matches!(service.rsplit(':').next(), Some("cast" | "car-cast"));
        let sender = dispatch.register_route_sender(&peer, &service);
        Self {
            peer,
            service,
            dispatch,
            sender,
            rpc: None,
            mirror,
            last_heartbeat: Instant::now(),
        }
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
        if !self.dispatch.service_enabled(&self.service) {
            return None;
        }
        let mut outbound = Vec::new();
        if self.mirror && self.last_heartbeat.elapsed() >= Duration::from_secs(2) {
            self.last_heartbeat = Instant::now();
            outbound.push(super::mirror::protocol::MirrorCastMessage::Heartbeat.encode());
        }
        let mut deliveries = Vec::new();
        if let Some(sender) = &self.sender {
            if !sender.mark_established() {
                return None;
            }
            self.dispatch.flush_route(&self.peer, &self.service);
            deliveries = sender.claim_pending();
        }
        // 保留投屏反控 2ms 的轮询频率，其他业务按 50ms 等待。
        Some(SocketPoll {
            outbound,
            deliveries,
            receive_timeout: Duration::from_millis(if self.mirror { 2 } else { 50 }),
        })
    }

    fn handle_request(&mut self, request: &[u8]) -> anyhow::Result<Vec<ChannelResponse>> {
        if let Some(rpc) = &self.rpc {
            return Ok(rpc
                .on_message(request)?
                .into_iter()
                .map(ChannelResponse::Bytes)
                .collect());
        }
        Ok(self
            .dispatch
            .dispatch(&self.service, &self.peer, request)
            .into_iter()
            .map(ChannelResponse::Bytes)
            .collect())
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
        let mut handler =
            ServiceSocketHandler::new("fixture-peer".into(), "cast".into(), own.clone());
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
