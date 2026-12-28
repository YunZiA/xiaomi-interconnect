//! 入站 WLAN 业务通道的数据面协商与代理桥接。
//!
//! 统一承接独立 Socket、`RequestOfCreateProxyChannel` 代理通道以及首包留空/业务 JSON 的
//! 延迟 `ChannelProtocol(2/5)` 协商；代理通道的业务分发由引擎工作线程经 `ServiceRegistry`
//! 统一驱动，不在物理 KCP 轮询线程同步调用业务 Handler。

use super::{
    complete_route, send_packet, AuthPhase, AuthenticatedWlan, NegotiatedRpc, Route, RouteStage,
    SocketJobKind,
};
use crate::{
    channel_rpc::ChannelRpcServer,
    service_contract::{ServiceChannelKind, ServiceRegistry},
    wire::{
        logical_channel::{encode_connected_payload, encode_connected_payload_v2},
        netbus_frame::{TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2},
    },
};
use anyhow::{bail, ensure, Context, Result};
use std::sync::{
    atomic::Ordering,
    mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
};

const PROXY_CHANNEL_QUEUE_CAPACITY: usize = 128;

/// 交由引擎 `interconnect-rpc` 工作线程消费的代理通道两端队列。
pub(crate) struct ProxyRpcEndpoint {
    pub(crate) server_channel_id: u32,
    pub(crate) inbound_rx: Receiver<Vec<u8>>,
    pub(crate) outbound_tx: SyncSender<Vec<u8>>,
}

/// 驻留在 `WlanRpcSession` 路由表中的活跃代理通道桥接状态。
pub(super) struct ActiveProxyRoute {
    pub(super) server: ChannelRpcServer,
    pub(super) payload_data_type: u8,
    pub(super) inbound_tx: SyncSender<Vec<u8>>,
    pub(super) outbound_rx: Receiver<Vec<u8>>,
}

/// 解析入站 `Request.private_data`：校验并构造可选 `ChannelRpcServer`（`None` 表示进入延迟协商）。
pub(super) fn parse_inbound_channel_server(
    private_data: &[u8],
    service: &str,
    registry: &ServiceRegistry,
) -> Result<Option<ChannelRpcServer>> {
    let allow_proxy = registry.channel_kind(service) == Some(ServiceChannelKind::Rpc);
    ChannelRpcServer::validate_optional_private_data(private_data, allow_proxy)?;
    let server = ChannelRpcServer::from_optional_private_data(private_data)?;
    if let Some(server) = server.as_ref() {
        ensure!(
            server.listener.is_some() || allow_proxy,
            "非 RPC 服务不支持代理数据通道"
        );
    }
    Ok(server)
}

/// 发送 `ResponseOfPeerPort` 或 `ResponseOfCreateProxyChannel` 并完成入站路由数据面交接。
pub(super) fn activate_inbound_server(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
    mut server: ChannelRpcServer,
    payload_data_type: u8,
    registry: &ServiceRegistry,
) -> Result<NegotiatedRpc> {
    let allow_proxy = registry.channel_kind(&route.service) == Some(ServiceChannelKind::Rpc);
    let is_proxy = server.proxy_secret_key.is_some();
    ensure!(
        !is_proxy || allow_proxy,
        "非 RPC 服务不支持代理数据通道"
    );
    let response = server.open_response()?;
    let peer_id = route.peer_id.context("缺少对端逻辑路由 ID")?;
    send_encoded_channel_payload(auth, route, peer_id, payload_data_type, &response)?;
    let peer_ip = auth.transport().peer_addr()?.ip();
    if is_proxy {
        let server_channel_id = server.server_channel_id;
        let (inbound_tx, inbound_rx) = mpsc::sync_channel(PROXY_CHANNEL_QUEUE_CAPACITY);
        let (outbound_tx, outbound_rx) = mpsc::sync_channel(PROXY_CHANNEL_QUEUE_CAPACITY);
        let active = ActiveProxyRoute {
            server,
            payload_data_type,
            inbound_tx,
            outbound_rx,
        };
        route.stage = RouteStage::EstablishedProxy(Box::new(active));
        tracing::info!(
            service = %route.service,
            server_channel_id,
            "WLAN RPC 已应答入站代理通道协商"
        );
        Ok(complete_route(
            route,
            peer_ip,
            SocketJobKind::Proxy(ProxyRpcEndpoint {
                server_channel_id,
                inbound_rx,
                outbound_tx,
            }),
        ))
    } else {
        let socket = server.take_socket_job().context("数据 Socket 已交付")?;
        tracing::info!(service = %route.service, "WLAN RPC 已发送入站数据端口");
        route.stage = RouteStage::AwaitingSocket;
        Ok(complete_route(route, peer_ip, SocketJobKind::Accept(socket)))
    }
}

