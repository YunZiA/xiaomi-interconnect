//! SDK 实例及运行代次所有者。宿主只选择驱动与业务契约。

use super::{
    config::EngineConfig,
    context::{
        AuthenticatedTrust, ChannelDirection, ChannelSendError, MediumKind, StreamOpenHandle,
    },
    events::{EngineEvent, EventBus},
    host_adapter::{HostAdapter, HostSnapshot},
    identity_provider::IdentityProvider,
    registry::{
        RpcChannelHandler, ServiceChannelKind, ServiceRegistry, ServiceSpec, StreamChannelHandler,
    },
};
use crate::{
    ble_proto::{BleRoles, BleSessionManager},
    discovery::mdns::{ContinuityDiscovery, DiscoveredXiaomiDevice},
    driver_api::{
        wifi_p2p::{NoWifiP2pDriver, WifiP2pDriver},
        BleDriver, BleStatus, StopToken,
    },
    netbus::{
        peer::{PeerIdentity, ShortDeviceId},
        session_registry::{PluginRouteGuard, RoutePolicy, SessionHandle, SessionRegistration},
    },
    transport::p2p::P2pPolicy,
};
use anyhow::{ensure, Result};
use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
mod ble;
pub(super) mod ble_extensions;
mod discovery_worker;
mod rpc;
mod stream;
mod wlan;
use wlan::WlanGeneration;
#[cfg(test)]
mod tests;

/// 宿主注入的可选原生硬件驱动集合；缺失对应驱动时引擎仅降级相应介质能力。
#[derive(Clone, Default)]
pub struct DriverSet {
    pub ble: Option<Arc<dyn BleDriver>>,
    pub wifi_p2p: Option<Arc<dyn WifiP2pDriver>>,
}

/// `InterconnectEngine` 的生命周期状态机。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineState {
    /// 已创建，尚未启动任何运行代次。
    Created,
    /// 正在准备本代次网络监听、发现实例与硬件驱动角色。
    Starting,
    /// 当前运行代次已提交，正在处理发现、认证与业务通道。
    Running,
    /// 已触发停止信号，正在异步或同步清理当前代次资源与工作线程。
    Stopping,
    /// 当前无活动运行代次，可再次调用 `start` 启动新代次。
    Stopped,
}

struct Generation {
    stop: StopToken,
    sessions: SessionHandle,
    discovery: Option<Arc<ContinuityDiscovery>>,
    wlan: Option<Arc<WlanGeneration>>,
    ble_endpoints: Arc<discovery_worker::BleEndpointCache>,
    topic_sequence: Arc<crate::message_center::TopicSequencer>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

struct Lifecycle {
    state: EngineState,
    generation: u64,
    run: Option<Generation>,
    worker_ids: Vec<std::thread::ThreadId>,
}

struct EngineInner {
    config: EngineConfig,
    host: Arc<dyn HostAdapter>,
    identity: Arc<dyn IdentityProvider>,
    drivers: DriverSet,
    registry: Arc<ServiceRegistry>,
    topics: Arc<crate::message_center::TopicRegistry>,
    route_policy: Arc<RoutePolicy>,
    p2p: Arc<P2pPolicy>,
    ble: Arc<BleRoles>,
    ble_extensions: Arc<ble_extensions::BleExtensions>,
    host_snapshot: Mutex<HostSnapshot>,
    lifecycle: Mutex<Lifecycle>,
    stopped: Condvar,
    events: EventBus,
}

/// 引擎当前可观测运行状态的只读一致视图；事件丢失时订阅者可通过该快照重新同步。
pub struct EngineSnapshot {
    pub state: EngineState,
    /// 单调递增的运行代次编号；`Created` 阶段为 `0`。
    pub generation: u64,
    pub host_revision: u64,
    pub identity_revision: u64,
    /// 当前发现层已知设备列表；未运行时为空。
    pub peers: Vec<DiscoveredXiaomiDevice>,
    /// 当前代次已完成协议身份认证的在线对端短标识列表。
    pub authenticated_peers: Vec<ShortDeviceId>,
    pub message_center_peers: Vec<super::MessageCenterPeer>,
    /// 当前代次内已认证线路交换的最近可展示属性，事件丢失后可以恢复。
    pub peer_metadata: Vec<super::PeerMetadataSnapshot>,
    /// 当前代次 WLAN KCP 监听地址；未管理 WLAN 或未启动时为 `None`。
    pub wlan_endpoint: Option<SocketAddr>,
    pub ble: BleStatus,
    /// 当前已注册并启用的服务及其聚合能力位。
    pub enabled_services: Vec<ServiceSpec>,
    pub capability_mask: u32,
    /// 已协商或正在建立的对端/服务邮箱，不把待协商邮箱当成已认证数据通道。
    pub route_mailboxes: Vec<(String, String)>,
}

/// 小米互联协议 SDK 引擎。
///
/// 负责协调单次运行代次内的设备发现、WLAN/BLE 身份认证、逻辑服务准入、主题发布及硬件驱动生命周期。
/// 内部使用 `Arc` 共享状态，所有方法均可跨线程安全调用；析构时会自动调用 `request_stop()` 发起非阻塞停止。
pub struct InterconnectEngine {
    inner: Arc<EngineInner>,
}

impl InterconnectEngine {
    /// 使用空 `ServiceRegistry` 与默认 `RoutePolicy` 创建引擎实例，并校验目录、超时、队列和工作线程配置。
    pub fn new(
        config: EngineConfig,
        host: Arc<dyn HostAdapter>,
        identity: Arc<dyn IdentityProvider>,
        drivers: DriverSet,
    ) -> Result<Self> {
        Self::with_registry(
            config,
            host,
            identity,
            drivers,
            Arc::new(ServiceRegistry::default()),
            Arc::new(RoutePolicy::default()),
        )
    }

