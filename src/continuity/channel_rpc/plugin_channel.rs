//! 已协商完成的通用业务 RPC 通道，只处理所属服务的消息与出站邮箱。

use super::*;
use crate::continuity::netbus::session_registry::PluginRouteGuard;

/// 投屏停止前最后排空邮箱并等待 KCP 确认，避免终止命令滞留在应用或传输队列。
pub(crate) fn finish_plugin_channel(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    sender: Option<&PluginRouteGuard>,
) -> anyhow::Result<()> {
    if let Some(sender) = sender {
        for packet in sender.take_pending() {
            send_encrypted_packet(session, transport_key, &wrap_packet_bytes(&packet)?)?;
        }
    }
    session.wait_send_drained(Duration::from_secs(1))
}

pub(crate) fn run_plugin_channel(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    fallback_key: Option<&[u8; 32]>,
    peer: &str,
    service: &str,
    channel_id: u32,
    sender: PluginRouteGuard,
    dispatch: &dyn SocketBusinessDispatch,
) -> anyhow::Result<()> {
    let rpc = dispatch.open_registered_rpc(
        service,
        peer,
        None,
        channel_id,
        interconnect_core::sdk::ChannelDirection::Outbound,
        Some(sender.sender()),
    )?;
    let timeout = rpc.as_ref().map_or(BUSINESS_PACKET_TIMEOUT, |rpc| rpc.idle_timeout());
    interconnect_core::sdk::protocol::channel_rpc::run_rpc_channel(
        session, transport_key, fallback_key, &sender, timeout,
        || dispatch.service_enabled(service) && rpc.as_ref().is_none_or(|rpc| rpc.is_open()),
        |payload| match &rpc {
            Some(rpc) => rpc.on_message(payload),
            None => Ok(dispatch.dispatch(service, peer, payload)),
        },
    )
}
