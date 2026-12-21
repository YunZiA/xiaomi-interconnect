//! 投屏数据通道的业务控制、心跳及生命周期。不参与物理会话认证或端口协商。

use super::{protocol::MirrorCastChannelService, session::CastSession};
use crate::continuity::channel_rpc::SocketBusinessDispatch;
use crate::continuity::session::client_handlers::{
    ClientChannel, ClientChannelHandler, ClientChannelHandlers,
};
use crate::continuity::wire::kcp::XiaomiKcpSession;
use interconnect_core::sdk::{ChannelContext, ChannelProfile, ChannelDirection, CloseReason,
    MediumPolicy, RpcChannelHandler, RpcWorkerPoll, ServiceRegistry, ServiceSpec, TrustPolicy};
use std::{net::IpAddr, sync::Arc, time::{Duration, Instant}};

struct NativeMirrorChannel {
    cast: Arc<CastSession>,
    service: Arc<MirrorCastChannelService>,
}

impl RpcChannelHandler for NativeMirrorChannel {
    fn worker_poll(&self, ctx: &ChannelContext) -> Option<RpcWorkerPoll> {
        let peer = ctx.peer.short_id.to_string();
        if let Some(endpoint) = ctx.peer.endpoint {
            self.service.set_peer_ip(&peer, endpoint.ip().to_string());
        }
        if ctx.direction == ChannelDirection::Outbound {
            self.cast.prepare_for_device(&peer);
        }
        let cast = self.cast.clone();
        let service = self.service.clone();
        let sender = ctx.sender.clone();
        let outbound = ctx.direction == ChannelDirection::Outbound;
        let mut started = None;
        let mut last_heartbeat = Instant::now();
        let mut saw_streaming = false;
        let mut closing = false;
        Some(Box::new(move || {
            use super::{protocol::{MirrorCastMessage, ProtoTrust}, session::CastSessionState};
            let now = Instant::now();
            let Some(start) = started else {
                started = Some(now);
                return Ok(if outbound {
                    vec![MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode()]
                } else { Vec::new() });
            };
            if closing {
                sender.close();
                return Ok(Vec::new());
            }
            let state = cast.current_state_for(&peer);
            saw_streaming |= matches!(state, CastSessionState::Streaming);
            if now.duration_since(start) >= Duration::from_secs(3600)
                || (outbound && !saw_streaming && now.duration_since(start) >= Duration::from_secs(25))
                || cast.is_stop_requested_for(&peer)
                || (saw_streaming && matches!(state, CastSessionState::Terminated | CastSessionState::Idle))
            {
                // 先由唯一 RPC worker 发送剩余业务命令，下一轮才撤销本次租约。
                closing = true;
                return Ok(service.drain_outbound_for(&peer));
            }
            if now.duration_since(last_heartbeat) >= Duration::from_secs(2) {
                last_heartbeat = now;
                return Ok(vec![MirrorCastMessage::Heartbeat.encode()]);
            }
            Ok(Vec::new())
        }))
    }

    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        use crate::services::rpc_adapters::RpcPayload;
        Ok(self.service.handle_rpc_payload(&ctx.peer.short_id.to_string(), payload))
    }

    fn on_close(&self, ctx: &ChannelContext, _reason: CloseReason) {
        self.service.clear_subroute_opening(&ctx.peer.short_id.to_string());
    }
}