    /// 以显式传入的 `ServiceRegistry` 与 `RoutePolicy` 创建引擎实例（`route_policy` 会应用 `config.queue_limits`）。
    /// 迁移期间，应用先注册真实业务并提供尚未迁完的历史路由别名。
    pub fn with_registry(
        config: EngineConfig,
        host: Arc<dyn HostAdapter>,
        identity: Arc<dyn IdentityProvider>,
        drivers: DriverSet,
        registry: Arc<ServiceRegistry>,
        route_policy: Arc<RoutePolicy>,
    ) -> Result<Self> {
        ensure!(
            !config.data_dir.as_os_str().is_empty(),
            "引擎数据目录不能为空"
        );
        ensure!(!config.shutdown_timeout.is_zero(), "引擎关闭超时不能为空");
        ensure!(
            config.queue_limits.messages > 0 && config.queue_limits.bytes > 0,
            "发送队列容量不能为空"
        );
        ensure!(
            config.network.max_workers >= 4 && !config.network.accept_timeout.is_zero(),
            "网络工作线程容量或监听周期无效"
        );
        let p2p_driver = drivers
            .wifi_p2p
            .clone()
            .unwrap_or_else(|| Arc::new(NoWifiP2pDriver));
        let p2p = Arc::new(P2pPolicy::new(p2p_driver, config.network.p2p_preference));
        let host_snapshot = host.snapshot();
        let route_policy = Arc::new((*route_policy).clone().with_limits(config.queue_limits));
        Ok(Self {
            inner: Arc::new(EngineInner {
                config,
                host,
                identity,
                drivers,
                registry,
                route_policy,
                p2p,
                topics: Arc::new(crate::message_center::TopicRegistry::default()),
                ble: Arc::new(BleRoles::default()),
                ble_extensions: Arc::new(ble_extensions::BleExtensions::default()),
                host_snapshot: Mutex::new(host_snapshot),
                lifecycle: Mutex::new(Lifecycle {
                    state: EngineState::Created,
                    generation: 0,
                    run: None,
                    worker_ids: Vec::new(),
                }),
                stopped: Condvar::new(),
                events: EventBus::default(),
            }),
        })
    }

    /// 返回引擎启动时配置的只读引用。
    pub fn config(&self) -> &EngineConfig {
        &self.inner.config
    }
    /// 返回关联的逻辑服务注册表。
    pub fn registry(&self) -> &Arc<ServiceRegistry> {
        &self.inner.registry
    }
    /// 返回主题消息中心注册表。
    pub fn topics(&self) -> &Arc<crate::message_center::TopicRegistry> {
        &self.inner.topics
    }
    /// 返回 Wi-Fi Direct 协商策略实例。
    pub fn p2p_policy(&self) -> Arc<P2pPolicy> {
        self.inner.p2p.clone()
    }
    /// 返回 BLE 角色资源管理器。
    pub fn ble_roles(&self) -> Arc<BleRoles> {
        self.inner.ble.clone()
    }
    /// 返回当前运行代次绑定的 BLE 会话管理器；未装配 BLE 驱动或已停止时为 `None`。
    pub fn ble_sessions(&self) -> Option<Arc<BleSessionManager>> {
        self.inner.ble.link()
    }
    /// 返回宿主注入的身份与凭据供应器。
    pub fn identity_provider(&self) -> &Arc<dyn IdentityProvider> {
        &self.inner.identity
    }

