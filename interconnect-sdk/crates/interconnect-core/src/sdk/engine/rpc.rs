//! 已协商 RPC 数据连接的准入与工作线程生命周期。

use super::{EngineInner, EngineState};
use crate::{
    channel_rpc::{run_rpc_channel_with_poll, ChannelSocketConnection},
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
    pub(super) fn attach_authenticated_rpc_connection(
        self: &Arc<Self>,
        mut connection: ChannelSocketConnection,
        peer: PeerIdentity,
        service: &str,
        direction: ChannelDirection,
        medium: MediumKind,
        trust: AuthenticatedTrust,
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
            "RPC 发送句柄不属于当前代次"
        );
        let registered = sessions
            .peer_identity(peer.short_id)
            .ok_or_else(|| anyhow::anyhow!("RPC 缺少已注册认证会话"))?;
        ensure!(
            registered.cert_did == peer.cert_did,
            "RPC 对端证书身份不匹配"
        );
        ensure!(
            self.registry.channel_kind(service) == Some(ServiceChannelKind::Rpc),
            "RPC 服务未注册"
        );
        let spec = self.registry.admitted_spec(service, trust, medium)?;
        let service_name = spec.canonical_name;
        let allow_unwrapped_rpc = medium == MediumKind::Wlan && self.registry.wlan_profile(service)
            .is_some_and(|profile| profile.allow_unwrapped_rpc);
        let channel_id = connection.server_channel_id;
        ensure!(channel_id != 0, "RPC 通道标识无效");
        let ctx = ChannelContext {
            peer: peer.clone(),
            service_name: service.into(),
            channel_id,
            direction,
            medium,
            trust,
            sender,
        };
        let inner = self.clone();
        self.spawn_worker(generation, "interconnect-rpc", move || {
            // 只有真正取得工作线程名额后才开始业务 on_open 回调，避免未能启动的通道产生业务副作用。
            let mut rpc = match inner.registry.attach_authenticated_rpc(ctx) {
                Ok(rpc) => rpc,
                Err(error) => {
                    if let Some(alive) = &alive {
                        alive.store(false, Ordering::Release);
                    }
                    let error = crate::sdk::SdkError::at(crate::sdk::SdkErrorCode::ServiceUnavailable, error);
                    lease_id.failed(None, error.to_string());
                    inner.events.publish(EngineEvent::ChannelError {
                        service_name,
                        channel_id,
                        code: error.code(),
                        detail: error.to_string(),
                    });
                    return;
                }
            };
            if stop.is_stopped() || !rpc.is_open()
                || alive.as_ref().is_some_and(|alive| !alive.load(Ordering::Acquire)) || !route.mark_established() {
                rpc.close(CloseReason::LocalClosed);
                return;
            }
            inner.events.publish(EngineEvent::ChannelOpened {
                peer: peer.clone(),
                service_name: service_name.clone(),
                channel_id,
                lease_id: lease_id.clone(),
            });
            let mut worker_poll = rpc.worker_poll();
            let outcome = run_rpc_channel_with_poll(
                &mut connection.session,
                &connection.transport_key,
                fallback_key.as_ref(),
                connection.max_fragment_plaintext_len,
                &route,
                rpc.idle_timeout(),
                allow_unwrapped_rpc,
                || {
                    !stop.is_stopped()
                        && rpc.is_open()
                        && alive
                            .as_ref()
                            .is_none_or(|alive| alive.load(Ordering::Acquire))
                },
                |payload| rpc.on_message(payload),
                |payload, submitted| rpc.on_send_result(payload, submitted),
                || worker_poll.as_mut().map_or_else(|| Ok(Vec::new()), |poll| poll()),
            );
            let peer_closed = alive
                .as_ref()
                .is_some_and(|alive| !alive.swap(false, Ordering::AcqRel));
            let reason = if stop.is_stopped() {
                CloseReason::GenerationStopped
            } else if !inner.registry.is_enabled(&service_name) {
                CloseReason::ServiceDisabled
            } else if peer_closed {
                CloseReason::PeerClosed
            } else if !rpc.is_open() {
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
            rpc.close(reason);
            inner.events.publish(EngineEvent::ChannelClosed {
                peer,
                service_name,
                channel_id,
                reason,
                lease_id,
            });
        })
    }

    /// 挂载复用已认证 WLAN 控制连接的代理 RPC 通道，与独立 Socket 共享唯一 `ServiceRegistry` 生命周期与邮箱泵。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn attach_authenticated_proxy_rpc_connection(
        self: &Arc<Self>,
        endpoint: crate::session::wlan_rpc::ProxyRpcEndpoint,
        peer: PeerIdentity,
        service: &str,
        direction: ChannelDirection,
        medium: MediumKind,
        trust: AuthenticatedTrust,
        route: PluginRouteGuard,
        alive: Option<Arc<AtomicBool>>,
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
            "RPC 代理发送句柄不属于当前代次"
        );
        let registered = sessions
            .peer_identity(peer.short_id)
            .ok_or_else(|| anyhow::anyhow!("RPC 代理缺少已注册认证会话"))?;
        ensure!(
            registered.cert_did == peer.cert_did,
            "RPC 代理对端证书身份不匹配"
        );
        ensure!(
            self.registry.channel_kind(service) == Some(ServiceChannelKind::Rpc),
            "RPC 代理服务未注册"
        );
        let spec = self.registry.admitted_spec(service, trust, medium)?;
        let service_name = spec.canonical_name;
        let channel_id = endpoint.server_channel_id;
        ensure!(channel_id != 0, "RPC 代理通道标识无效");
        let ctx = ChannelContext {
            peer: peer.clone(),
            service_name: service.into(),
            channel_id,
            direction,
            medium,
            trust,
            sender,
        };
        let inner = self.clone();
        self.spawn_worker(generation, "interconnect-rpc-proxy", move || {
            let mut rpc = match inner.registry.attach_authenticated_rpc(ctx) {
                Ok(rpc) => rpc,
                Err(error) => {
                    if let Some(alive) = &alive {
                        alive.store(false, Ordering::Release);
                    }
                    let error =
                        crate::sdk::SdkError::at(crate::sdk::SdkErrorCode::ServiceUnavailable, error);
                    lease_id.failed(None, error.to_string());
                    inner.events.publish(EngineEvent::ChannelError {
                        service_name,
                        channel_id,
                        code: error.code(),
                        detail: error.to_string(),
                    });
                    return;
                }
            };
            if stop.is_stopped()
                || !rpc.is_open()
                || alive
                    .as_ref()
                    .is_some_and(|alive| !alive.load(Ordering::Acquire))
                || !route.mark_established()
            {
                rpc.close(CloseReason::LocalClosed);
                return;
            }
            inner.events.publish(EngineEvent::ChannelOpened {
                peer: peer.clone(),
                service_name: service_name.clone(),
                channel_id,
                lease_id: lease_id.clone(),
            });
            let mut worker_poll = rpc.worker_poll();
            let outcome = (|| -> Result<()> {
                let mut last_activity = std::time::Instant::now();
                let idle_timeout = rpc.idle_timeout();
                while !stop.is_stopped()
                    && rpc.is_open()
                    && route.is_current()
                    && alive
                        .as_ref()
                        .is_none_or(|alive| alive.load(Ordering::Acquire))
                    && last_activity.elapsed() < idle_timeout
                {
                    if let Some(poll) = worker_poll.as_mut() {
                        for bytes in poll()? {
                            let ok = endpoint.outbound_tx.send(bytes.clone()).is_ok();
                            rpc.on_send_result(&bytes, ok);
                            ensure!(ok, "WLAN 代理通道出站已关闭");
                            last_activity = std::time::Instant::now();
                        }
                    }
                    for delivery in route.claim_pending() {
                        if !route.is_current() || !rpc.is_open() {
                            break;
                        }
                        delivery.submit_with(|bytes| {
                            let ok = endpoint.outbound_tx.send(bytes.to_vec()).is_ok();
                            rpc.on_send_result(bytes, ok);
                            ensure!(ok, "WLAN 代理通道出站已关闭");
                            Ok(())
                        })?;
                        last_activity = std::time::Instant::now();
                    }
                    match endpoint
                        .inbound_rx
                        .recv_timeout(std::time::Duration::from_millis(10))
                    {
                        Ok(payload) => {
                            last_activity = std::time::Instant::now();
                            for reply in rpc.on_message(&payload)? {
                                let ok = endpoint.outbound_tx.send(reply.clone()).is_ok();
                                rpc.on_send_result(&reply, ok);
                                ensure!(ok, "WLAN 代理通道出站已关闭");
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                Ok(())
            })();
            let peer_closed = alive
                .as_ref()
                .is_some_and(|alive| !alive.swap(false, Ordering::AcqRel));
            let reason = if stop.is_stopped() {
                CloseReason::GenerationStopped
            } else if !inner.registry.is_enabled(&service_name) {
                CloseReason::ServiceDisabled
            } else if peer_closed {
                CloseReason::PeerClosed
            } else if !rpc.is_open() {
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
            rpc.close(reason);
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
