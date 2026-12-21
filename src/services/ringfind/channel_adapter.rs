//! 共享通道响铃响应适配器；仅在没有专用数据处理器和出站邮箱时消费一次性响应。

use crate::continuity::channel_rpc::{
    receive_encrypted_business_packet, unwrap_packet_bytes, SocketBusinessDispatch,
};
use crate::continuity::session::client_handlers::{
    ClientChannel, ClientChannelHandler, ClientChannelHandlers,
};
use std::{sync::Arc, time::Duration};

struct RingFindChannel(Arc<dyn SocketBusinessDispatch>);

impl ClientChannelHandler for RingFindChannel {
    fn priority(&self) -> u8 {
        100
    }

    fn accepts(&self, service_name: &str, payload: &[u8], generic_sender: bool) -> bool {
        // 只接管已协商的共享通道响铃命令，不把其他业务误交给响铃处理器。
        !generic_sender
            && service_name.rsplit(':').next() == Some("shared_channel")
            && crate::services::shared_channel::protocol::unwrap_caller_payload(payload)
                .is_some_and(|(caller, _)| {
                    caller == crate::services::shared_channel::protocol::CALLER_RINGFIND
                })
    }

    fn run(&self, channel: ClientChannel<'_>) {
        let Some(sender) = self
            .0
            .register_route_sender(channel.peer_id, channel.service_name)
        else {
            return;
        };
        let Ok(Some(rpc)) = self.0.open_registered_rpc(
            channel.service_name,
            channel.peer_id,
            None,
            channel.channel_id,
            interconnect_core::sdk::ChannelDirection::Outbound,
            Some(sender.sender()),
        ) else {
            return;
        };
        for timeout in [Duration::from_secs(5), Duration::from_millis(800)] {
            if !rpc.is_open() {
                break;
            }
            if let Ok(pkt) =
                receive_encrypted_business_packet(channel.socket, channel.transport_key, timeout)
            {
                if let Ok(inner) = unwrap_packet_bytes(&pkt) {
                    if decode_shared_channel_ringfind_response(inner).is_some() {
                        let _ = rpc.on_message(inner);
                    }
                }
            }
        }
    }
}

pub(crate) fn register(
    handlers: &mut ClientChannelHandlers,
    dispatch: Arc<dyn SocketBusinessDispatch>,
) {
    handlers.register(RingFindChannel(dispatch));
}

/// 解码共享通道 RingFind 响应；调用方 ID 不匹配或数据格式无效时返回 `None`。
fn decode_shared_channel_ringfind_response(payload: &[u8]) -> Option<(u8, i32)> {
    let (caller_id, body) =
        crate::services::shared_channel::protocol::unwrap_caller_payload(payload)?;
    if caller_id != crate::services::shared_channel::protocol::CALLER_RINGFIND_RESPONSE {
        return None;
    }
    let crate::services::ringfind::packet::RingFindPacket::Response { method, status } =
        crate::services::ringfind::packet::RingFindPacket::decode(body).ok()?
    else {
        return None;
    };
    Some((method, status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::ringfind::packet::{method, ring_state, RingFindPacket};
    use crate::services::ringfind::service::RingFindShareChannelImpl;

    #[test]
    fn kcp_ringfind_error_response_updates_peer_status() {
        let implementation = RingFindShareChannelImpl::default();
        implementation.record_peer_response(method::START_RING, ring_state::RINGING);
        assert!(implementation.is_ringing());

        let response = RingFindPacket::Response {
            method: method::START_RING,
            status: ring_state::NOT_SUPPORT,
        }
        .encode();
        let wrapped = crate::services::shared_channel::protocol::wrap_caller_payload(
            crate::services::shared_channel::protocol::CALLER_RINGFIND_RESPONSE,
            &response,
        );
        let (method, status) = decode_shared_channel_ringfind_response(&wrapped).expect("response");
        implementation.record_peer_response(method, status);

        assert_eq!(
            implementation.latest_peer_status(),
            Some((1, ring_state::NOT_SUPPORT))
        );
        assert!(!implementation.is_ringing());
    }
}