    /// 注册 RPC 逻辑服务；必须在引擎处于 `Created` 或 `Stopped` 状态时调用。
    pub fn register_rpc(
        &self,
        spec: ServiceSpec,
        handler: Arc<dyn RpcChannelHandler>,
    ) -> Result<()> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            "服务注册应在启动前完成"
        );
        self.inner.registry.register_rpc(spec, handler)
    }

    /// 注册加密流逻辑服务；必须在引擎处于 `Created` 或 `Stopped` 状态时调用。
    pub fn register_stream(
        &self,
        spec: ServiceSpec,
        handler: Arc<dyn StreamChannelHandler>,
    ) -> Result<()> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            "服务注册应在启动前完成"
        );
        self.inner.registry.register_stream(spec, handler)
    }

    /// 注册主题消息处理器；必须在引擎处于 `Created` 或 `Stopped` 状态时调用。
    pub fn register_topic(
        &self,
        key: crate::message_center::TopicKey,
        handler: Arc<dyn crate::message_center::TopicHandler>,
    ) -> Result<()> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            "主题注册应在启动前完成"
        );
        self.inner.topics.register(key, handler)
    }

    /// 运行期切换指定主题的启用状态；禁用时会清理当前代次会话中尚未发送的该主题积压消息。
    pub fn set_topic_enabled(
        &self,
        key: &crate::message_center::TopicKey,
        enabled: bool,
    ) -> Result<()> {
        self.inner.topics.set_enabled(key, enabled)?;
        if !enabled {
            if let Some(sessions) = self.current_sessions() {
                sessions.clear_topic(key);
            }
        }
        Ok(())
    }

    /// 通过当前代次已认证 MessageCenter 会话向指定对端发布主题消息。
    ///
    /// 在入队前会校验主题已启用、载荷合法性及按实际发送格式的编码长度；
    /// 成功返回仅表示已接受入本机有界发送队列，不代表对端已接收或处理完成。
    pub fn publish_topic(
        &self,
        peer: ShortDeviceId,
        key: crate::message_center::TopicKey,
        base_data: Vec<u8>,
        extend_data: Vec<u8>,
    ) -> Result<()> {
        ensure!(self.inner.topics.is_enabled(&key), "Topic 未注册或已禁用");
        let (sessions, sequence) = {
            let lifecycle = self.inner.lifecycle.lock().unwrap();
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("引擎未运行"))?;
            (run.sessions.clone(), run.topic_sequence.next(key.clone())?)
        };
        let envelope = crate::message_center::TopicEnvelope {
            key,
            sequence,
            base_data,
            extend_data,
        };
        envelope.validate()?;
        // 在进入有限队列之前验证实际发送格式与长度，不能将接收兼容上限作为发送能力。
        let local_id = self
            .inner
            .host_snapshot
            .lock()
            .unwrap()
            .local_device
            .local_ble_short_id
            .to_string();
        envelope.encode_sync(&local_id, &[peer.to_string()])?;
        sessions.enqueue_topic(peer, envelope)
    }

    /// 对当前已认证对端广播主题；返回全量接受入队的对端数，不代表对端已完成业务处理。
    pub fn broadcast_topic(
        &self,
        key: crate::message_center::TopicKey,
        base_data: Vec<u8>,
        extend_data: Vec<u8>,
    ) -> Result<usize> {
        ensure!(self.inner.topics.is_enabled(&key), "Topic 未注册或已禁用");
        let (sessions, sequence) = {
            let lifecycle = self.inner.lifecycle.lock().unwrap();
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("引擎未运行"))?;
            (run.sessions.clone(), run.topic_sequence.next(key.clone())?)
        };
        let envelope = crate::message_center::TopicEnvelope {
            key,
            sequence,
            base_data,
            extend_data,
        };
        envelope.validate()?;
        let local_id = self
            .inner
            .host_snapshot
            .lock()
            .unwrap()
            .local_device
            .local_ble_short_id
            .to_string();
        sessions.broadcast_topic(&local_id, envelope)
    }

    /// 旧应用已生成历史兼容主题序列时的迁移入口，只接受当前明确绑定的物理会话代次。
    /// 原生引擎的业务发布应使用由引擎分配序列的 `broadcast_topic`。
    pub fn broadcast_prepared_topic(
        &self,
        generation: &SessionHandle,
        envelope: crate::message_center::TopicEnvelope,
    ) -> Result<usize> {
        ensure!(
            !self.inner.config.network.manage_wlan,
            "原生引擎由自身分配主题序列"
        );
        ensure!(
            self.inner.topics.is_enabled(&envelope.key),
            "Topic 未注册或已禁用"
        );
        envelope.validate()?;
        let sessions = self
            .current_sessions()
            .ok_or_else(|| anyhow::anyhow!("引擎未运行"))?;
        ensure!(
            sessions.same_generation(generation),
            "主题属于旧协议会话代次"
        );
        let local_id = self
            .inner
            .host_snapshot
            .lock()
            .unwrap()
            .local_device
            .local_ble_short_id
            .to_string();
        sessions.broadcast_topic(&local_id, envelope)
    }

    /// 切换已注册服务的启用状态并同步刷新 WLAN mDNS 广播能力声明。
    ///
    /// 禁用服务会关闭该服务现有通道并触发 `EngineEvent::ServiceStatusChanged`。
    pub fn set_service_enabled(&self, service: &str, enabled: bool) -> Result<()> {
        self.inner.registry.set_enabled(service, enabled)?;
        if !enabled {
            if let Some(sessions) = self.current_sessions() {
                sessions.close_service(service);
            }
        }
        let refresh = {
            let lifecycle = self.inner.lifecycle.lock().unwrap();
            lifecycle.run.as_ref().and_then(|run| {
                run.wlan
                    .as_ref()
                    .map(|wlan| (wlan.clone(), run.stop.clone()))
            })
        };
        if let Some((wlan, stop)) = refresh {
            let snapshot = self.inner.host.snapshot();
            wlan.refresh(&self.inner, &snapshot, &stop)?;
        }
        self.inner
            .events
            .publish(EngineEvent::ServiceStatusChanged {
                service_name: service.into(),
                enabled,
            });
        Ok(())
    }

    /// 订阅非阻塞引擎事件流；队列容量至少夹紧为 `1`。
    ///
    /// 采用慢消费者丢弃最新事件策略：当接收端满时新事件会被直接丢弃，
    /// 调用方应结合 `snapshot()` 恢复一致状态。
    pub fn subscribe(&self, capacity: usize) -> std::sync::mpsc::Receiver<EngineEvent> {
        self.inner.events.subscribe(capacity)
    }

    fn publish_state(&self, state: EngineState, generation: u64) {
        self.inner
            .events
            .publish(EngineEvent::EngineStateChanged { state, generation });
    }

    fn new_sessions(&self) -> SessionHandle {
        let mut policy = (*self.inner.route_policy).clone();
        for spec in self.inner.registry.route_specifications() {
            policy.add_rpc_service(&spec.canonical_name, &spec.aliases);
        }
        SessionHandle::new(Arc::new(policy))
    }

    /// 启动新的运行代次（分配递增 `generation`，准备 WLAN/mDNS/BLE 与后台工作线程）。
    ///
    /// 若引擎已处于 `Running` 状态则幂等返回 `Ok(())`；若正处于 `Starting` 或 `Stopping` 则返回错误。
    /// 没有原生驱动时仍可运行纯网络能力。
    pub fn start(&self) -> Result<()> {
        let mut lifecycle = self.inner.lifecycle.lock().unwrap();
        if lifecycle.state == EngineState::Running {
            return Ok(());
        }
        ensure!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            "引擎尚未停止"
        );
        lifecycle.generation = lifecycle
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("运行代次耗尽"))?;
        let generation = lifecycle.generation;
        lifecycle.state = EngineState::Starting;
        self.publish_state(EngineState::Starting, generation);
        let result = (|| -> Result<(
            Generation,
            Option<crate::wire::kcp::XiaomiKcpListener>,
            Option<ble::BlePrepared>,
        )> {
            let stop = StopToken::default();
            let snapshot = self.inner.host.snapshot();
            *self.inner.host_snapshot.lock().unwrap() = snapshot.clone();
            let (wlan, listener) = match WlanGeneration::prepare(&self.inner, &snapshot, &stop)? {
                Some((wlan, listener)) => (Some(wlan), Some(listener)),
                None => (None, None),
            };
            let discovery = if self.inner.config.network.discovery_enabled {
                let discovery = ContinuityDiscovery::new(self.inner.p2p.clone(), self.inner.host.clone())?;
                if let Err(error) = discovery.start_browsing() {
                    discovery.shutdown();
                    return Err(error);
                }
                Some(Arc::new(discovery))
            } else {
                Some(Arc::new(ContinuityDiscovery::passive(self.inner.p2p.clone(), self.inner.host.clone())))
            };
            let sessions = self.new_sessions();
            let ble_prepared = match self.inner.prepare_ble(generation, &snapshot) {
                Ok(prepared) => prepared,
                Err(error) => {
                    if let Some(discovery) = &discovery { discovery.shutdown(); }
                    crate::util::async_rt::block_on(self.inner.ble.stop().stop());
                    return Err(error);
                }
            };
            Ok((Generation { stop, sessions, discovery, wlan,
                ble_endpoints: Arc::new(discovery_worker::BleEndpointCache::default()),
                topic_sequence: Arc::new(crate::message_center::TopicSequencer::default()),
                workers: Vec::new() }, listener, ble_prepared))
        })();
        match result {
            Ok((mut run, listener, ble_prepared)) => {
                let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let (ble_observer, ble_inbound) = ble_prepared.map_or((None, None), |prepared| {
                    (prepared.observer, prepared.inbound)
                });
                if self.inner.config.network.discovery_enabled || ble_observer.is_some() {
                    let discovery = run.discovery.as_ref().expect("运行中存在发现实例").clone();
                    let stop = run.stop.clone();
                    let inner = self.inner.clone();
                    let ble_endpoints = run.ble_endpoints.clone();
                    match std::thread::Builder::new()
                        .name("interconnect-discovery".into())
                        .spawn(move || {
                            inner.run_discovery_worker(discovery, stop, ble_observer, ble_endpoints, generation)
                        }) {
                        Ok(worker) => {
                            lifecycle.worker_ids.push(worker.thread().id());
                            run.workers.push(worker);
                        }
                        Err(error) => {
                            run.stop.request_stop();
                            run.sessions.invalidate();
                            if let Some(wlan) = run.wlan {
                                wlan.stop();
                            }
                            if let Some(discovery) = run.discovery {
                                discovery.shutdown();
                            }
                            crate::util::async_rt::block_on(self.inner.ble.stop().stop());
                            lifecycle.state = EngineState::Stopped;
                            self.publish_state(EngineState::Stopped, generation);
                            return Err(error.into());
                        }
                    }
                }
                if let Some(inbound) = ble_inbound {
                    let inner = self.inner.clone();
                    let stop = run.stop.clone();
                    let sessions = run.sessions.clone();
                    let wlan = run.wlan.clone();
                    let ready = started.clone();
                    match std::thread::Builder::new()
                        .name("interconnect-ble".into())
                        .spawn(move || {
                            // 外设驱动可能在启动时立即收到连接。启动提交前不允许触发宿主回调。
                            while !ready.load(std::sync::atomic::Ordering::Acquire)
                                && !stop.is_stopped()
                            {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            if !stop.is_stopped() {
                                inner.run_ble_worker(generation, stop, inbound, sessions, wlan);
                            }
                        }) {
                        Ok(worker) => {
                            lifecycle.worker_ids.push(worker.thread().id());
                            run.workers.push(worker);
                        }
                        Err(error) => {
                            run.stop.request_stop();
                            run.sessions.invalidate();
                            if let Some(wlan) = run.wlan {
                                wlan.stop();
                            }
                            if let Some(discovery) = run.discovery {
                                discovery.shutdown();
                            }
                            crate::util::async_rt::block_on(self.inner.ble.stop().stop());
                            for worker in run.workers {
                                let _ = worker.join();
                            }
                            lifecycle.worker_ids.clear();
                            lifecycle.state = EngineState::Stopped;
                            self.publish_state(EngineState::Stopped, generation);
                            return Err(error.into());
                        }
                    }
                }
                if let Some(listener) = listener {
                    let stop = run.stop.clone();
                    let wlan = run.wlan.as_ref().expect("监听器有认证上下文").clone();
                    let inner = self.inner.clone();
                    let worker = std::thread::Builder::new()
                        .name("interconnect-wlan-listener".into())
                        .spawn(move || inner.run_wlan_listener(generation, wlan, stop, listener));
                    match worker {
                        Ok(worker) => {
                            lifecycle.worker_ids.push(worker.thread().id());
                            run.workers.push(worker);
                        }
                        Err(error) => {
                            run.stop.request_stop();
                            run.sessions.invalidate();
                            if let Some(wlan) = run.wlan {
                                wlan.stop();
                            }
                            if let Some(discovery) = run.discovery {
                                discovery.shutdown();
                            }
                            crate::util::async_rt::block_on(self.inner.ble.stop().stop());
                            for worker in run.workers {
                                let _ = worker.join();
                            }
                            lifecycle.worker_ids.clear();
                            lifecycle.state = EngineState::Stopped;
                            self.publish_state(EngineState::Stopped, generation);
                            return Err(error.into());
                        }
                    }
                }
                lifecycle.run = Some(run);
                lifecycle.state = EngineState::Running;
                self.publish_state(EngineState::Running, generation);
                started.store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            }
            Err(error) => {
                lifecycle.state = EngineState::Stopped;
                self.publish_state(EngineState::Stopped, generation);
                Err(error)
            }
        }
    }

    /// 返回当前运行代次的设备发现实例；未启动或已停止时为 `None`。
    pub fn discovery(&self) -> Option<Arc<ContinuityDiscovery>> {
        self.inner
            .lifecycle
            .lock()
            .unwrap()
            .run
            .as_ref()?
            .discovery
            .clone()
    }

    /// 当前代次的业务发件视图。旧视图在引擎停止后永久失效，不能注册或替换认证会话。
    pub fn routing_handle(&self) -> Option<super::EngineRoutes> {
        Some(super::EngineRoutes { sessions: self.current_sessions()?, registry: self.inner.registry.clone() })
    }

    fn current_sessions(&self) -> Option<SessionHandle> {
        Some(
            self.inner
                .lifecycle
                .lock()
                .unwrap()
                .run
                .as_ref()?
                .sessions
                .clone(),
        )
    }

    /// 应用旧认证状态机迁移专用。原生 Engine 不向宿主交出可写的认证注册表。
    #[doc(hidden)]
    pub fn sessions(&self) -> Option<SessionHandle> {
        if self.inner.config.network.manage_wlan {
            None
        } else {
            self.current_sessions()
        }
    }

    /// 仅供仍在迁移的 WLAN 监听重启路径：旧传输邮箱永久失效，发现实例保持当前代次。
    pub fn restart_transport_sessions(&self) -> Result<SessionHandle> {
        ensure!(
            !self.inner.config.network.manage_wlan,
            "原生引擎不允许外部替换认证会话"
        );
        let mut lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(lifecycle.state == EngineState::Running, "引擎未运行");
        let run = lifecycle.run.as_mut().expect("运行中存在代次");
        run.sessions.invalidate();
        run.sessions = self.new_sessions();
        Ok(run.sessions.clone())
    }

    /// 返回当前运行代次的停止令牌；未运行时为 `None`。
    pub fn stop_token(&self) -> Option<StopToken> {
        Some(
            self.inner
                .lifecycle
                .lock()
                .unwrap()
                .run
                .as_ref()?
                .stop
                .clone(),
        )
    }

    /// 主动建立正常认证的 WLAN 物理连接。连接成功通过 PeerAuthenticated 事件报告。
    pub fn connect_endpoint(&self, endpoint: SocketAddr) -> Result<()> {
        self.connect_expected_endpoint(endpoint, None)
    }

    /// 选择当前发现实例中的端点。账号哈希仅作发现初筛，随后仍执行证书认证。
    pub fn connect_peer(&self, peer: ShortDeviceId) -> Result<()> {
        let discovery = self
            .discovery()
            .ok_or_else(|| anyhow::anyhow!("发现服务未运行"))?;
        let account = self
            .inner
            .host
            .snapshot()
            .account
            .ok_or_else(|| anyhow::anyhow!("本机账号未就绪"))?;
        let endpoint = discovery
            .get_discovered()
            .into_iter()
            .filter(|candidate| {
                ShortDeviceId::from_legacy(&candidate.device_id) == Some(peer)
                    && candidate.matches_account_hash(account.account_hash)
            })
            .flat_map(|candidate| candidate.kcp_socket_addresses())
            .next()
            .ok_or_else(|| anyhow::anyhow!("没有发现该对端的 WLAN 端点"))?;
        self.connect_expected_endpoint(endpoint, Some(peer))
    }

    /// 初次发现时设备广播标识未被证书认证。仅用它选择候选地址，最终路由以实际验证的证书为准。
    pub fn connect_discovered_peer(&self, advertised_id: &str) -> Result<()> {
        self.connect_discovered_peer_with_pin(advertised_id, None)
    }

    /// 宿主可为已认证过的发现别名提供证书短 ID 约束；发现标识本身不构成该约束。
    pub fn connect_discovered_peer_with_pin(&self, advertised_id: &str, expected: Option<ShortDeviceId>) -> Result<()> {
        let discovery = self.discovery().ok_or_else(|| anyhow::anyhow!("发现服务未运行"))?;
        let account = self.inner.host_snapshot.lock().unwrap().account.clone().ok_or_else(|| anyhow::anyhow!("本机账号未就绪"))?;
        let endpoint = discovery.get_discovered().into_iter().filter(|candidate| {
            crate::netbus::peer::same_discovery_id(&candidate.device_id, advertised_id) && candidate.matches_account_hash(account.account_hash)
        }).flat_map(|candidate| candidate.kcp_socket_addresses()).find(|addr| addr.is_ipv4()).ok_or_else(|| anyhow::anyhow!("没有发现该对端的 WLAN 端点"))?;
        self.connect_expected_endpoint(endpoint, expected)
    }

    /// 已知可信对端的缓存端点仅用于拨号，认证时仍要求证书匹配所提供的短 ID。
    pub fn connect_verified_endpoint(&self, peer: ShortDeviceId, endpoint: SocketAddr) -> Result<()> {
        ensure!(endpoint.is_ipv4() && endpoint.port() != 0, "无效 WLAN 候选端点");
        self.connect_expected_endpoint(endpoint, Some(peer))
    }

    /// 返回当前账号发现过滤通过且尚未过期的原生 BLE 端点。认证必须随后由协议完成。
    pub fn discovered_ble_endpoint(
        &self,
        peer: ShortDeviceId,
    ) -> Option<crate::driver_api::BleEndpoint> {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        let run = lifecycle.run.as_ref()?;
        let account_hash = self
            .inner
            .host_snapshot
            .lock()
            .unwrap()
            .account
            .as_ref()?
            .account_hash;
        run.ble_endpoints.get(peer, account_hash)
    }

    /// 主动连接当前发现实例中的 BLE 候选，随后完成证书或可信 D2D 认证及 MessageCenter 握手。
    pub fn connect_ble_peer(&self, peer: ShortDeviceId) -> Result<()> {
        let endpoint = self
            .discovered_ble_endpoint(peer)
            .ok_or_else(|| anyhow::anyhow!("没有发现该对端的 BLE 端点"))?;
        self.connect_ble_endpoint(endpoint, Some(peer))
    }

    /// 只接受当前 BLE 驱动签发的端点；成功表示认证任务已调度，不代表物理连接成功或对端已获信任。
    pub fn connect_ble_endpoint(
        &self,
        endpoint: crate::driver_api::BleEndpoint,
        expected: Option<ShortDeviceId>,
    ) -> Result<()> {
        let (generation, stop, sessions, wlan, manager) = {
            let lifecycle = self.inner.lifecycle.lock().unwrap();
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("引擎未运行"))?;
            let wlan = run
                .wlan
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("BLE 认证身份尚未就绪"))?
                .clone();
            let manager = self
                .inner
                .ble
                .link()
                .ok_or_else(|| anyhow::anyhow!("BLE 中心角色未就绪"))?;
            ensure!(
                manager.remember_endpoint(endpoint.clone()),
                "BLE 端点不属于当前驱动或运行代次"
            );
            (
                lifecycle.generation,
                run.stop.clone(),
                run.sessions.clone(),
                wlan,
                manager,
            )
        };
        let inner = self.inner.clone();
        self.inner
            .spawn_worker(generation, "interconnect-ble-connect", move || {
                if let Err(error) = inner.run_ble_central(
                    generation, stop, sessions, wlan, manager, endpoint, expected,
                ) {
                    tracing::debug!(%error, "BLE 主动会话结束");
                }
            })
    }

    fn connect_expected_endpoint(
        &self,
        endpoint: SocketAddr,
        expected: Option<ShortDeviceId>,
    ) -> Result<()> {
        let (generation, wlan, stop) = {
            let lifecycle = self.inner.lifecycle.lock().unwrap();
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("引擎未运行"))?;
            let wlan = run
                .wlan
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("WLAN 认证尚未就绪"))?
                .clone();
            (lifecycle.generation, wlan, run.stop.clone())
        };
        let inner = self.inner.clone();
        self.inner
            .spawn_worker(generation, "interconnect-wlan-connect", move || {
                let result =
                    wlan.connect(&inner, &stop, endpoint, expected)
                        .and_then(|connection| {
                            inner.run_wlan_peer(generation, wlan, stop, connection, expected)
                        });
                if let Err(error) = result {
                    tracing::debug!(%error, "WLAN 主动会话结束");
                }
            })
    }

    /// 向指定对端发送 RPC 载荷；若尚未建立该服务的逻辑通道则自动排队一次建链协商。
    ///
    /// 仅接受已注册且启用的 `Rpc` 服务；服务不可用或引擎未运行时返回 `ChannelSendError::Closed`，
    /// 队列达到 `QueueLimits` 上限时返回 `ChannelSendError::Backpressure` 并将原始载荷退还调用方。
    pub fn send_or_open(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
    ) -> std::result::Result<(), ChannelSendError> {
        if !self.inner.registry.is_enabled(service)
            || self.inner.registry.channel_kind(service) != Some(ServiceChannelKind::Rpc)
        {
            return Err(ChannelSendError::Closed(payload));
        }
        let Some(sessions) = self.current_sessions() else {
            return Err(ChannelSendError::Closed(payload));
        };
        sessions.send_or_open(peer, service, payload)
    }

    /// 请求向已认证对端建立加密流通道。
    ///
    /// 仅接受已注册且启用的 `Stream` 服务；成功返回取消句柄表示协商请求已入队，
    /// 建链完成后加密流将交付给已注册的 `StreamChannelHandler::on_stream`。
    pub fn open_stream_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
    ) -> Result<StreamOpenHandle> {
        self.open_stream_channel_with_trust(peer, service, None)
    }

    /// 不携带占位业务数据地开通新 RPC 路由，线路信任值须由服务明确登记。
    pub fn open_rpc_channel(&self, peer: ShortDeviceId, service: &str, initial_payload: Option<Vec<u8>>, wire_trust: Option<u32>) -> Result<super::ChannelSender> {
        self.routing_handle().ok_or_else(|| anyhow::anyhow!("引擎未运行"))?
            .open_rpc_channel(peer, service, initial_payload, wire_trust)
    }

    pub fn open_stream_channel_with_trust(&self, peer: ShortDeviceId, service: &str, wire_trust: Option<u32>) -> Result<StreamOpenHandle> {
        self.routing_handle().ok_or_else(|| anyhow::anyhow!("引擎未运行"))?
            .open_stream_channel_with_trust(peer, service, wire_trust)
    }

    /// 现有物理认证状态机的迁移入口；只允许已验证身份进入当前代次的注册表。
    pub fn register_authenticated_peer(&self, peer: &PeerIdentity) -> Result<SessionRegistration> {
        ensure!(
            !self.inner.config.network.manage_wlan,
            "原生引擎仅通过协议认证注册对端"
        );
        let sessions = self
            .sessions()
            .ok_or_else(|| anyhow::anyhow!("引擎未运行"))?;
        let registration = sessions.register(peer)?;
        self.inner
            .events
            .publish(EngineEvent::PeerAuthenticated { peer: peer.clone() });
        Ok(registration)
    }

    /// 已由上游认证、协商完成的 Channel RPC 数据通道交由本代次管理。
    /// 此迁移入口不将 Socket 连通或协商成功视为认证证据。
    #[allow(clippy::too_many_arguments)]
    pub fn attach_authenticated_rpc_connection(
        &self,
        connection: crate::channel_rpc::ChannelSocketConnection,
        peer: PeerIdentity,
        service: &str,
        direction: ChannelDirection,
        medium: MediumKind,
        trust: AuthenticatedTrust,
        route: PluginRouteGuard,
    ) -> Result<()> {
        ensure!(
            !self.inner.config.network.manage_wlan,
            "原生引擎仅接受自身协商的业务通道"
        );
        self.inner.attach_authenticated_rpc_connection(
            connection, peer, service, direction, medium, trust, route, None, None,
        )
    }

    /// 发起非阻塞停止信号，并在后台线程中异步完成资源与工作线程回收。
    ///
    /// 与 [`Self::stop`] 的区别：业务 Handler 或工作线程内部可安全调用本方法而不触发自等待死锁；
    /// 若在 `Created` 状态调用则直接迁移为 `Stopped`。重复调用在非 `Running` 状态时为空操作。
    pub fn request_stop(&self) {
        let (run, generation, roles) = {
            let mut lifecycle = self.inner.lifecycle.lock().unwrap();
            if lifecycle.state == EngineState::Created {
                lifecycle.state = EngineState::Stopped;
                self.publish_state(EngineState::Stopped, lifecycle.generation);
                return;
            }
            if lifecycle.state != EngineState::Running {
                return;
            }
            let run = lifecycle.run.take().expect("运行中存在代次");
            run.stop.signal_stop();
            self.inner.ble_extensions.finish(lifecycle.generation);
            run.sessions.invalidate();
            let roles = self.inner.ble.stop();
            lifecycle.state = EngineState::Stopping;
            (run, lifecycle.generation, roles)
        };
        self.publish_state(EngineState::Stopping, generation);
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            run.stop.request_stop();
            if let Some(wlan) = run.wlan {
                wlan.stop();
            }
            if let Some(discovery) = run.discovery {
                discovery.shutdown();
            }
            crate::util::async_rt::block_on(roles.stop());
            for worker in run.workers {
                if worker.join().is_err() {
                    tracing::warn!("SDK 通道工作线程异常退出");
                }
            }
            let mut lifecycle = inner.lifecycle.lock().unwrap();
            if lifecycle.generation == generation && lifecycle.state == EngineState::Stopping {
                lifecycle.state = EngineState::Stopped;
                lifecycle.worker_ids.clear();
                inner.events.publish(EngineEvent::EngineStateChanged {
                    state: EngineState::Stopped,
                    generation,
                });
                inner.stopped.notify_all();
            }
        });
    }

    /// 触发停止并阻塞等待当前运行代次清理完成，最长等待 `EngineConfig::shutdown_timeout`。
    ///
    /// 与 [`Self::request_stop`] 的区别：
    /// - 引擎内部工作线程不得调用本方法（会直接返回错误，防止自等待死锁）；工作线程应改用 `request_stop()`。
    /// - 等待超时后返回错误且状态保持为 `Stopping`；后续再次调用将继续观察同一清理过程，不会启动重复清理。
    pub fn stop(&self) -> Result<()> {
        self.request_stop();
        let deadline = Instant::now() + self.inner.config.shutdown_timeout;
        let mut lifecycle = self.inner.lifecycle.lock().unwrap();
        ensure!(
            !lifecycle.worker_ids.contains(&std::thread::current().id()),
            "引擎工作线程不能等待自身停止"
        );
        while lifecycle.state == EngineState::Stopping {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| anyhow::anyhow!("引擎关闭超时，资源仍在释放"))?;
            let (next, timed) = self
                .inner
                .stopped
                .wait_timeout(lifecycle, remaining)
                .unwrap();
            lifecycle = next;
            if timed.timed_out() && lifecycle.state == EngineState::Stopping {
                anyhow::bail!("引擎关闭超时，资源仍在释放");
            }
        }
        Ok(())
    }

    /// 拉取最新 `HostSnapshot` 并校验版本单调性与字段变更一致性。
    ///
    /// - 仅普通字段变更（`revision` 递增）时刷新本地发现广播。
    /// - `identity_revision` 递增且由 SDK 管理 WLAN 时立即停止当前代次以撤销旧认证会话，并发布 `EngineEvent::IdentityChanged`。
    /// - 若违反 `HostSnapshot` 版本契约则返回错误；涉及身份冲突时同样强制请求停止。
    pub fn notify_host_changed(&self) -> Result<()> {
        let next = self.inner.host.snapshot();
        let transition = {
            let mut current = self.inner.host_snapshot.lock().unwrap();
            let device = &current.local_device;
            let identity_fields_changed = current.account != next.account
                || device.device_id != next.local_device.device_id
                || device.device_type != next.local_device.device_type
                || device.local_ble_short_id != next.local_device.local_ble_short_id;
            let changed = next.revision > current.revision;
            let identity_changed = next.identity_revision > current.identity_revision;
            let fields_changed =
                current.local_device != next.local_device || current.account != next.account;
            if next.revision < current.revision
                || next.identity_revision < current.identity_revision
                || ((fields_changed || identity_changed) && !changed)
                || (identity_fields_changed && !identity_changed)
            {
                Err(identity_fields_changed || next.identity_revision != current.identity_revision)
            } else {
                *current = next.clone();
                Ok((identity_changed, changed))
            }
        };
        let (identity_changed, changed) = match transition {
            Ok(value) => value,
            Err(identity_conflict) => {
                // 即使宿主违反版本契约，也不能让账号或身份变化后的旧认证会话继续运行。
                if identity_conflict {
                    self.request_stop();
                }
                anyhow::bail!("宿主快照字段变化与版本代次不一致");
            }
        };
        if identity_changed && self.inner.config.network.manage_wlan {
            self.request_stop();
        } else if changed {
            let refresh = {
                let lifecycle = self.inner.lifecycle.lock().unwrap();
                lifecycle.run.as_ref().and_then(|run| {
                    run.wlan
                        .as_ref()
                        .map(|wlan| (wlan.clone(), run.stop.clone()))
                })
            };
            if let Some((wlan, stop)) = refresh {
                wlan.refresh(&self.inner, &next, &stop)?;
            }
        }
        if identity_changed {
            self.inner.events.publish(EngineEvent::IdentityChanged {
                revision: next.revision,
                identity_revision: next.identity_revision,
            });
        }
        Ok(())
    }

    /// 采集当前引擎状态、运行代次、发现对端、已认证会话及驱动状态的一致快照。
    pub fn snapshot(&self) -> EngineSnapshot {
        let lifecycle = self.inner.lifecycle.lock().unwrap();
        let host = self.inner.host_snapshot.lock().unwrap();
        let enabled_services = self.inner.registry.specifications();
        let capability_mask = enabled_services
            .iter()
            .fold(0, |mask, spec| mask | spec.capability_mask);
        EngineSnapshot {
            state: lifecycle.state,
            generation: lifecycle.generation,
            host_revision: host.revision,
            identity_revision: host.identity_revision,
            peers: lifecycle
                .run
                .as_ref()
                .and_then(|run| run.discovery.as_ref())
                .map_or_else(Vec::new, |discovery| discovery.get_discovered()),
            authenticated_peers: lifecycle
                .run
                .as_ref()
                .map_or_else(Vec::new, |run| run.sessions.active_peers()),
            message_center_peers: if lifecycle.state == EngineState::Running { self.inner.events.message_center_peers(lifecycle.generation) } else { Vec::new() },
            peer_metadata: if lifecycle.state == EngineState::Running { self.inner.events.peer_metadata(lifecycle.generation) } else { Vec::new() },
            wlan_endpoint: lifecycle
                .run
                .as_ref()
                .and_then(|run| run.wlan.as_ref())
                .map(|wlan| wlan.endpoint),
            ble: self.inner.ble.snapshot().0,
            enabled_services,
            capability_mask,
            route_mailboxes: lifecycle
                .run
                .as_ref()
                .map_or_else(Vec::new, |run| run.sessions.routes.active()),
        }
    }
}

