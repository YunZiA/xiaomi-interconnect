//! 远程文件控制 RPC 与数据通道工作线程，消费通道注册表交付的已认证连接。

use super::RemoteFileService;
use crate::continuity::channel_rpc::{
    encode_encrypted_fragments, receive_encrypted_business_packet_with_fallback,
    unwrap_packet_bytes, wrap_packet_bytes,
    SocketBusinessDispatch, CHANNEL_FRAGMENT_PLAINTEXT_LEN,
};
use crate::continuity::netbus::peer::canonical_peer_key;
use crate::continuity::session::client_handlers::{
    ClientChannel, ClientChannelHandler, ClientChannelHandlers,
};
use super::orchestrator::{
    is_distributed_file_control_service, is_distributed_file_data_service,
    is_distributed_file_service,
};
use crate::continuity::wire::kcp::XiaomiKcpSession;
use std::{
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, RpcWorkerPoll,
    ServiceRegistry, ServiceSpec, TrustPolicy, WlanChannelProfile,
};

const DATA_CHANNEL_READY_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);
const ACTIVE_CHANNEL_LIFETIME: Duration = Duration::from_secs(600);

pub(super) fn wlan_profile() -> WlanChannelProfile {
    WlanChannelProfile {
        platform_type: 2,
        allowed_wire_trust_levels: vec![0x10, 0x28],
        compatible_socket_response: true,
        allow_unwrapped_rpc: true,
        ..Default::default()
    }
}

/// 原生控制通道的业务启动逻辑由单条 RPC worker 独占；旧迁移入口仍使用原轮询器。
struct NativeRemoteFileControl(Arc<RemoteFileService>);

impl RpcChannelHandler for NativeRemoteFileControl {
    fn worker_poll(&self, ctx: &ChannelContext) -> Option<RpcWorkerPoll> {
        let service = self.0.clone();
        let peer = ctx.peer.short_id.to_string();
        service.register_peer(&peer, "", "");
        let mut started = None;
        let mut generate_db_sent = false;
        Some(Box::new(move || {
            let now = Instant::now();
            let Some(start) = started else {
                started = Some(now);
                return Ok(service.build_initial_control_rpcs());
            };
            if now.duration_since(start) >= ACTIVE_CHANNEL_LIFETIME {
                return Err(anyhow::anyhow!("远程文件控制通道达到运行时限"));
            }
            if !generate_db_sent && (service.is_data_channel_ready(&peer)
                || now.duration_since(start) >= DATA_CHANNEL_READY_FALLBACK_TIMEOUT)
            {
                generate_db_sent = true;
                return Ok(vec![service.build_generate_db_rpc()]);
            }
            Ok(Vec::new())
        }))
    }

    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        use crate::services::rpc_adapters::RpcPayload;
        let peer = ctx.peer.short_id.to_string();
        Ok(self.0.handle_rpc_payload(&peer, payload))
    }
}

