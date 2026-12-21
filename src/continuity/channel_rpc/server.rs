//! 已协商业务上下文与公共 Channel RPC 服务端的组合适配。

use super::*;
use interconnect_core::sdk::protocol::channel_rpc as core;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

pub struct ChannelRpcServer {
    inner: core::ChannelRpcServer,
    pub(crate) is_mishare: bool,
    route_alive: Arc<AtomicBool>,
}

impl Drop for ChannelRpcServer {
    fn drop(&mut self) {
        self.route_alive.store(false, Ordering::Release);
    }
}

impl std::ops::Deref for ChannelRpcServer {
    type Target = core::ChannelRpcServer;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// 由已认证的逻辑路由显式传给独立 Socket-Proxy 工作线程的业务上下文。
#[derive(Clone)]
pub(crate) struct ChannelBusinessContext {
    pub(crate) peer: crate::continuity::netbus::peer::PeerIdentity,
    pub(crate) service_name: String,
    pub(crate) authenticated_account: String,
    pub(crate) stop: interconnect_core::driver_api::StopToken,
    pub(crate) medium: interconnect_core::sdk::MediumKind,
}

impl ChannelRpcServer {
    pub fn from_connection_private_data_for_service(
        bytes: &[u8],
        is_mishare: bool,
    ) -> anyhow::Result<Self> {
        let inner = core::ChannelRpcServer::from_connection_private_data(bytes)?;
        Ok(Self { inner, is_mishare, route_alive: Arc::new(AtomicBool::new(true)) })
    }

    pub fn from_channel_protocol_request(
        plaintext: &[u8],
        is_mishare: bool,
    ) -> anyhow::Result<Option<Self>> {
        Ok(
            core::ChannelRpcServer::from_channel_protocol_request(plaintext)?
                .map(|inner| Self { inner, is_mishare, route_alive: Arc::new(AtomicBool::new(true)) }),
        )
    }

    pub fn matches_socket_request(&self, other: &Self) -> bool {
        self.inner.matches_socket_request(&other.inner)
    }

    pub fn start_socket_worker(&mut self, worker: ChannelSocketWorker) -> anyhow::Result<()> {
        self.start_socket_worker_for(worker, None)
    }

    pub(crate) fn start_socket_worker_for(
        &mut self,
        worker: ChannelSocketWorker,
        business: Option<ChannelBusinessContext>,
    ) -> anyhow::Result<()> {
        let is_mishare = self.is_mishare;
        let route_alive = self.route_alive.clone();
        let _ = self.inner.start_socket_worker(Arc::new(move |inner| {
            worker(ChannelSocketJob {
                inner,
                is_mishare,
                business: business.clone(),
                route_alive: route_alive.clone(),
            })
        }))?;
        Ok(())
    }
}

pub(crate) type ChannelSocketWorker =
    Arc<dyn Fn(ChannelSocketJob) -> anyhow::Result<()> + Send + Sync>;

pub(crate) struct ChannelSocketJob {
    inner: core::ChannelSocketJob,
    is_mishare: bool,
    business: Option<ChannelBusinessContext>,
    route_alive: Arc<AtomicBool>,
}

pub(crate) struct ChannelSocketConnection {
    pub(crate) session: XiaomiKcpSession,
    pub(crate) server_channel_id: u32,
    pub(crate) transport_key: [u8; 32],
    pub(crate) is_mishare: bool,
    pub(crate) business: Option<ChannelBusinessContext>,
    pub(crate) route_alive: Arc<AtomicBool>,
}

impl ChannelSocketJob {
    pub(crate) fn accept(self, stop: &interconnect_core::driver_api::StopToken) -> anyhow::Result<ChannelSocketConnection> {
        let expected_peer_ip = self.business.as_ref().and_then(|business| business.peer.endpoint).map(|endpoint| endpoint.ip());
        let accepted = self.inner.accept_with_liveness(expected_peer_ip, stop, &self.route_alive)?;
        Ok(ChannelSocketConnection {
            session: accepted.session,
            server_channel_id: accepted.server_channel_id,
            transport_key: accepted.transport_key,
            is_mishare: self.is_mishare,
            business: self.business,
            route_alive: self.route_alive,
        })
    }
}

pub(crate) fn serve_rpc_socket(
    connection: ChannelSocketConnection,
    handler: impl SocketRpcHandler,
    stop: &interconnect_core::driver_api::StopToken,
) -> anyhow::Result<()> {
    let route_alive = connection.route_alive;
    core::serve_rpc_socket_while(
        core::ChannelSocketConnection {
            session: connection.session,
            server_channel_id: connection.server_channel_id,
            transport_key: connection.transport_key,
        },
        handler,
        || !stop.is_stopped() && route_alive.load(Ordering::Acquire),
    )
}
