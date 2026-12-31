//! SDK 实例及运行代次所有者。宿主只选择驱动与业务契约。

use super::{
    config::EngineConfig,
    connection::{ConnectionTask, ConnectionWorker},
    context::{
        AuthenticatedTrust, ChannelDirection, ChannelSendError, MediumKind, StreamOpenHandle,
    },
    events::{EngineEvent, EventBus},
    error::{sdk_require, SdkError, SdkErrorCode, SdkResult},
    host_adapter::{HostAdapter, HostSnapshot},
    identity_provider::IdentityProvider,
    registry::{
        RpcChannelHandler, ServiceChannelKind, ServiceRegistry, ServiceSpec, StreamChannelHandler,
    },
};
use crate::{
    ble_proto::{BleRoles, BleSessionManager},
    discovery::mdns::ContinuityDiscovery,
    domain::discovery::DiscoveredDevice,
    driver_api::{
        wifi_p2p::{NoWifiP2pDriver, WifiP2pDriver},
        BleDriver, BleStatus, StopToken,
    },
    netbus::{
        peer::{PeerIdentity, ShortDeviceId},
        session_registry::{PluginRouteGuard, RoutePolicy, SessionHandle, SessionRegistration},
    },
    transport::p2p::P2pPolicy,
    util::lock_policy::CriticalMutex,
};
use anyhow::{ensure, Result};
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::time::Instant;
use tokio::sync::Notify;
mod ble;
mod authenticated;
pub(super) mod ble_extensions;
mod discovery_worker;
mod rpc;
mod stream;
mod wlan;
use wlan::WlanGeneration;
use authenticated::AuthenticatedGeneration;
#[cfg(test)]
mod tests;

/// 宿主注入的可选原生硬件驱动集合；缺失对应驱动时引擎仅降级相应介质能力。
#[derive(Clone, Default)]
pub struct DriverSet {
    pub ble: Option<Arc<dyn BleDriver>>,
    pub wifi_p2p: Option<Arc<dyn WifiP2pDriver>>,
}

pub use crate::domain::engine::EngineState;

struct Generation {
    stop: StopToken,
    identity_revision: u64,
    sessions: SessionHandle,
    discovery: Option<Arc<ContinuityDiscovery>>,
    authenticated: Option<Arc<AuthenticatedGeneration>>,
    wlan: Option<Arc<WlanGeneration>>,
    ble_endpoints: Arc<discovery_worker::BleEndpointCache>,
    topic_sequence: Arc<crate::message_center::TopicSequencer>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

/// 启动准备期独占未提交的资源。任何错误或宿主回调 panic 都先撤销准入、放开启动门闩，再回收工作线程。
struct StartRollback<'a> {
    engine: &'a InterconnectEngine,
    generation: u64,
    stop: StopToken,
    run: Option<Generation>,
    started: Option<tokio::sync::watch::Sender<bool>>,
    committed: bool,
}

impl Drop for StartRollback<'_> {
    fn drop(&mut self) {
        if self.committed { return; }
        self.stop.signal_stop();
        // 即使等待方尚未订阅停止信号，关闭启动门闩也保证其立即退出。
        drop(self.started.take());
        self.engine.cleanup_failed_start(self.generation, self.run.take());
    }
}

struct Lifecycle {
    state: EngineState,
    generation: u64,
    run: Option<Generation>,
    worker_ids: Vec<std::thread::ThreadId>,
    starting_stop: Option<StopToken>,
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
    ble_worker_notify: Arc<Notify>,
    ble_wake_seq: Arc<AtomicU64>,
    #[cfg(test)]
    discovery_wake_count: AtomicUsize,
    #[cfg(test)]
    ble_wake_count: AtomicUsize,
    host_snapshot: CriticalMutex<HostSnapshot>,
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
    /// 当前运行代次具有已注册且绑定到当前账号的本机认证身份。
    pub local_identity_ready: bool,
    /// 当前发现层已知设备列表；未运行时为空。
    pub peers: Vec<DiscoveredDevice>,
    /// 当前代次已完成协议身份认证的在线对端短标识列表。
    pub authenticated_peers: Vec<ShortDeviceId>,
    pub message_center_peers: Vec<super::MessageCenterPeer>,
    /// 当前代次内已认证线路交换的最近可展示属性，事件丢失后可以恢复。
    pub peer_metadata: Vec<super::PeerMetadataSnapshot>,
    /// 当前代次 WLAN KCP 监听地址；未管理 WLAN 或未启动时为 `None`。
    pub wlan_endpoint: Option<SocketAddr>,
    /// 当前认证代次可以从独立 UDP Socket 主动建立 WLAN 会话。
    pub wlan_connect_ready: bool,
    /// WLAN 监听不可用而其他介质仍运行时的诊断信息。
    pub wlan_listener_error: Option<String>,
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

/// 广播可能含本机地址，跳过自连项后继续检查其余端点。仅在端口重合时读取一次接口快照。
fn first_remote_wlan_endpoint(
    endpoints: impl IntoIterator<Item = SocketAddr>,
    bound: Option<SocketAddr>,
    interfaces: impl FnOnce() -> Vec<crate::sdk::host_adapter::LocalInterfaceInfo>,
) -> SdkResult<SocketAddr> {
    let mut endpoints = endpoints.into_iter().peekable();
    sdk_require!(endpoints.peek().is_some(), NotFound, "没有发现该对端的 WLAN 端点");
    let local = std::cell::LazyCell::new(interfaces);
    endpoints
        .find(|endpoint| {
            if bound.is_none_or(|addr| addr.port() != endpoint.port()) {
                return true;
            }
            !endpoint.ip().is_loopback()
                && !matches!(endpoint.ip(), std::net::IpAddr::V4(v4) if local.iter().any(|iface| iface.address == v4))
        })
        .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidArgument, "候选 WLAN 端点指向本机监听地址"))
}