pub(crate) fn register_native(registry: &ServiceRegistry, service: Arc<RemoteFileService>) -> anyhow::Result<()> {
    use crate::services::InterconnectService;
    let name = super::DISTRIBUTED_FILE_FULL_SERVICE_NAME;
    registry.register_rpc(
        ServiceSpec {
            canonical_name: name.into(),
            aliases: vec![super::DISTRIBUTED_FILE_SERVICE_NAME.into()],
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::WlanOnly,
                idle_timeout: ACTIVE_CHANNEL_LIFETIME,
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(NativeRemoteFileControl(service)),
    )?;
    registry.set_wlan_profile(name, wlan_profile())
}

struct RemoteFileChannel {
    service: Arc<RemoteFileService>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
    data_channel: bool,
}

impl ClientChannelHandler for RemoteFileChannel {
    fn priority(&self) -> u8 {
        if self.data_channel {
            40
        } else {
            30
        }
    }
    fn accepts(&self, service: &str, _payload: &[u8], generic_sender: bool) -> bool {
        if self.data_channel {
            !generic_sender && is_distributed_file_data_service(service)
        } else {
            is_distributed_file_control_service(service)
        }
    }

    fn run(&self, channel: ClientChannel<'_>) {
        if self.data_channel {
            if let Err(error) = self.dispatch.serve_registered_client_stream(channel) {
                tracing::debug!(%error, "远程文件数据流退出");
            }
        } else {
            run_distributed_file_rpc_channel(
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
    }

    fn report_open_error(&self, service: &str, peer: &str, detail: &str) {
        if !self.data_channel && is_distributed_file_service(service) {
            self.service.record_channel_error(peer, detail.to_string());
        }
    }
}

pub(crate) fn register(
    handlers: &mut ClientChannelHandlers,
    service: Arc<RemoteFileService>,
    dispatch: Arc<dyn SocketBusinessDispatch>,
) {
    handlers.register(RemoteFileChannel {
        service: service.clone(),
        dispatch: dispatch.clone(),
        data_channel: false,
    });
    handlers.register(RemoteFileChannel {
        service,
        dispatch,
        data_channel: true,
    });
}

fn send_encrypted_rpc_payload(
    sock: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    payload: &[u8],
) -> anyhow::Result<()> {
    let wrapped = wrap_packet_bytes(payload)?;
    let frags =
        encode_encrypted_fragments(&wrapped, transport_key, CHANNEL_FRAGMENT_PLAINTEXT_LEN)?;
    for frag in frags {
        sock.send_message(&frag)?;
    }
    Ok(())
}

fn summarize_json_rpc_payload(payload: &[u8]) -> (&'static str, String) {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return ("raw", format!("non_json_bytes={}", payload.len()));
    };
    if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
        return ("callback", method.to_string());
    }
    if val.get("error").is_some() {
        let code = val
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(|c| c.as_i64())
            .unwrap_or(-1);
        return ("error", format!("code={code}"));
    }
    if val.get("result").is_some() {
        let id = val.get("id").and_then(|v| v.as_i64()).unwrap_or(-1);
        return ("result", format!("id={id}"));
    }
    ("json", format!("bytes={}", payload.len()))
}

/// 运行 `com.milink.service:DistributedFile` JSON-RPC 控制通道 KCP 收发循环。
fn run_distributed_file_rpc_channel(
    context: &RemoteFileChannel,
    sock: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    user_secret_key: Option<&[u8; 32]>,
    dev_id: &str,
    peer_ip: IpAddr,
    svc_name: &str,
    channel_id: u32,
) {
    let canonical_id = canonical_peer_key(dev_id);
    if canonical_id.is_empty() {
        return;
    }
    tracing::info!(
        dev_id = %canonical_id,
        %peer_ip,
        svc = %svc_name,
        "DistributedFile 控制通道 KCP 已建立"
    );

    context
        .service
        .register_peer(&canonical_id, "", &peer_ip.to_string());
    let route_sender = context
        .dispatch
        .register_route_sender(&canonical_id, svc_name);
    let rpc = match context.dispatch.open_registered_rpc(
        svc_name, &canonical_id, None, channel_id,
        interconnect_core::sdk::ChannelDirection::Outbound,
        route_sender.as_ref().map(crate::continuity::netbus::session_registry::PluginRouteGuard::sender),
    ) {
        Ok(Some(rpc)) => rpc,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(%error, "远程文件控制通道未通过注册表准入");
            return;
        }
    };

    {
        for boot_pkt in context.service.build_initial_control_rpcs() {
            if let Err(err) = send_encrypted_rpc_payload(sock, transport_key, &boot_pkt) {
                tracing::warn!(
                    dev_id = %canonical_id,
                    ?err,
                    "发送 DistributedFile 初始控制 RPC 失败"
                );
                context.service.record_channel_error(
                    &canonical_id,
                    format!("发送远程文件握手 RPC 失败：{err}"),
                );
                return;
            }
        }
        let _ = sock.wait_send_drained(Duration::from_secs(2));
    }

    let start_time = Instant::now();
    let mut generate_db_sent = false;
    while start_time.elapsed() < ACTIVE_CHANNEL_LIFETIME {
        if !rpc.is_open() || route_sender
            .as_ref()
            .is_some_and(|sender| !sender.is_current())
        {
            break;
        }
        {
            if !generate_db_sent {
                let data_ready = context.service.is_data_channel_ready(&canonical_id);
                if data_ready || start_time.elapsed() >= DATA_CHANNEL_READY_FALLBACK_TIMEOUT {
                    if !data_ready {
                        tracing::warn!(
                            dev_id = %canonical_id,
                            "DistributedFileServer 数据通道 3 秒内未就绪，兜底发送 generateDb"
                        );
                    }
                    let gen_pkt = context.service.build_generate_db_rpc();
                    if let Err(err) = send_encrypted_rpc_payload(sock, transport_key, &gen_pkt) {
                        tracing::warn!(dev_id = %canonical_id, ?err, "发送 generateDb 失败");
                    } else {
                        let _ = sock.wait_send_drained(Duration::from_millis(200));
                    }
                    generate_db_sent = true;
                }
            }

            context.dispatch.flush_route(&canonical_id, svc_name);
            let pending = route_sender
                .as_ref()
                .map_or_else(Vec::new, |route| route.take_pending());
            if !pending.is_empty() {
                for out_rpc in pending {
                    if let Err(err) = send_encrypted_rpc_payload(sock, transport_key, &out_rpc) {
                        tracing::warn!(dev_id = %canonical_id, ?err, "发送出站 DistributedFile RPC 失败");
                        return;
                    }
                }
                let _ = sock.wait_send_drained(Duration::from_millis(50));
            }
        }

        if let Ok(pkt) = receive_encrypted_business_packet_with_fallback(
            sock,
            transport_key,
            user_secret_key,
            Duration::from_millis(120),
        ) {
            let inner = unwrap_packet_bytes(&pkt).unwrap_or(&pkt);
            let (kind, detail) = summarize_json_rpc_payload(inner);
            tracing::info!(
                dev_id = %canonical_id,
                kind,
                %detail,
                "收到 DistributedFile RPC 报文"
            );
            let Ok(replies) = rpc.on_message(inner) else { break; };
            for reply in replies {
                if let Err(err) = send_encrypted_rpc_payload(sock, transport_key, &reply) {
                    tracing::warn!(dev_id = %canonical_id, ?err, "回发 DistributedFile ACK 失败");
                    return;
                }
            }
            let _ = sock.wait_send_drained(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use interconnect_core::sdk::{
        AuthenticatedTrust, ChannelDirection, MediumKind, protocol::{
            peer::PeerIdentity, session_registry::PluginRoutes,
        },
    };

    #[test]
    fn native_control_sends_initial_rpcs_then_generate_db_after_data_ready() {
        let root = std::env::temp_dir().join(format!("remote-control-fixture-{}", uuid::Uuid::new_v4()));
        let remote = Arc::new(RemoteFileService::new("fixture-local", &root));
        let handler = NativeRemoteFileControl(remote.clone());
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-certificate", None).unwrap();
        let routes = PluginRoutes::default();
        let route = routes.register(&peer.short_id.to_string(), super::super::DISTRIBUTED_FILE_FULL_SERVICE_NAME);
        let context = ChannelContext {
            peer: peer.clone(), service_name: super::super::DISTRIBUTED_FILE_FULL_SERVICE_NAME.into(),
            channel_id: 1, direction: ChannelDirection::Outbound, medium: MediumKind::Wlan,
            trust: AuthenticatedTrust::SameAccount, sender: route.sender(),
        };
        let mut poll = handler.worker_poll(&context).unwrap();
        let methods = |packets: Vec<Vec<u8>>| -> Vec<String> {
            packets.into_iter().map(|packet| {
                let value: serde_json::Value = serde_json::from_slice(&packet).unwrap();
                value["method"].as_str().unwrap().to_owned()
            }).collect()
        };
        let initial = methods(poll().unwrap());
        assert_eq!(initial.len(), 2);
        assert!(initial[0].contains("getPathInfo"));
        assert!(initial[1].contains("init"));
        assert!(poll().unwrap().is_empty());
        remote.mark_data_channel_ready(&peer.short_id.to_string());
        let database = methods(poll().unwrap());
        assert_eq!(database.len(), 1);
        assert!(database[0].contains("generateDb"));
        assert!(poll().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}

