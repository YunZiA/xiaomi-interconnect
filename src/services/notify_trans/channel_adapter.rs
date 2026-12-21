//! 通知流转专用 JSON-RPC 密钥协商与订阅；由会话注册表按已协商的业务通道调度。

use super::NotifyTransService;
use crate::continuity::channel_rpc::SocketBusinessDispatch;
use crate::continuity::session::client_handlers::{
    ClientChannel, ClientChannelHandler, ClientChannelHandlers,
};
use crate::continuity::wire::kcp::XiaomiKcpSession;
use std::sync::Arc;

struct NotificationChannel {
    service: Arc<NotifyTransService>,
    local_device_id: Arc<dyn Fn() -> String + Send + Sync>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
}

impl NotificationChannel {
    fn local_device_id(&self, peer_id: &str) -> String {
        let value = (self.local_device_id)();
        if value.is_empty() {
            peer_id.to_string()
        } else {
            value
        }
    }
}

impl ClientChannelHandler for NotificationChannel {
    fn priority(&self) -> u8 {
        10
    }

    fn accepts(&self, service_name: &str, payload: &[u8], _generic_sender: bool) -> bool {
        // 仅在已协商通知业务的路由上识别 JSON-RPC，不能把其他服务的 JSON 载荷归入通知。
        matches!(
            service_name.rsplit(':').next(),
            Some("NotificationTrans" | "notifi_trans")
        ) && payload.starts_with(b"{\"jsonrpc\"")
    }

    fn initial_payload(&self, peer_id: &str, payload: Vec<u8>) -> Vec<u8> {
        if self.service.has_encryption_key(peer_id) {
            payload
        } else {
            NotifyTransService::build_jsonrpc_exchange_key(&self.local_device_id(peer_id))
        }
    }

    fn run(&self, channel: ClientChannel<'_>) {
        let Some(sender) = self
            .dispatch
            .register_route_sender(channel.peer_id, channel.service_name)
        else {
            return;
        };
        let Ok(Some(rpc)) = self.dispatch.open_registered_rpc(
            channel.service_name,
            channel.peer_id,
            None,
            channel.channel_id,
            interconnect_core::sdk::ChannelDirection::Outbound,
            Some(sender.sender()),
        ) else {
            return;
        };
        run_notify_trans_subroute(
            &rpc,
            channel.socket,
            channel.transport_key,
            channel.peer_id,
            channel.log_side,
        );
    }
}

pub(crate) fn register(
    handlers: &mut ClientChannelHandlers,
    service: Arc<NotifyTransService>,
    local_device_id: Arc<dyn Fn() -> String + Send + Sync>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
) {
    handlers.register(NotificationChannel {
        service,
        local_device_id,
        dispatch,
    });
}

fn run_notify_trans_subroute(
    rpc: &interconnect_core::sdk::RpcChannel,
    sock: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    dev_id: &str,
    log_side: &'static str,
) {
    for _ in 0..8 {
        if !rpc.is_open() {
            break;
        }
        let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet(
            sock,
            transport_key,
            std::time::Duration::from_secs(4),
        ) else {
            break;
        };
        let Ok(inner) = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt) else {
            continue;
        };
        tracing::debug!(%dev_id, bytes = inner.len(), "{log_side}收到通知流转 JSON-RPC 响应");
        let Ok(replies) = rpc.on_message(inner) else {
            break;
        };
        for (index, reply) in replies.iter().enumerate() {
            if !rpc.is_open() {
                return;
            }
            let sent =
                crate::continuity::channel_rpc::wrap_packet_bytes(reply).and_then(|packet| {
                    crate::continuity::channel_rpc::send_encrypted_packet(
                        sock,
                        transport_key,
                        &packet,
                    )
                });
            if sent.is_err() {
                return;
            }
            // ACK 先到达对端，再发业务订阅，沿用旧 JSON-RPC 的时序。
            if index == 0 {
                let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
            }
        }
        let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
        if super::rpc_handler::is_result(inner) {
            break;
        }
    }
}