pub(crate) fn register_native(registry: &ServiceRegistry, cast: Arc<CastSession>, service: Arc<MirrorCastChannelService>) -> anyhow::Result<()> {
    use crate::services::InterconnectService;
    registry.register_rpc(
        ServiceSpec {
            canonical_name: "com.xiaomi.mirror:cast".into(),
            aliases: vec!["cast".into(), "car-cast".into()],
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(3600),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(NativeMirrorChannel { cast, service }),
    )
}

struct MirrorChannel {
    cast: Arc<CastSession>,
    service: Arc<MirrorCastChannelService>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
}

impl ClientChannelHandler for MirrorChannel {
    fn priority(&self) -> u8 {
        20
    }

    fn accepts(&self, service_name: &str, _payload: &[u8], _generic_sender: bool) -> bool {
        service_name.ends_with(":cast") || service_name.ends_with(":car-cast")
    }

    fn run(&self, channel: ClientChannel<'_>) {
        run_mirror_cast_subroute(
            self,
            channel.socket,
            channel.transport_key,
            channel.fallback_key,
            channel.peer_id,
            channel.peer_ip,
            channel.service_name,
            channel.channel_id,
        );
    }

    fn keeps_link_alive(&self) -> bool {
        self.cast.is_active() || !self.service.sessions_snapshot().is_empty()
    }

    fn route_opening(&self, service: &str, peers: &[String]) {
        if matches!(service.rsplit(':').next(), Some("cast" | "car-cast")) {
            for peer in peers { self.service.mark_subroute_opening(peer); }
        }
    }

    fn route_open_failed(&self, service: &str, peers: &[String]) {
        if matches!(service.rsplit(':').next(), Some("cast" | "car-cast")) {
            for peer in peers { self.service.clear_subroute_opening(peer); }
        }
    }

    fn route_disconnected(&self, service: &str, peer: &str) {
        if matches!(service.rsplit(':').next(), Some("cast" | "car-cast")) {
            self.service.clear_session_for(peer);
        }
    }
}

pub(crate) fn register(
    handlers: &mut ClientChannelHandlers,
    cast: Arc<CastSession>,
    service: Arc<MirrorCastChannelService>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
) {
    handlers.register(MirrorChannel {
        cast,
        service,
        dispatch,
    });
}

fn run_mirror_cast_subroute(
    context: &MirrorChannel,
    sock: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    user_secret_key: Option<&[u8; 32]>,
    dev_id: &str,
    peer_ip: IpAddr,
    svc_name: &str,
    channel_id: u32,
) {
    let route_sender = context.dispatch.register_route_sender(dev_id, svc_name);
    let rpc = match context.dispatch.open_registered_rpc(
        svc_name, dev_id, None, channel_id,
        interconnect_core::sdk::ChannelDirection::Outbound,
        route_sender.as_ref().map(crate::continuity::netbus::session_registry::PluginRouteGuard::sender),
    ) {
        Ok(Some(rpc)) => rpc,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(%error, "投屏信令通道未通过注册表准入");
            return;
        }
    };
    {
        context.cast.prepare_for_device(dev_id);
        context.service.set_peer_ip(dev_id, peer_ip.to_string());
    }
    let trust_msg = super::protocol::MirrorCastMessage::Trust(
        super::protocol::ProtoTrust::query_phone_auth_status(),
    )
    .encode();
    if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&trust_msg) {
        if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
            &w,
            transport_key,
            crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        ) {
            for frag in frags {
                let _ = sock.send_message(&frag);
            }
        }
    }
    let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
    let channel_cipher = crate::continuity::channel_rpc::new_channel_cipher(transport_key);
    let fallback_cipher = user_secret_key.map(crate::continuity::channel_rpc::new_channel_cipher);
    const MIRROR_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);
    let start_time = std::time::Instant::now();
    let mut last_hb = std::time::Instant::now();
    let mut saw_cast_streaming = false;
    while start_time.elapsed() < std::time::Duration::from_secs(3600) {
        if !rpc.is_open() || route_sender
            .as_ref()
            .is_some_and(|sender| !sender.is_current())
        {
            break;
        }
        if !saw_cast_streaming && start_time.elapsed() >= MIRROR_STARTUP_TIMEOUT {
            tracing::warn!(
                %dev_id,
                "com.xiaomi.mirror:cast data channel timed out before streaming started"
            );
            {
                context.dispatch.flush_route(dev_id, svc_name);
            }
            let _ = crate::continuity::channel_rpc::finish_plugin_channel(
                sock,
                transport_key,
                route_sender.as_ref(),
            );
            break;
        }
        if last_hb.elapsed() >= std::time::Duration::from_secs(2) {
            last_hb = std::time::Instant::now();
            let hb = super::protocol::MirrorCastMessage::Heartbeat.encode();
            if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&hb) {
                if let Ok(frags) =
                    crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                        &w,
                        &channel_cipher,
                        crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                    )
                {
                    for frag in frags {
                        let _ = sock.send_message(&frag);
                    }
                }
            }
        }
        {
            context.dispatch.flush_route(dev_id, svc_name);
            let outbound_pkts = route_sender
                .as_ref()
                .map_or_else(Vec::new, |route| route.take_pending());
            if !outbound_pkts.is_empty() {
                for out_pkt in outbound_pkts {
                    if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&out_pkt) {
                        if let Ok(frags) =
                            crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                &w,
                                &channel_cipher,
                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                            )
                        {
                            for frag in frags {
                                let _ = sock.send_message(&frag);
                            }
                        }
                    }
                }
                if sock.pending_send_segments()
                    > crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK
                {
                    let _ = sock.wait_send_below(
                        crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK,
                        std::time::Duration::from_millis(10),
                    );
                }
            }
        }
        if let Ok(pkt) =
            crate::continuity::channel_rpc::receive_encrypted_business_packet_with_cipher(
                sock,
                &channel_cipher,
                fallback_cipher.as_ref(),
                std::time::Duration::from_millis(2),
            )
        {
            let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt).unwrap_or(&pkt);
            let Ok(replies) = rpc.on_message(inner) else { break; };
            for reply in replies {
                if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&reply) {
                    if let Ok(frags) =
                        crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                            &w,
                            &channel_cipher,
                            crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                        )
                    {
                        for frag in frags {
                            let _ = sock.send_message(&frag);
                        }
                    }
                }
            }
        }
        {
            let st = context.cast.current_state_for(dev_id);
            if matches!(st, super::session::CastSessionState::Streaming) {
                saw_cast_streaming = true;
            }
            if context.cast.is_stop_requested_for(dev_id)
                || (saw_cast_streaming
                    && matches!(
                        st,
                        super::session::CastSessionState::Terminated
                            | super::session::CastSessionState::Idle
                    ))
            {
                context.dispatch.flush_route(dev_id, svc_name);
                let _ = crate::continuity::channel_rpc::finish_plugin_channel(
                    sock,
                    transport_key,
                    route_sender.as_ref(),
                );
                break;
            }
        }
    }
    {
        context.service.clear_subroute_opening(dev_id);
    }
}