impl InterconnectEngine {
    /// 使用空 `ServiceRegistry` 与默认 `RoutePolicy` 创建引擎实例，并校验目录、超时、队列和工作线程配置。
    pub fn new(
        config: EngineConfig,
        host: Arc<dyn HostAdapter>,
        identity: Arc<dyn IdentityProvider>,
        drivers: DriverSet,
    ) -> SdkResult<Self> {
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
    ) -> SdkResult<Self> {
        sdk_require!(
            !config.data_dir.as_os_str().is_empty(),
            InvalidArgument,
            "引擎数据目录不能为空"
        );
        sdk_require!(!config.shutdown_timeout.is_zero(), InvalidArgument, "引擎关闭超时不能为空");
        sdk_require!(
            config.queue_limits.messages > 0 && config.queue_limits.bytes > 0,
            InvalidArgument,
            "发送队列容量不能为空"
        );
        sdk_require!(
            config.network.max_workers >= 4 && !config.network.accept_timeout.is_zero(),
            InvalidArgument,
            "网络工作线程容量或监听周期无效"
        );
        let p2p_driver = drivers
            .wifi_p2p
            .clone()
            .unwrap_or_else(|| Arc::new(NoWifiP2pDriver));
        let p2p = Arc::new(P2pPolicy::new(p2p_driver, config.network.p2p_preference).with_host(host.clone()));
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
                ble_worker_notify: Arc::new(Notify::new()),
                ble_wake_seq: Arc::new(AtomicU64::new(0)),
                #[cfg(test)]
                discovery_wake_count: AtomicUsize::new(0),
                #[cfg(test)]
                ble_wake_count: AtomicUsize::new(0),
                host_snapshot: CriticalMutex::new(host_snapshot, "宿主身份快照"),
                lifecycle: Mutex::new(Lifecycle {
                    state: EngineState::Created,
                    generation: 0,
                    run: None,
                    worker_ids: Vec::new(),
                    starting_stop: None,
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
    ) -> SdkResult<()> {
        let lifecycle = self.inner.lock_lifecycle()?;
        sdk_require!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            InvalidState,
            "服务注册应在启动前完成"
        );
        self.inner.registry.register_rpc(spec, handler).map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))
    }

    /// 注册加密流逻辑服务；必须在引擎处于 `Created` 或 `Stopped` 状态时调用。
    pub fn register_stream(
        &self,
        spec: ServiceSpec,
        handler: Arc<dyn StreamChannelHandler>,
    ) -> SdkResult<()> {
        let lifecycle = self.inner.lock_lifecycle()?;
        sdk_require!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            InvalidState,
            "服务注册应在启动前完成"
        );
        self.inner.registry.register_stream(spec, handler).map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))
    }

    /// 注册主题消息处理器；必须在引擎处于 `Created` 或 `Stopped` 状态时调用。
    pub fn register_topic(
        &self,
        key: crate::message_center::TopicKey,
        handler: Arc<dyn crate::message_center::TopicHandler>,
    ) -> SdkResult<()> {
        let lifecycle = self.inner.lock_lifecycle()?;
        sdk_require!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            InvalidState,
            "主题注册应在启动前完成"
        );
        self.inner.topics.register(key, handler).map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))
    }

    /// 运行期切换指定主题的启用状态；禁用时会清理当前代次会话中尚未发送的该主题积压消息。
    pub fn set_topic_enabled(
        &self,
        key: &crate::message_center::TopicKey,
        enabled: bool,
    ) -> SdkResult<()> {
        self.inner.topics.set_enabled(key, enabled).map_err(|e| SdkError::at(SdkErrorCode::NotFound, e))?;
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
    ) -> SdkResult<()> {
        self.publish_topic_tracked(peer, key, base_data, extend_data).map(|_| ())
    }

    pub fn publish_topic_tracked(
        &self, peer: ShortDeviceId, key: crate::message_center::TopicKey,
        base_data: Vec<u8>, extend_data: Vec<u8>,
    ) -> SdkResult<super::DeliveryReceipt> {
        sdk_require!(self.inner.topics.is_enabled(&key), ServiceUnavailable, "Topic 未注册或已禁用");
        let (sessions, sequence) = {
            let lifecycle = self.inner.lock_lifecycle()?;
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?;
            (run.sessions.clone(), run.topic_sequence.next(key.clone())?)
        };
        let envelope = crate::message_center::TopicEnvelope {
            key,
            sequence,
            base_data,
            extend_data,
        };
        envelope.validate().map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))?;
        // 在进入有限队列之前验证实际发送格式与长度，不能将接收兼容上限作为发送能力。
        let local_id = self
            .inner
            .host_snapshot
            .lock()?
            .local_device
            .local_ble_short_id
            .to_string();
        envelope.encode_sync(&local_id, &[peer.to_string()]).map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))?;
        let receipt = sessions.enqueue_topic(peer, envelope).map_err(SdkError::from)?;
        self.inner.wake_ble_worker();
        Ok(receipt)
    }

    /// 对当前已认证对端广播主题；返回全量接受入队的对端数，不代表对端已完成业务处理。
    pub fn broadcast_topic(
        &self,
        key: crate::message_center::TopicKey,
        base_data: Vec<u8>,
        extend_data: Vec<u8>,
    ) -> SdkResult<usize> {
        self.broadcast_topic_tracked(key, base_data, extend_data).map(|receipts| receipts.len())
    }

    /// 每个实际接收邮箱拥有独立凭据；广播入队仍全有或全无。
    pub fn broadcast_topic_tracked(
        &self, key: crate::message_center::TopicKey, base_data: Vec<u8>, extend_data: Vec<u8>,
    ) -> SdkResult<Vec<(ShortDeviceId, super::DeliveryReceipt)>> {
        self.enqueue_topic_broadcast(None, key, base_data, extend_data, super::TopicAudience::All)
    }

    /// 将已准备好的业务内容排入其所属认证代次。SDK 独立分配线路 Topic 序号。
    pub fn broadcast_topic_for_generation(
        &self, generation: u64, topic: crate::message_center::TopicEnvelope, audience: super::TopicAudience,
    ) -> SdkResult<Vec<(ShortDeviceId, super::DeliveryReceipt)>> {
        self.enqueue_topic_broadcast(Some(generation), topic.key, topic.base_data, topic.extend_data, audience)
    }

    fn enqueue_topic_broadcast(
        &self, generation: Option<u64>, key: crate::message_center::TopicKey,
        base_data: Vec<u8>, extend_data: Vec<u8>, audience: super::TopicAudience,
    ) -> SdkResult<Vec<(ShortDeviceId, super::DeliveryReceipt)>> {
        let lifecycle = self.inner.lock_lifecycle()?;
        let run = lifecycle.run.as_ref()
            .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?;
        sdk_require!(!run.stop.is_stopped(), Disconnected, "Topic 所属代次已经撤销");
        sdk_require!(self.inner.topics.is_enabled(&key), ServiceUnavailable, "Topic 未注册或已禁用");
        let host = self.inner.host_snapshot.lock()?;
        if let Some(generation) = generation {
            sdk_require!(lifecycle.generation == generation && run.identity_revision == host.identity_revision, Disconnected, "Topic 所属身份代次已经撤销");
            sdk_require!(run.authenticated.as_ref().is_some_and(|auth| auth.is_usable()), AuthenticationFailed, "本机认证身份未就绪");
        }
        let sequence = run.topic_sequence.next(key.clone())?;
        let envelope = crate::message_center::TopicEnvelope {
            key,
            sequence,
            base_data,
            extend_data,
        };
        envelope.validate().map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))?;
        let local_id = host.local_device.local_ble_short_id.to_string();
        let receipts = run.sessions.broadcast_topic_to(&local_id, envelope, audience).map_err(SdkError::from)?;
        self.inner.wake_ble_worker();
        Ok(receipts)
    }

    /// 旧应用已生成历史兼容主题序列时的迁移入口，只接受当前明确绑定的物理会话代次。
    /// 原生引擎的业务发布应使用由引擎分配序列的 `broadcast_topic`。
    pub fn broadcast_prepared_topic(
        &self,
        generation: &SessionHandle,
        envelope: crate::message_center::TopicEnvelope,
    ) -> SdkResult<usize> {
        sdk_require!(
            !self.inner.owns_native_authentication(),
            NotSupported,
            "原生引擎由自身分配主题序列"
        );
        sdk_require!(
            self.inner.topics.is_enabled(&envelope.key),
            ServiceUnavailable,
            "Topic 未注册或已禁用"
        );
        envelope.validate().map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))?;
        let sessions = self
            .current_sessions()
            .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?;
        sdk_require!(
            sessions.same_generation(generation),
            Disconnected,
            "主题属于旧协议会话代次"
        );
        let local_id = self
            .inner
            .host_snapshot
            .lock()?
            .local_device
            .local_ble_short_id
            .to_string();
        let sent = sessions.broadcast_topic(&local_id, envelope).map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))?;
        self.inner.wake_ble_worker();
        Ok(sent)
    }

    /// 切换已注册服务的启用状态并同步刷新 WLAN mDNS 广播能力声明。
    ///
    /// 禁用服务会关闭该服务现有通道并触发 `EngineEvent::ServiceStatusChanged`。
    pub fn set_service_enabled(&self, service: &str, enabled: bool) -> SdkResult<()> {
        self.inner.registry.set_enabled(service, enabled).map_err(|e| SdkError::at(SdkErrorCode::NotFound, e))?;
        if !enabled {
            if let Some(sessions) = self.current_sessions() {
                sessions.close_service(service);
            }
        }
        self.refresh_authenticated_generation(&self.inner.host.snapshot())?;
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

    /// 订阅非阻塞引擎事件流，并在每次事件投递（含队列满触发溢出）时调用唤醒回调。
    pub fn subscribe_with_waker(
        &self,
        capacity: usize,
        on_event: Arc<dyn Fn() + Send + Sync>,
    ) -> std::sync::mpsc::Receiver<EngineEvent> {
        self.inner
            .events
            .subscribe_with_waker(capacity, Some(on_event))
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
    pub fn start(&self) -> SdkResult<()> {
        let mut lifecycle = self.inner.lock_lifecycle()?;
        if lifecycle.state == EngineState::Running {
            return Ok(());
        }
        sdk_require!(
            matches!(lifecycle.state, EngineState::Created | EngineState::Stopped),
            InvalidState,
            "引擎尚未停止"
        );
        lifecycle.generation = lifecycle
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("运行代次耗尽"))?;
        let generation = lifecycle.generation;
        let stop = StopToken::default();
        lifecycle.starting_stop = Some(stop.clone());
        lifecycle.worker_ids.push(std::thread::current().id());
        lifecycle.state = EngineState::Starting;
        self.publish_state(EngineState::Starting, generation);
        // 宿主回调和原生驱动准备可能阻塞；生命周期锁只用于状态切换与代次提交。
        drop(lifecycle);
        let mut rollback = StartRollback { engine: self, generation, stop: stop.clone(), run: None, started: None, committed: false };
        let supplied = self.inner.host.snapshot();
        stop.check()?;
        let snapshot = {
            let mut current = self.inner.host_snapshot.lock()?;
            if supplied.revision >= current.revision { *current = supplied; }
            current.clone()
        };
        let authenticated = AuthenticatedGeneration::prepare(&self.inner, &snapshot, &stop)?;
        let (wlan, listener) = match WlanGeneration::prepare(&self.inner, &snapshot, &stop, authenticated.clone())? {
            Some((wlan, listener)) => (Some(wlan), listener),
            None => (None, None),
        };
        rollback.run = Some(Generation {
            stop: stop.clone(), identity_revision: snapshot.identity_revision,
            sessions: self.new_sessions(), discovery: None, authenticated, wlan,
            ble_endpoints: Arc::new(discovery_worker::BleEndpointCache::default()),
            topic_sequence: Arc::new(crate::message_center::TopicSequencer::default()), workers: Vec::new(),
        });
        let run = rollback.run.as_mut().expect("启动代次已准备");
        let discovery = Arc::new(if self.inner.config.network.discovery_enabled {
            ContinuityDiscovery::new(self.inner.p2p.clone(), self.inner.host.clone())?
        } else {
            ContinuityDiscovery::passive(self.inner.p2p.clone(), self.inner.host.clone())
        });
        run.discovery = Some(discovery.clone());
        if self.inner.config.network.discovery_enabled { discovery.start_browsing()?; }
        stop.check()?;
        let ble_prepared = self.inner.prepare_ble(generation, &snapshot, &stop)?;
        if let Some(error) = run.wlan.as_ref().and_then(|wlan| wlan.listener_error.as_ref()) {
            if !ble_prepared.as_ref().is_some_and(|prepared| prepared.usable) {
                return Err(SdkError::new(SdkErrorCode::Transport, format!("WLAN 监听失败且无可用 BLE 角色：{error}")));
            }
        }
        stop.check()?;
        rollback.started = Some(tokio::sync::watch::channel(false).0);
        let started = rollback.started.as_ref().unwrap();
        let (ble_observer, ble_inbound) = ble_prepared.map_or((None, None), |prepared| (prepared.observer, prepared.inbound));
        if self.inner.config.network.discovery_enabled || ble_observer.is_some() {
            let stop = run.stop.clone();
            let inner = self.inner.clone();
            let ble_endpoints = run.ble_endpoints.clone();
            let ready = started.subscribe();
            run.workers.push(std::thread::Builder::new().name("interconnect-discovery".into()).spawn(move || {
                if wait_for_start(ready, &stop) { inner.run_discovery_worker(discovery, stop, ble_observer, ble_endpoints, generation); }
            })?);
        }
        if let Some(inbound) = ble_inbound {
            let inner = self.inner.clone();
            let stop = run.stop.clone();
            let sessions = run.sessions.clone();
            let authenticated = run.authenticated.clone();
            let ready = started.subscribe();
            let initial_revision = snapshot.revision;
            let identity_revision = snapshot.identity_revision;
            run.workers.push(std::thread::Builder::new().name("interconnect-ble".into()).spawn(move || {
                if wait_for_start(ready, &stop) {
                    inner.run_ble_worker(generation, stop, inbound, sessions, authenticated, initial_revision, identity_revision);
                }
            })?);
        }
        if let Some(listener) = listener {
            let stop = run.stop.clone();
            let wlan = run.wlan.as_ref().expect("监听器有认证上下文").clone();
            let inner = self.inner.clone();
            let ready = started.subscribe();
            run.workers.push(std::thread::Builder::new().name("interconnect-wlan-listener".into()).spawn(move || {
                if wait_for_start(ready, &stop) { inner.run_wlan_listener(generation, wlan, stop, listener); }
            })?);
        }
        // Starting 期间的普通宿主属性更新没有已提交代次可刷新；提交前补齐最新版本。
        let mut prepared_revision = snapshot.revision;
        loop {
            stop.check()?;
            let latest = self.inner.host_snapshot.lock()?.clone();
            if latest.identity_revision != snapshot.identity_revision {
                return Err(SdkError::new(SdkErrorCode::Cancelled, "启动期间身份已变更"));
            }
            if latest.revision != prepared_revision {
                if let Some(wlan) = &run.wlan { wlan.refresh(&self.inner, &latest, &stop)?; }
                else if let Some(authenticated) = &run.authenticated {
                    let info = authenticated.build_info(&self.inner, &latest, None)?;
                    authenticated.publish_info(info, &stop)?;
                }
                prepared_revision = latest.revision;
            }
            let mut lifecycle = self.inner.lock_lifecycle()?;
            let host = self.inner.host_snapshot.lock()?;
            if lifecycle.state != EngineState::Starting || stop.is_stopped() {
                return Err(SdkError::new(SdkErrorCode::Cancelled, "引擎启动已取消"));
            }
            if host.revision != prepared_revision { continue; }
            lifecycle.starting_stop = None;
            lifecycle.worker_ids = run.workers.iter().map(|worker| worker.thread().id()).collect();
            lifecycle.run = rollback.run.take();
            lifecycle.state = EngineState::Running;
            rollback.committed = true;
            self.publish_state(EngineState::Running, generation);
            started.send_replace(true);
            return Ok(());
        }
    }

    fn cleanup_failed_start(&self, generation: u64, run: Option<Generation>) {
        // 清理期间单项原生资源回收 panic 不能阻止其他资源释放或生命周期归位。
        let cleanup = |name: &'static str, action: &mut dyn FnMut()| {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(action)).is_err() {
                tracing::error!(resource = name, "启动失败后资源清理异常");
            }
        };
        let mut run = run;
        if let Some(run) = run.as_mut() {
            cleanup("停止令牌", &mut || run.stop.request_stop());
            cleanup("会话", &mut || run.sessions.invalidate());
            if let Some(wlan) = run.wlan.take() { cleanup("WLAN", &mut || wlan.stop()); }
            if let Some(discovery) = run.discovery.take() { cleanup("发现", &mut || discovery.shutdown()); }
        }
        cleanup("BLE 扩展", &mut || self.inner.ble_extensions.finish(generation));
        cleanup("BLE 角色", &mut || {
            if let Some(roles) = self.inner.ble.abort_start(generation) { crate::util::async_rt::block_on(roles.stop()); }
        });
        if let Some(run) = run { for worker in run.workers { let _ = worker.join(); } }
        let Ok(mut lifecycle) = self.inner.lifecycle.lock() else {
            tracing::error!(generation, "引擎生命周期锁已毒化，无法归位启动失败状态");
            self.inner.stopped.notify_all();
            return;
        };
        if lifecycle.generation != generation { return; }
        lifecycle.starting_stop = None;
        lifecycle.worker_ids.clear();
        lifecycle.state = EngineState::Stopped;
        self.inner.stopped.notify_all();
        cleanup("停止事件", &mut || self.publish_state(EngineState::Stopped, generation));
    }

    /// 返回当前运行代次的设备发现实例；未启动或已停止时为 `None`。
    pub fn discovery(&self) -> Option<Arc<ContinuityDiscovery>> {
        self.inner
            .lifecycle
            .lock()
            .ok()?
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
                .ok()?
                .run
                .as_ref()?
                .sessions
                .clone(),
        )
    }

    /// 应用旧认证状态机迁移专用。原生 Engine 不向宿主交出可写的认证注册表。
    #[doc(hidden)]
    pub fn sessions(&self) -> Option<SessionHandle> {
        if self.inner.owns_native_authentication() {
            None
        } else {
            self.current_sessions()
        }
    }

    /// 仅供仍在迁移的 WLAN 监听重启路径：旧传输邮箱永久失效，发现实例保持当前代次。
    pub fn restart_transport_sessions(&self) -> SdkResult<SessionHandle> {
        sdk_require!(
            !self.inner.owns_native_authentication(),
            NotSupported,
            "原生引擎不允许外部替换认证会话"
        );
        let mut lifecycle = self.inner.lock_lifecycle()?;
        sdk_require!(lifecycle.state == EngineState::Running, InvalidState, "引擎未运行");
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
                .ok()?
                .run
                .as_ref()?
                .stop
                .clone(),
        )
    }

    /// 专用同账号协议复用当前代次的本机身份与已发布设备信息，调用方须继续检查所属停止令牌。
    pub fn local_authenticated_identity(&self, identity_revision: u64)
        -> Option<(crate::identity::cert_enrol::DeviceIdentity, crate::wire::sync_frame::TrustedDeviceInfoFrame)> {
        let lifecycle = self.inner.lifecycle.lock().ok()?;
        let run = lifecycle.run.as_ref()?;
        let host = self.inner.host_snapshot.lock().ok()?;
        if run.stop.is_stopped() || run.identity_revision != identity_revision || host.identity_revision != identity_revision {
            return None;
        }
        let auth = run.authenticated.as_ref().filter(|auth| auth.is_usable())?;
        let info = auth.published.lock().ok()?.1.clone();
        Some((auth.identity.clone(), info))
    }

    /// 主动建立认证的 WLAN 连接；返回独立任务，事件仅作为状态变更通知。
    pub fn connect_endpoint(&self, endpoint: SocketAddr) -> SdkResult<ConnectionTask> {
        self.connect_expected_endpoints([endpoint], None)
    }

    /// 选择当前发现实例中的端点。账号哈希仅作发现初筛，随后仍执行证书认证。
    pub fn connect_peer(&self, peer: ShortDeviceId) -> SdkResult<ConnectionTask> {
        let discovery = self
            .discovery()
            .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "发现服务未运行"))?;
        let account = self
            .inner
            .host
            .snapshot()
            .account
            .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "本机账号未就绪"))?;
        let interfaces = self.inner.host.local_interfaces();
        let endpoints = discovery
            .get_discovered()
            .into_iter()
            .filter(|candidate| {
                ShortDeviceId::from_legacy(&candidate.device_id) == Some(peer)
                    && candidate.matches_account_hash(account.account_hash)
            })
            .flat_map(|candidate| candidate.kcp_socket_addresses())
            .filter(|addr| crate::transport::p2p::is_on_active_local_subnet(*addr, &interfaces));
        self.connect_expected_endpoints(endpoints, Some(peer))
    }

    /// 初次发现时设备广播标识未被证书认证。仅用它选择候选地址，最终路由以实际验证的证书为准。
    pub fn connect_discovered_peer(&self, advertised_id: &str) -> SdkResult<ConnectionTask> {
        self.connect_discovered_peer_with_pin(advertised_id, None)
    }

    /// 宿主可为已认证过的发现别名提供证书短 ID 约束；发现标识本身不构成该约束。
    pub fn connect_discovered_peer_with_pin(&self, advertised_id: &str, expected: Option<ShortDeviceId>) -> SdkResult<ConnectionTask> {
        let discovery = self.discovery().ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "发现服务未运行"))?;
        let account = self.inner.host_snapshot.lock()?.account.clone().ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "本机账号未就绪"))?;
        let interfaces = self.inner.host.local_interfaces();
        let endpoints = discovery
            .get_discovered()
            .into_iter()
            .filter(|candidate| {
                crate::netbus::peer::same_discovery_id(&candidate.device_id, advertised_id)
                    && candidate.matches_account_hash(account.account_hash)
            })
            .flat_map(|candidate| candidate.kcp_socket_addresses())
            .filter(|addr| crate::transport::p2p::is_on_active_local_subnet(*addr, &interfaces));
        self.connect_expected_endpoints(endpoints, expected)
    }

    /// 已知可信对端的缓存端点仅用于拨号，认证时仍要求证书匹配所提供的短 ID。
    pub fn connect_verified_endpoint(&self, peer: ShortDeviceId, endpoint: SocketAddr) -> SdkResult<ConnectionTask> {
        sdk_require!(endpoint.is_ipv4() && endpoint.port() != 0, InvalidArgument, "无效 WLAN 候选端点");
        self.connect_expected_endpoints([endpoint], Some(peer))
    }

    /// 返回当前账号发现过滤通过且尚未过期的原生 BLE 端点。认证必须随后由协议完成。
    pub fn discovered_ble_endpoint(
        &self,
        peer: ShortDeviceId,
    ) -> Option<crate::driver_api::BleEndpoint> {
        let lifecycle = self.inner.lifecycle.lock().ok()?;
        let run = lifecycle.run.as_ref()?;
        let account_hash = self
            .inner
            .host_snapshot
            .lock()
            .ok()?
            .account
            .as_ref()?
            .account_hash;
        run.ble_endpoints.get(peer, account_hash)
    }

    /// 主动连接当前发现实例中的 BLE 候选，随后完成证书或可信 D2D 认证及 MessageCenter 握手。
    pub fn connect_ble_peer(&self, peer: ShortDeviceId) -> SdkResult<ConnectionTask> {
        let endpoint = self
            .discovered_ble_endpoint(peer)
            .ok_or_else(|| SdkError::new(SdkErrorCode::NotFound, "没有发现该对端的 BLE 端点"))?;
        self.connect_ble_endpoint(endpoint, Some(peer))
    }

    /// 只接受当前 BLE 驱动签发的端点；成功表示认证任务已调度，不代表物理连接成功或对端已获信任。
    pub fn connect_ble_endpoint(
        &self,
        endpoint: crate::driver_api::BleEndpoint,
        expected: Option<ShortDeviceId>,
    ) -> SdkResult<ConnectionTask> {
        let (generation, stop, sessions, authenticated, manager) = {
            let lifecycle = self.inner.lock_lifecycle()?;
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?;
            let authenticated = run
                .authenticated
                .as_ref()
                .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "BLE 认证身份尚未就绪"))?
                .clone();
            let manager = self
                .inner
                .ble
                .link()
                .ok_or_else(|| SdkError::new(SdkErrorCode::NotSupported, "BLE 中心角色未就绪"))?;
            sdk_require!(
                manager.remember_endpoint(endpoint.clone()),
                InvalidArgument,
                "BLE 端点不属于当前驱动或运行代次"
            );
            (
                lifecycle.generation,
                run.stop.clone(),
                run.sessions.clone(),
                authenticated,
                manager,
            )
        };
        let task = ConnectionTask::new(generation, MediumKind::Ble, &stop);
        let worker = ConnectionWorker(task.clone());
        let inner = self.inner.clone();
        self.inner
            .spawn_worker(generation, "interconnect-ble-connect", move || {
                let started = Instant::now();
                let stop = worker.0.stop_token();
                let log_stop = stop.clone();
                let result = inner.run_ble_central(
                    generation, stop, sessions, authenticated, manager, endpoint, expected, &worker.0,
                );
                worker.0.finish(&result);
                if let Err(error) = result {
                    let elapsed_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let (code, status) = crate::errors::SdkError::session_diagnostics(&error);
                    if log_stop.is_stopped() {
                        if let Some(status) = status {
                            tracing::debug!(code, status, elapsed_ms, error = %format!("{error:#}"), "BLE 主动会话结束");
                        } else {
                            tracing::debug!(code, elapsed_ms, error = %format!("{error:#}"), "BLE 主动会话结束");
                        }
                    } else if let Some(status) = status {
                        tracing::info!(code, status, elapsed_ms, error = %format!("{error:#}"), "BLE 主动会话结束");
                    } else {
                        tracing::info!(code, elapsed_ms, error = %format!("{error:#}"), "BLE 主动会话结束");
                    }
                }
            }).map_err(SdkError::from)?;
        Ok(task)
    }

    fn connect_expected_endpoints(
        &self,
        endpoints: impl IntoIterator<Item = SocketAddr>,
        expected: Option<ShortDeviceId>,
    ) -> SdkResult<ConnectionTask> {
        let (generation, wlan, stop) = {
            let lifecycle = self.inner.lock_lifecycle()?;
            let run = lifecycle
                .run
                .as_ref()
                .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?;
            sdk_require!(run.identity_revision == self.inner.host_snapshot.lock()?.identity_revision,
                Disconnected, "WLAN 主动认证所属代次已撤销");
            let wlan = run
                .wlan
                .as_ref()
                .filter(|wlan| !run.stop.is_stopped() && wlan.auth.is_usable())
                .ok_or_else(|| SdkError::new(SdkErrorCode::ServiceUnavailable, "WLAN 主动认证尚未就绪"))?
                .clone();
            (lifecycle.generation, wlan, run.stop.clone())
        };
        sdk_require!(
            !expected.is_some_and(|exp| ShortDeviceId::from_cert_did(&wlan.auth.identity.did) == Some(exp)),
            InvalidArgument,
            "不能主动连接本机身份"
        );
        let endpoint = first_remote_wlan_endpoint(endpoints, wlan.endpoint, || self.inner.host.local_interfaces())?;
        let task = ConnectionTask::new(generation, MediumKind::Wlan, &stop);
        let worker = ConnectionWorker(task.clone());
        let inner = self.inner.clone();
        self.inner
            .spawn_worker(generation, "interconnect-wlan-connect", move || {
                let started = Instant::now();
                let stop = worker.0.stop_token();
                let log_stop = stop.clone();
                let result =
                    wlan.connect(&inner, &stop, endpoint, expected, &worker.0)
                        .and_then(|connection| {
                            inner.run_wlan_peer(generation, wlan, stop, connection, expected, Some(&worker.0))
                        });
                worker.0.finish(&result);
                if let Err(error) = result {
                    let elapsed_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let (code, status) = crate::errors::SdkError::session_diagnostics(&error);
                    if log_stop.is_stopped() {
                        if let Some(status) = status {
                            tracing::debug!(code, status, elapsed_ms, error = %format!("{error:#}"), "WLAN 主动会话结束");
                        } else {
                            tracing::debug!(code, elapsed_ms, error = %format!("{error:#}"), "WLAN 主动会话结束");
                        }
                    } else if let Some(status) = status {
                        tracing::warn!(code, status, elapsed_ms, error = %format!("{error:#}"), "WLAN 主动会话结束");
                    } else {
                        tracing::warn!(code, elapsed_ms, error = %format!("{error:#}"), "WLAN 主动会话结束");
                    }
                }
            }).map_err(SdkError::from)?;
        Ok(task)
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

    /// 复用已有 RPC 通道发送载荷，或按指定线路信任值开通新 RPC 通道。
    pub fn send_or_open_with_trust(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> std::result::Result<(), ChannelSendError> {
        let Some(routes) = self.routing_handle() else {
            return Err(ChannelSendError::Closed(payload));
        };
        routes.send_or_open_with_trust(peer, service, payload, wire_trust)
    }

    /// 返回本次请求的交付凭据，成功仅表示队列接收。
    pub fn send_or_open_tracked(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> std::result::Result<(super::ChannelSender, super::DeliveryReceipt), ChannelSendError> {
        let Some(routes) = self.routing_handle() else {
            return Err(ChannelSendError::Closed(payload));
        };
        routes.send_or_open_with_receipt(peer, service, payload, wire_trust)
    }

    /// 请求向已认证对端建立加密流通道。
    ///
    /// 仅接受已注册且启用的 `Stream` 服务；成功返回取消句柄表示协商请求已入队，
    /// 建链完成后加密流将交付给已注册的 `StreamChannelHandler::on_stream`。
    pub fn open_stream_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
    ) -> SdkResult<StreamOpenHandle> {
        self.open_stream_channel_with_trust(peer, service, None)
    }

    /// 不携带占位业务数据地开通新 RPC 路由，线路信任值须由服务明确登记。
    pub fn open_rpc_channel(&self, peer: ShortDeviceId, service: &str, initial_payload: Option<Vec<u8>>, wire_trust: Option<u32>) -> SdkResult<super::ChannelSender> {
        self.routing_handle().ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?
            .open_rpc_channel(peer, service, initial_payload, wire_trust)
    }

    pub fn open_stream_channel_with_trust(&self, peer: ShortDeviceId, service: &str, wire_trust: Option<u32>) -> SdkResult<StreamOpenHandle> {
        self.routing_handle().ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?
            .open_stream_channel_with_trust(peer, service, wire_trust)
    }

    /// 现有物理认证状态机的迁移入口；只允许已验证身份进入当前代次的注册表。
    pub fn register_authenticated_peer(&self, peer: &PeerIdentity) -> SdkResult<SessionRegistration> {
        sdk_require!(
            !self.inner.owns_native_authentication(),
            NotSupported,
            "原生引擎仅通过协议认证注册对端"
        );
        let sessions = self
            .sessions()
            .ok_or_else(|| SdkError::new(SdkErrorCode::InvalidState, "引擎未运行"))?;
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
    ) -> SdkResult<()> {
        sdk_require!(
            !self.inner.owns_native_authentication(),
            NotSupported,
            "原生引擎仅接受自身协商的业务通道"
        );
        self.inner.attach_authenticated_rpc_connection(
            connection, peer, service, direction, medium, trust, route, None, None,
        ).map_err(SdkError::from)
    }

    /// 发起非阻塞停止信号，并在后台线程中异步完成资源与工作线程回收。
    ///
    /// 与 [`Self::stop`] 的区别：业务 Handler 或工作线程内部可安全调用本方法而不触发自等待死锁；
    /// 若在 `Created` 状态调用则直接迁移为 `Stopped`；启动期间请求停止，由启动线程负责回收准备资源。
    pub fn request_stop(&self) {
        let (run, generation, roles) = {
            let Ok(mut lifecycle) = self.inner.lifecycle.lock() else {
                tracing::error!("引擎生命周期锁已毒化，无法执行停止状态迁移");
                return;
            };
            if lifecycle.state == EngineState::Created {
                lifecycle.state = EngineState::Stopped;
                self.publish_state(EngineState::Stopped, lifecycle.generation);
                return;
            }
            if lifecycle.state == EngineState::Starting {
                if let Some(stop) = &lifecycle.starting_stop { stop.signal_stop(); }
                lifecycle.state = EngineState::Stopping;
                self.publish_state(EngineState::Stopping, lifecycle.generation);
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
            let Ok(mut lifecycle) = inner.lifecycle.lock() else {
                tracing::error!(generation, "引擎生命周期锁已毒化，无法标记停止完成");
                inner.stopped.notify_all();
                return;
            };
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
    /// - 在多线程 Tokio worker 线程上调用时，自动通过 `async_rt::run_blocking`（`block_in_place`）刷出本 worker 的 `lifo_slot`，
    ///   避免 `Condvar` 阻塞等待饿死 `roles.stop()` 依赖的同运行时异步清理任务。
    /// - 等待超时后返回错误且状态保持为 `Stopping`；后续再次调用将继续观察同一清理过程，不会启动重复清理。
    pub fn stop(&self) -> SdkResult<()> {
        crate::util::async_rt::run_blocking(|| {
            self.request_stop();
            let deadline = Instant::now() + self.inner.config.shutdown_timeout;
            let mut lifecycle = self.inner.lock_lifecycle()?;
            sdk_require!(
                !lifecycle.worker_ids.contains(&std::thread::current().id()),
                InvalidState,
                "引擎工作线程不能等待自身停止"
            );
            while lifecycle.state == EngineState::Stopping {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or_else(|| SdkError::new(SdkErrorCode::Timeout, "引擎关闭超时，资源仍在释放"))?;
                let (next, timed) = self
                    .inner
                    .stopped
                    .wait_timeout(lifecycle, remaining)
                    .map_err(|_| SdkError::new(SdkErrorCode::Internal, "引擎生命周期条件变量等待期间锁已毒化"))?;
                lifecycle = next;
                if timed.timed_out() && lifecycle.state == EngineState::Stopping {
                    return Err(SdkError::new(SdkErrorCode::Timeout, "引擎关闭超时，资源仍在释放"));
                }
            }
            Ok(())
        })
    }

    /// 拉取最新 `HostSnapshot` 并校验版本单调性与字段变更一致性。
    ///
    /// - 仅普通字段变更（`revision` 递增）时刷新本地发现广播。
    /// - SDK 管理任一原生认证介质时，身份版本递增即撤销当前代次的旧认证会话。
    /// - 若违反 `HostSnapshot` 版本契约则返回错误；涉及身份冲突时同样强制请求停止。
    pub fn notify_host_changed(&self) -> SdkResult<()> {
        let next = self.inner.host.snapshot();
        let transition = {
            let mut current = self.inner.host_snapshot.lock()?;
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
                return Err(SdkError::new(SdkErrorCode::InvalidArgument, "宿主快照字段变化与版本代次不一致"));
            }
        };
        if identity_changed && self.inner.owns_native_authentication() {
            self.request_stop();
        } else if changed {
            self.refresh_authenticated_generation(&next)?;
        }
        if identity_changed {
            self.inner.events.publish(EngineEvent::IdentityChanged {
                revision: next.revision,
                identity_revision: next.identity_revision,
            });
        }
        Ok(())
    }

    fn refresh_authenticated_generation(&self, snapshot: &HostSnapshot) -> SdkResult<()> {
        let refresh = {
            let lifecycle = self.inner.lock_lifecycle()?;
            lifecycle.run.as_ref().map(|run| (run.authenticated.clone(), run.wlan.clone(), run.stop.clone()))
        };
        if let Some((authenticated, wlan, stop)) = refresh {
            if let Some(wlan) = wlan {
                wlan.refresh(&self.inner, snapshot, &stop)?;
            } else if let Some(authenticated) = authenticated {
                let info = authenticated.build_info(&self.inner, snapshot, None)?;
                authenticated.publish_info(info, &stop)?;
            }
        }
        self.inner.wake_ble_worker();
        Ok(())
    }

    /// 采集当前引擎状态、运行代次、发现对端、已认证会话及驱动状态的一致快照。
    pub fn snapshot(&self) -> EngineSnapshot {
        let enabled_services = self.inner.registry.specifications();
        let capability_mask = enabled_services
            .iter()
            .fold(0, |mask, spec| mask | spec.capability_mask);
        let (Ok(lifecycle), Ok(host)) = (self.inner.lifecycle.lock(), self.inner.host_snapshot.lock()) else {
            tracing::error!("引擎生命周期或宿主快照锁已毒化，返回降级停止快照");
            return EngineSnapshot {
                state: EngineState::Stopped,
                generation: 0,
                host_revision: 0,
                identity_revision: 0,
                local_identity_ready: false,
                peers: Vec::new(),
                authenticated_peers: Vec::new(),
                message_center_peers: Vec::new(),
                peer_metadata: Vec::new(),
                wlan_endpoint: None,
                wlan_connect_ready: false,
                wlan_listener_error: Some("引擎内部状态锁已毒化".into()),
                ble: self.inner.ble.snapshot().0,
                enabled_services,
                capability_mask,
                route_mailboxes: Vec::new(),
            };
        };
        EngineSnapshot {
            state: lifecycle.state,
            generation: lifecycle.generation,
            host_revision: host.revision,
            identity_revision: host.identity_revision,
            local_identity_ready: lifecycle.run.as_ref().is_some_and(|run| !run.stop.is_stopped()
                && run.identity_revision == host.identity_revision
                && run.authenticated.as_ref().is_some_and(|auth| auth.is_usable())),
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
                .and_then(|wlan| wlan.endpoint),
            wlan_connect_ready: lifecycle.run.as_ref().is_some_and(|run| !run.stop.is_stopped()
                && run.identity_revision == host.identity_revision
                && run.wlan.as_ref().is_some_and(|wlan| wlan.auth.is_usable())),
            wlan_listener_error: lifecycle.run.as_ref().and_then(|run| run.wlan.as_ref()).and_then(|wlan| wlan.listener_error.clone()),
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
    /// 递增 BLE 工作线程唤醒序号并通知等待方，用于宿主快照、A2 广播载荷与主题出队变更的即时驱动。
    pub(super) fn wake_ble_worker(&self) {
        self.ble_wake_seq.fetch_add(1, Ordering::Release);
        self.ble_worker_notify.notify_waiters();
    }

    pub(super) fn lock_lifecycle(&self) -> Result<std::sync::MutexGuard<'_, Lifecycle>> {
        self.lifecycle
            .lock()
            .map_err(|_| anyhow::anyhow!("状态锁已毒化，拒绝操作：引擎生命周期"))
    }

    /// 原生 BLE 即使未启用 WLAN，也不得向宿主暴露可写认证表。
    fn owns_native_authentication(&self) -> bool {
        self.config.network.manage_wlan || self.drivers.ble.is_some() || self.ble_extensions.driver_factory().is_some()
    }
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
        let mut lifecycle = self.lock_lifecycle()?;
        ensure!(
            lifecycle.generation == generation && lifecycle.state == EngineState::Running,
            SdkError::new(SdkErrorCode::Disconnected, "引擎运行代次已经结束")
        );
        Self::reap_workers(&mut lifecycle);
        ensure!(
            lifecycle.worker_ids.len() < self.config.network.max_workers,
            SdkError::new(SdkErrorCode::Backpressure, "引擎工作任务容量已满")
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

fn wait_for_start(mut ready: tokio::sync::watch::Receiver<bool>, stop: &StopToken) -> bool {
    crate::util::async_rt::block_on_borrowed(async {
        tokio::select! {
            biased;
            _ = stop.cancelled() => false,
            result = ready.wait_for(|started| *started) => result.is_ok() && !stop.is_stopped(),
        }
    })
}

impl Drop for InterconnectEngine {
    fn drop(&mut self) {
        self.request_stop();
    }
}