/// 处理 `AwaitingChannelProtocol` 阶段的延迟协商包，或 `Proxy` 阶段的 `EXTERNAL_DATA` 业务载荷。
pub(super) fn handle_inbound_channel_payload(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
    registry: &ServiceRegistry,
    data_type: u8,
    encrypted: bool,
    body: &[u8],
) -> Result<Option<NegotiatedRpc>> {
    let clear = if encrypted {
        route.keys.open_inbound(body)?
    } else {
        ensure!(
            data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            "拒绝未加密的入站通道载荷"
        );
        body.to_vec()
    };
    match &mut route.stage {
        RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol) => {
            let Some(server) = ChannelRpcServer::from_channel_protocol_request(&clear)? else {
                bail!(
                    "入站延迟协商路由收到非 ChannelProtocol 请求 (service={})",
                    route.service
                );
            };
            let job = activate_inbound_server(auth, route, server, data_type, registry)?;
            Ok(Some(job))
        }
        RouteStage::EstablishedProxy(active) => {
            if let Ok(Some(dup)) = ChannelRpcServer::from_channel_protocol_request(&clear) {
                if active.server.matches_proxy_request(&dup) {
                    let response = active.server.open_response()?;
                    let peer_id = route.peer_id.context("缺少对端逻辑路由 ID")?;
                    let dt = active.payload_data_type;
                    send_encoded_channel_payload(auth, route, peer_id, dt, &response)?;
                }
                return Ok(None);
            }
            if let Some(payload) = active.server.decode_external_data(&clear) {
                match active.inbound_tx.try_send(payload) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        tracing::warn!(
                            service = %route.service,
                            "WLAN RPC 代理通道入站队列已满，丢弃单帧业务载荷"
                        );
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        route.alive.store(false, Ordering::Release);
                    }
                }
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// 排空全部活跃代理通道由引擎工作线程产出的出站业务包并加密发往对端。
pub(super) fn flush_proxy_outbound_for_route(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
) -> Result<bool> {
    let Some(peer_id) = route.peer_id else {
        return Ok(false);
    };
    let RouteStage::EstablishedProxy(active) = &mut route.stage else {
        return Ok(false);
    };
    let mut sent_any = false;
    let mut disconnected = false;
    loop {
        match active.outbound_rx.try_recv() {
            Ok(business_payload) => {
                let packets = active
                    .server
                    .encode_external_data_packets(&business_payload)?;
                let data_type = active.payload_data_type;
                for packet in packets {
                    let encoded = if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD {
                        encode_connected_payload(peer_id, &packet, &route.keys)?
                    } else {
                        encode_connected_payload_v2(peer_id, &packet, &route.keys)?
                    };
                    send_packet(auth, data_type, &encoded)?;
                }
                sent_any = true;
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                disconnected = true;
                break;
            }
        }
    }
    if disconnected {
        route.alive.store(false, Ordering::Release);
    }
    Ok(sent_any)
}

fn send_encoded_channel_payload(
    auth: &mut AuthenticatedWlan,
    route: &Route,
    peer_id: u8,
    data_type: u8,
    clear: &[u8],
) -> Result<()> {
    let encoded = if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD {
        encode_connected_payload(peer_id, clear, &route.keys)?
    } else {
        encode_connected_payload_v2(peer_id, clear, &route.keys)?
    };
    send_packet(auth, data_type, &encoded)
}
