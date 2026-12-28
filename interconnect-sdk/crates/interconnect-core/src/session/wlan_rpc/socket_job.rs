//! WLAN 逻辑子路由协商完成后的独立 Socket / 代理通道交接载体。

use super::inbound_channel::ProxyRpcEndpoint;
use crate::{
    channel_rpc::{ChannelRpcClient, ChannelSocketConnection, ChannelSocketJob},
    driver_api::StopToken,
    netbus::session_registry::PluginRouteGuard,
    service_contract::context::ChannelDirection,
};
use anyhow::Result;
use std::{
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// 已通过逻辑路由准入的通道，只能消费一次数据协商任务。
/// 出站持有原发送队列；入站由引擎在数据协商成功后注册队列。
pub struct NegotiatedRpc {
    pub service_name: String,
    pub direction: ChannelDirection,
    pub trust_level: u32,
    pub sender: Option<PluginRouteGuard>,
    pub alive: Arc<AtomicBool>,
    pub job: RpcSocketJob,
}

/// 持有物理会话已授权的密钥和端口，不在物理连接轮询线程等待 Socket。
pub struct RpcSocketJob {
    kind: SocketJobKind,
    peer_ip: IpAddr,
    alive: Arc<AtomicBool>,
}

pub(super) enum SocketJobKind {
    Accept(ChannelSocketJob),
    Connect(ChannelRpcClient, Vec<u8>, bool),
    Proxy(ProxyRpcEndpoint),
}

/// 已协商的数据面交接载体：独立 Socket 任务或复用父控制连接的代理通道端点。
pub(crate) enum RpcTransportJob {
    Socket(RpcSocketJob),
    Proxy(ProxyRpcEndpoint),
}

impl RpcSocketJob {
    pub(super) fn new(kind: SocketJobKind, peer_ip: IpAddr, alive: Arc<AtomicBool>) -> Self {
        Self {
            kind,
            peer_ip,
            alive,
        }
    }

    pub(crate) fn into_transport(self) -> RpcTransportJob {
        match self.kind {
            SocketJobKind::Proxy(endpoint) => RpcTransportJob::Proxy(endpoint),
            kind => RpcTransportJob::Socket(Self {
                kind,
                peer_ip: self.peer_ip,
                alive: self.alive,
            }),
        }
    }

    pub fn complete(self, stop: &StopToken) -> Result<ChannelSocketConnection> {
        self.complete_with_fallback(stop)
            .map(|(connection, _)| connection)
    }

    /// 通过同次已认证端口协商交付可选兼容密钥，不从业务报文推导密钥。
    pub(crate) fn complete_with_fallback(
        self,
        stop: &StopToken,
    ) -> Result<(ChannelSocketConnection, Option<[u8; 32]>)> {
        let result = match self.kind {
            SocketJobKind::Accept(job) => job
                .accept_until(self.peer_ip, stop, &self.alive)
                .map(|connection| (connection, None)),
            SocketJobKind::Connect(client, payload, true) => client.connect_compatible_socket(
                self.peer_ip,
                &payload,
                || !stop.is_stopped() && self.alive.load(Ordering::Acquire),
            ),
            SocketJobKind::Connect(client, payload, false) => client
                .connect_socket_until(self.peer_ip, &payload, stop, &self.alive)
                .map(|connection| (connection, None)),
            SocketJobKind::Proxy(_) => Err(anyhow::anyhow!("代理通道不使用独立数据 Socket")),
        };
        if result.is_err() {
            self.alive.store(false, Ordering::Release);
        }
        result
    }
}