impl EngineInner {
    fn reap_workers(lifecycle: &mut Lifecycle) {
        let Some(run) = lifecycle.run.as_mut() else {
            return;
        };
        let mut index = 0;
        while index < run.workers.len() {
            if run.workers[index].is_finished() {
                let worker = run.workers.swap_remove(index);
                lifecycle
                    .worker_ids
                    .retain(|id| *id != worker.thread().id());
                if worker.join().is_err() {
                    tracing::warn!("SDK 工作线程异常退出");
                }
            } else {
                index += 1;
            }
        }
    }

    fn spawn_worker(
        self: &Arc<Self>,
        generation: u64,
        name: &str,
        task: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        let mut lifecycle = self.lifecycle.lock().unwrap();
        ensure!(
            lifecycle.generation == generation && lifecycle.state == EngineState::Running,
            "引擎运行代次已经结束"
        );
        Self::reap_workers(&mut lifecycle);
        ensure!(
            lifecycle.worker_ids.len() < self.config.network.max_workers,
            "引擎工作任务容量已满"
        );
        let worker = std::thread::Builder::new().name(name.into()).spawn(task)?;
        lifecycle.worker_ids.push(worker.thread().id());
        lifecycle
            .run
            .as_mut()
            .expect("运行中存在代次")
            .workers
            .push(worker);
        Ok(())
    }
}

impl Drop for InterconnectEngine {
    fn drop(&mut self) {
        self.request_stop();
    }
}
