//! 协商完成的加密流由代次工作线程独占，不通过 RPC 邮箱传输数据。

use super::{EngineInner, EngineState};
use crate::{
    channel_rpc::ChannelSocketConnection,
    netbus::{peer::PeerIdentity, session_registry::PluginRouteGuard},
    sdk::{
        AuthenticatedTrust, ChannelContext, ChannelDirection, CloseReason, EngineEvent, MediumKind,
        ServiceChannelKind,
    },
};
use anyhow::{ensure, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

impl EngineInner {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn attach_negotiated_connection(
        self: &Arc<Self>,
        connection: ChannelSocketConnection,
        peer: PeerIdentity,
        service: &str,
        direction: ChannelDirection,
        medium: MediumKind,
        trust: AuthenticatedTrust,
        authenticated_account: Option<String>,
        route: PluginRouteGuard,
        alive: Option<Arc<AtomicBool>>,
        fallback_key: Option<[u8; 32]>,
    ) -> Result<()> {
        match self.registry.channel_kind(service) {
            Some(ServiceChannelKind::Rpc) => self.attach_authenticated_rpc_connection(
                connection, peer, service, direction, medium, trust, route, alive, fallback_key,
            ),
            Some(ServiceChannelKind::Stream) => self.attach_stream_connection(
                connection,
                peer,
                service,
                direction,
                medium,
                trust,
                authenticated_account,
                route,
                alive,
                fallback_key,
            ),
            None => anyhow::bail!("逻辑服务未注册"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_stream_connection(
        self: &Arc<Self>,
        mut connection: ChannelSocketConnection,
        peer: PeerIdentity,
        service: &str,
        direction: ChannelDirection,
        medium: MediumKind,
        trust: AuthenticatedTrust,
        authenticated_account: Option<String>,
        route: PluginRouteGuard,
        alive: Option<Arc<AtomicBool>>,
        fallback_key: Option<[u8; 32]>,
    ) -> Result<()> {
        let (generation, sessions, stop) = {
            let lifecycle = self.lifecycle.lock().unwrap();
            ensure!(lifecycle.state == EngineState::Running, "引擎未运行");
            let run = lifecycle.run.as_ref().expect("运行中存在代次");
            (lifecycle.generation, run.sessions.clone(), run.stop.clone())
        };
        let sender = route.sender();
        let lease_id = sender.lease_id();
        ensure!(
            sessions.owns_sender(&sender) && sender.is_open(),
            "流通道租约不属于当前代次"
        );
        let identity = sessions
            .peer_identity(peer.short_id)
            .ok_or_else(|| anyhow::anyhow!("流通道缺少已认证会话"))?;
        ensure!(identity.cert_did == peer.cert_did, "流通道证书身份不匹配");
        let stream = self.registry.attach_authenticated_stream(ChannelContext {
            peer: peer.clone(),
            service_name: service.into(),
            channel_id: connection.server_channel_id,
            direction,
            medium,
            trust,
            sender,
        })?;
        let ctx = stream.context();
        let channel_id = ctx.channel_id;
        let service_name = ctx.service_name;
        let alive = alive.unwrap_or_else(|| Arc::new(AtomicBool::new(true)));
        let inner = self.clone();
        self.spawn_worker(generation, "interconnect-stream", move || {
            if stop.is_stopped() || !alive.load(Ordering::Acquire) || !stream.is_open() || !route.mark_established() {
                return;
            }
            inner.events.publish(EngineEvent::ChannelOpened {
                peer: peer.clone(),
                service_name: service_name.clone(),
                channel_id,
                lease_id: lease_id.clone(),
            });
            let outcome = stream.serve_for_account_with_fallback(
                &mut connection,
                &stop,
                alive.clone(),
                authenticated_account.as_deref(),
                fallback_key.as_ref(),
            );
            // 先结束数据通道，再由逻辑会话回收对应路由。
            let peer_closed = !alive.swap(false, Ordering::AcqRel);
            let reason = if stop.is_stopped() {
                CloseReason::GenerationStopped
            } else if !inner.registry.is_enabled(&service_name) {
                CloseReason::ServiceDisabled
            } else if peer_closed {
                CloseReason::PeerClosed
            } else if !stream.is_open() {
                CloseReason::LocalClosed
            } else if let Err(error) = outcome {
                let error = crate::sdk::SdkError::at(crate::sdk::SdkErrorCode::Transport, error);
                lease_id.failed(None, error.to_string());
                inner.events.publish(EngineEvent::ChannelError {
                    service_name: service_name.clone(),
                    channel_id,
                    code: error.code(),
                    detail: error.to_string(),
                });
                CloseReason::TransportError
            } else {
                CloseReason::LocalClosed
            };
            route.close_with_reason(reason);
            drop(stream);
            drop(route);
            inner.events.publish(EngineEvent::ChannelClosed {
                peer,
                service_name,
                channel_id,
                reason,
                lease_id,
            });
        })
    }
}
