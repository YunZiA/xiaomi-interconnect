//! 插件出站队列只投递给已注册的、同设备同服务的通道。

use crate::util::lock_policy::LatchMutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use crate::netbus::peer::{canonical_peer_key, PeerIdentity, ShortDeviceId};
use super::channel_mailbox::{ChannelMailbox, Mailbox, RouteKey, RouteSlot};
use crate::delivery::{ClaimedDelivery, DeliveryReceipt, PendingDelivery};
use crate::domain::channel::{ChannelSnapshot, ChannelState, CloseReason};
use std::time::Duration;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

/// 路由兼容策略由业务装配，而不是在 Core 按小米业务名称硬编码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLimits {
    pub messages: usize,
    pub bytes: usize,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            messages: 256,
            bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Default)]
pub struct RoutePolicy {
    aliases: HashMap<String, String>,
    auto_open: HashSet<String>,
    limits: QueueLimits,
}

impl RoutePolicy {
    pub fn new(aliases: &[(&str, &str)], auto_open: &[&str]) -> Self {
        Self {
            aliases: aliases
                .iter()
                .map(|(name, canonical)| ((*name).into(), (*canonical).into()))
                .collect(),
            auto_open: auto_open.iter().map(|name| (*name).into()).collect(),
            limits: QueueLimits::default(),
        }
    }

    pub fn with_limits(mut self, limits: QueueLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn add_rpc_service(&mut self, canonical: &str, aliases: &[String]) {
        let key = self.key(canonical);
        self.auto_open.insert(key.clone());
        for alias in aliases {
            let bare = alias.rsplit(':').next().unwrap_or(alias);
            if bare != key {
                self.aliases.insert(bare.into(), key.clone());
            }
        }
    }

    pub fn key(&self, service: &str) -> String {
        let bare = service.rsplit(':').next().unwrap_or(service);
        self.aliases
            .get(bare)
            .cloned()
            .unwrap_or_else(|| bare.to_string())
    }
}

pub use super::channel_mailbox::ChannelLeaseId;

pub use crate::domain::failure::ChannelSendError;
pub(crate) use crate::domain::failure::RouteRequestError;

#[derive(Clone)]
pub struct PluginRoutes {
    routes: Arc<LatchMutex<HashMap<RouteKey, Mailbox>>>,
    active: Arc<AtomicBool>,
    policy: Arc<RoutePolicy>,
}

/// 通道线程持有的注册凭据。旧通道退出不得注销替换它的新通道。
pub struct PluginRouteGuard {
    registry: PluginRoutes,
    key: RouteKey,
    mailbox: Mailbox,
}

/// 发送句柄绑定具体邮箱和运行代次。替换通道后旧句柄不能再投递。
#[derive(Clone)]
pub struct ChannelSender {
    registry: PluginRoutes,
    key: RouteKey,
    mailbox: Mailbox,
}

impl ChannelSender {
    pub fn lease_id(&self) -> ChannelLeaseId {
        ChannelLeaseId::new(&self.mailbox, &self.registry.routes)
    }

    pub fn snapshot(&self) -> ChannelSnapshot { self.mailbox.snapshot() }

    /// 等待数据工作者就绪或租约终止；超时返回当前快照，不隐式关闭。
    pub fn wait_open(&self, timeout: Duration) -> ChannelSnapshot { self.mailbox.wait_open(timeout) }

    pub fn wait_for_change(&self, revision: u64, timeout: Duration) -> ChannelSnapshot {
        self.mailbox.wait_for_change(revision, timeout)
    }

    /// 比较实际邮箱与运行代次，而非仅比较可重复使用的对端和服务名。
    pub(crate) fn same_lease(&self, other: &Self) -> bool {
        self.key == other.key
            && Arc::ptr_eq(&self.registry.routes, &other.registry.routes)
            && Arc::ptr_eq(&self.mailbox, &other.mailbox)
    }

    pub(crate) fn matches(&self, peer: ShortDeviceId, service: &str) -> bool {
        self.key.0 == peer.to_string() && self.key.1 == self.registry.policy.key(service)
    }

    pub fn is_open(&self) -> bool {
        self.registry.is_active()
            && self.registry.routes.with(|routes| {
                routes.get(&self.key).is_some_and(|current| {
                    Arc::ptr_eq(current, &self.mailbox) && !current.snapshot().state.is_terminal()
                })
            })
    }

    /// 当前租约是否曾实际进入已准入的数据工作线程。与邮箱入队和控制面应答不同，
    /// 该状态在关闭后仍可查询，也不依赖可能丢失的事件通知。
    pub fn was_established(&self) -> bool {
        self.snapshot().was_established
    }

    /// 旧租约中的待发送消息是否已转交给替换它的同对端、同服务通道。
    pub fn was_handed_off(&self) -> bool {
        self.snapshot().was_handed_off
    }

    /// 成功只代表字节已进入该通道的有限队列。失败时返回原始载荷。
    pub fn send(&self, payload: Vec<u8>) -> Result<(), ChannelSendError> {
        self.send_tracked(payload).map(|_| ())
    }

    /// 入队成功只表示请求可被领取，实际传输结果由独立凭据报告。
    pub fn send_tracked(&self, payload: Vec<u8>) -> Result<DeliveryReceipt, ChannelSendError> {
        self.enqueue_tracked(payload, true)
    }

    /// 投递只能在本租约完成的应答。未领取时租约被替换，载荷作未发送结算，不迁移。
    pub fn send_lease_bound(&self, payload: Vec<u8>) -> Result<DeliveryReceipt, ChannelSendError> {
        self.enqueue_tracked(payload, false)
    }

    fn enqueue_tracked(&self, payload: Vec<u8>, allow_handoff: bool) -> Result<DeliveryReceipt, ChannelSendError> {
        self.registry.routes.with(|routes| {
            if !self.registry.is_active()
                || !routes
                    .get(&self.key)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox))
            {
                return Err(ChannelSendError::Closed(payload));
            }
            self.mailbox
                .push_with_handoff(self.registry.policy.limits, payload, allow_handoff)
        })
    }

    pub fn close(&self) {
        self.close_with_reason(CloseReason::LocalClosed);
    }

    pub(crate) fn close_with_reason(&self, reason: CloseReason) {
        self.registry.routes.with(|routes| {
            if routes
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox))
            {
                self.mailbox.close(reason);
                routes.remove(&self.key);
            }
        });
    }
}

impl PluginRoutes {
    pub fn new(policy: Arc<RoutePolicy>) -> Self {
        Self {
            routes: Default::default(),
            active: Arc::new(AtomicBool::new(true)),
            policy,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn register(&self, peer: &str, service: &str) -> PluginRouteGuard {
        self.register_in(peer, service, RouteSlot::Send)
    }

    /// 入站数据流不能承接 RPC 邮箱消息，也不能替换同一服务正在协商的出站流。
    pub fn register_inbound_stream(&self, peer: &str, service: &str) -> PluginRouteGuard {
        self.register_in(peer, service, RouteSlot::InboundStream)
    }

    fn register_in(&self, peer: &str, service: &str, slot: RouteSlot) -> PluginRouteGuard {
        let key = (canonical_peer_key(peer), self.policy.key(service), slot);
        let mailbox = Arc::new(ChannelMailbox::default());
        self.routes.with(|routes| {
            if let Some(previous) = self
                .is_active()
                .then(|| routes.insert(key.clone(), mailbox.clone()))
                .flatten()
            {
                // 路由切换只迁移尚未领取的请求，保留原交付凭据。
                previous.replace_with(&mailbox);
            } else if !self.is_active() {
                mailbox.close(CloseReason::GenerationStopped);
            }
        });
        PluginRouteGuard {
            registry: self.clone(),
            key,
            mailbox,
        }
    }

    pub fn active(&self) -> Vec<(String, String)> {
        self.routes.with(|routes| {
            routes
                .keys()
                .map(|(peer, service, _)| (peer.clone(), service.clone()))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        })
    }

    /// 查询当前通道的受限发送句柄；应用在锁外读取业务队列。
    pub fn sender_for(&self, peer: &str, service: &str) -> Option<ChannelSender> {
        let key = (canonical_peer_key(peer), self.policy.key(service), RouteSlot::Send);
        self.routes.with(|routes| {
            if !self.is_active() {
                return None;
            }
            let mailbox = routes.get(&key)?.clone();
            if mailbox.snapshot().state.is_terminal() { return None; }
            Some(ChannelSender {
                registry: self.clone(),
                key,
                mailbox,
            })
        })
    }

    /// 对当前所有同服务通道实施全有或全无的入队，失败返回原始载荷。
    /// 避免某个对端背压时，重试广播导致其他对端重复收到。
    pub fn broadcast_payload(
        &self,
        service: &str,
        payload: Vec<u8>,
    ) -> Result<usize, ChannelSendError> {
        let key = self.policy.key(service);
        self.routes.with(|routes| {
            let matching: Vec<_> = routes
                .iter()
                .filter(|((_, name, slot), mailbox)| {
                    *slot == RouteSlot::Send && *name == key && !mailbox.snapshot().state.is_terminal()
                })
                .map(|(_, mailbox)| mailbox)
                .collect();
            if !self.is_active() || matching.is_empty() {
                return Err(ChannelSendError::Closed(payload));
            }
            if matching.iter().any(|mailbox| !mailbox.can_accept(self.policy.limits, payload.len())) {
                return Err(ChannelSendError::Backpressure(payload));
            }
            for mailbox in &matching {
                mailbox.push(self.policy.limits, payload.clone())?;
            }
            Ok(matching.len())
        })
    }
}

impl Default for PluginRoutes {
    fn default() -> Self {
        Self::new(Arc::new(RoutePolicy::default()))
    }
}

pub struct PendingPluginChannel {
    pub service_name: String,
    pub sender: PluginRouteGuard,
    pub wire_trust: Option<u32>,
}

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct PeerMailbox {
    opens: VecDeque<PendingPluginChannel>,
    prefer_topics: bool,
    waker: Option<WakeCallback>,
}

impl PeerMailbox {
    fn take_opens(&mut self) -> VecDeque<PendingPluginChannel> {
        std::mem::take(&mut self.opens)
    }

    fn append_opens(&mut self, opens: &mut VecDeque<PendingPluginChannel>) {
        self.opens.append(opens);
    }

    fn waker(&mut self) -> Option<WakeCallback> {
        self.waker.clone()
    }
}

fn collect_peer_wakers(entry: &PeerSessions, out: &mut Vec<WakeCallback>) {
    for mailbox in entry
        .connections
        .iter()
        .chain(entry.initializing.iter())
        .chain(entry.topic_only.iter())
        .chain(entry.direct_only.iter())
    {
        if let Some(waker) = mailbox.with(PeerMailbox::waker) {
            out.push(waker);
        }
    }
}

fn collect_topic_wakers(
    entry: &PeerSessions,
    include_topic_only: bool,
    out: &mut Vec<WakeCallback>,
) {
    for mailbox in &entry.connections {
        if let Some(waker) = mailbox.with(PeerMailbox::waker) {
            out.push(waker);
        }
    }
    if include_topic_only {
        for mailbox in &entry.topic_only {
            if let Some(waker) = mailbox.with(PeerMailbox::waker) {
                out.push(waker);
            }
        }
    }
}

type OpenMailbox = Arc<LatchMutex<PeerMailbox>>;

/// 宿主可跨线程请求业务通道，真正的握手及 I/O 仍由已认证的物理会话线程执行。
#[derive(Clone, Default)]
pub struct SessionHandle {
    sessions: Arc<LatchMutex<HashMap<ShortDeviceId, PeerSessions>>>,
    pub routes: PluginRoutes,
}

struct PeerSessions {
    identity: PeerIdentity,
    connections: Vec<OpenMailbox>,
    /// 已验证证书但尚未完成 MessageCenter 初始化的 WLAN 连接；不拥有业务邮箱。
    initializing: Vec<OpenMailbox>,
    topic_only: Vec<OpenMailbox>,
    direct_only: Vec<OpenMailbox>,
    topics: VecDeque<PendingTopic>,
}

struct PendingTopic {
    delivery: PendingDelivery<crate::domain::topic::TopicEnvelope>,
    audience: crate::domain::topic::TopicAudience,
}

pub struct SessionRegistration {
    owner: SessionHandle,
    peer: ShortDeviceId,
    mailbox: OpenMailbox,
    mode: RegistrationMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegistrationMode { Full, Initializing, Topics, Direct }

impl SessionHandle {
    pub fn new(policy: Arc<RoutePolicy>) -> Self {
        Self {
            sessions: Default::default(),
            routes: PluginRoutes::new(policy),
        }
    }

    pub fn is_active(&self) -> bool {
        self.routes.is_active()
    }

    pub fn service_key(&self, service: &str) -> String {
        self.routes.policy.key(service)
    }

    pub(crate) fn owns_sender(&self, sender: &ChannelSender) -> bool {
        Arc::ptr_eq(&self.routes.routes, &sender.registry.routes)
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.sessions, &other.sessions)
    }

    /// 服务停止/账号切换后，所有旧物理会话和子通道注册失效。
    pub fn invalidate(&self) {
        let mut wakers = Vec::new();
        self.sessions.with(|sessions| {
            self.routes.routes.with(|routes| {
                self.routes.active.store(false, Ordering::Release);
                for mailbox in routes.values() {
                    mailbox.close(CloseReason::GenerationStopped);
                }
                routes.clear();
            });
            for entry in sessions.values() {
                collect_peer_wakers(entry, &mut wakers);
            }
            sessions.clear();
        });
        for wake in wakers {
            wake();
        }
    }

    /// 禁用服务时清理所有具体通道及尚未协商的请求；之后重新启用不会复活旧句柄。
    pub fn close_service(&self, service: &str) {
        let key = self.routes.policy.key(service);
        let mut wakers = Vec::new();
        self.sessions.with(|sessions| {
            self.routes.routes.with(|routes| {
                routes.retain(|(_, name, _), mailbox| {
                    if name != &key { return true; }
                    mailbox.close(CloseReason::ServiceDisabled);
                    false
                });
            });
            for entry in sessions.values() {
                for mailbox in &entry.connections {
                    mailbox.with(|pending| {
                        pending
                            .opens
                            .retain(|pending| self.routes.policy.key(&pending.service_name) != key);
                        if let Some(waker) = pending.waker() {
                            wakers.push(waker);
                        }
                    });
                }
            }
        });
        for wake in wakers {
            wake();
        }
    }

    pub fn active_peers(&self) -> Vec<ShortDeviceId> {
        self.sessions.with(|sessions| sessions.keys().copied().collect())
    }

    pub fn peer_identity(&self, peer: ShortDeviceId) -> Option<PeerIdentity> {
        self.sessions
            .with(|sessions| sessions.get(&peer).map(|entry| entry.identity.clone()))
    }

    /// 兼容旧字符串调用。完整证书标识优先精确匹配，不把未知 DID 的前四字节当成其他已认证对端。
    pub fn resolve_authenticated_peer(&self, value: &str) -> Option<PeerIdentity> {
        self.sessions.with(|sessions| {
            if !self.is_active() {
                return None;
            }
            let mut exact = sessions
                .values()
                .filter(|entry| entry.identity.cert_did == value.trim());
            if let Some(peer) = exact.next() {
                return exact.next().is_none().then(|| peer.identity.clone());
            }
            let id = ShortDeviceId::from_hex(value)?;
            sessions.get(&id).map(|entry| entry.identity.clone())
        })
    }

    /// 只有已完成认证的物理会话才可注册。不同证书身份占用同一短 ID 时拒绝歧义。
    pub fn register(&self, peer: &PeerIdentity) -> anyhow::Result<SessionRegistration> {
        self.register_with_mode(peer, RegistrationMode::Full, false)
    }

    /// 认证完成后先保留对端身份，只有 MessageCenter 实际就绪才能接管业务开通和 Topic 邮箱。
    pub(crate) fn register_initializing_wlan(&self, peer: &PeerIdentity) -> anyhow::Result<SessionRegistration> {
        self.register_with_mode(peer, RegistrationMode::Initializing, false)
    }

    /// 保留应用既有入站物理连接优先发布的兼容策略；请求建链的邮箱选择不受影响。
    #[doc(hidden)]
    pub fn register_preferred_topics(
        &self,
        peer: &PeerIdentity,
    ) -> anyhow::Result<SessionRegistration> {
        self.register_with_mode(peer, RegistrationMode::Full, true)
    }

    /// 已认证且仅支持 MessageCenter 的物理链路，不消费 WLAN 通道创建请求。
    pub(crate) fn register_topic_session(
        &self,
        peer: &PeerIdentity,
    ) -> anyhow::Result<SessionRegistration> {
        self.register_with_mode(peer, RegistrationMode::Topics, false)
    }

    /// 直接业务根仅占用已认证身份，不接管 RPC 开通请求或 MessageCenter 发布邮箱。
    pub(crate) fn register_direct_session(&self, peer: &PeerIdentity) -> anyhow::Result<SessionRegistration> {
        self.register_with_mode(peer, RegistrationMode::Direct, false)
    }

    fn register_with_mode(
        &self,
        peer: &PeerIdentity,
        mode: RegistrationMode,
        prefer_topics: bool,
    ) -> anyhow::Result<SessionRegistration> {
        self.sessions.with(|sessions| {
            anyhow::ensure!(self.is_active(), "会话运行代次已经结束");
            anyhow::ensure!(!peer.cert_did.trim().is_empty(), "缺少已认证对端的完整身份");
            let mailbox = Arc::new(LatchMutex::new(PeerMailbox {
                prefer_topics,
                ..Default::default()
            }));
            let entry = sessions
                .entry(peer.short_id)
                .or_insert_with(|| PeerSessions {
                    identity: peer.clone(),
                    connections: Vec::new(),
                    initializing: Vec::new(),
                    topic_only: Vec::new(),
                    direct_only: Vec::new(),
                    topics: VecDeque::new(),
                });
            anyhow::ensure!(
                entry.identity.cert_did == peer.cert_did,
                "对端短 ID 对应多个证书身份"
            );
            if matches!(mode, RegistrationMode::Full | RegistrationMode::Topics)
                || (entry.connections.is_empty() && entry.topic_only.is_empty() && entry.direct_only.is_empty()) {
                entry.identity = peer.clone();
            }
            let connections = match mode {
                RegistrationMode::Full => &mut entry.connections,
                RegistrationMode::Initializing => &mut entry.initializing,
                RegistrationMode::Topics => &mut entry.topic_only,
                RegistrationMode::Direct => &mut entry.direct_only,
            };
            if let Some(previous) = connections.last().filter(|_| mode == RegistrationMode::Full) {
                let mut opens = previous.with(PeerMailbox::take_opens);
                mailbox.with(|current| current.append_opens(&mut opens));
            }
            connections.push(mailbox.clone());
            Ok(SessionRegistration {
                owner: self.clone(),
                peer: peer.short_id,
                mailbox,
                mode,
            })
        })
    }

    /// 已有通道直接投递；否则在对应物理会话上只排队一次通道创建请求。
    /// 返回错误时将原始数据交还调用方，不能把未连接当作发送成功。
    pub fn send_or_open_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
        bytes: Vec<u8>,
    ) -> Result<(), Vec<u8>> {
        self.send_or_open(peer, service, bytes)
            .map_err(ChannelSendError::into_payload)
    }

    pub fn send_or_open(
        &self,
        peer: ShortDeviceId,
        service: &str,
        bytes: Vec<u8>,
    ) -> Result<(), ChannelSendError> {
        self.send_or_open_with_trust(peer, service, bytes, None)
    }

    /// 已有通道或排队协商中的邮箱直接投递；否则按指定线路信任值排队一次建链请求。
    pub(crate) fn send_or_open_with_trust(
        &self,
        peer: ShortDeviceId,
        service: &str,
        bytes: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<(), ChannelSendError> {
        self.send_or_open_with_trust_tracked(peer, service, bytes, wire_trust).map(|_| ())
    }

    pub(crate) fn send_or_open_with_trust_tracked(
        &self,
        peer: ShortDeviceId,
        service: &str,
        bytes: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<ChannelLeaseId, ChannelSendError> {
        self.send_or_open_with_trust_handle(peer, service, bytes, wire_trust).map(|sender| sender.lease_id())
    }

    pub(crate) fn send_or_open_with_trust_handle(
        &self,
        peer: ShortDeviceId,
        service: &str,
        bytes: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<ChannelSender, ChannelSendError> {
        self.send_or_open_with_receipt(peer, service, bytes, wire_trust).map(|(sender, _)| sender)
    }

    pub(crate) fn send_or_open_with_receipt(
        &self,
        peer: ShortDeviceId,
        service: &str,
        bytes: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<(ChannelSender, DeliveryReceipt), ChannelSendError> {
        let mut waker = None;
        let result = self.sessions.with(|sessions| {
            if !self.is_active() {
                return Err(ChannelSendError::Closed(bytes));
            }
            let key = (peer.to_string(), self.routes.policy.key(service), RouteSlot::Send);
            self.routes.routes.with(|routes| {
                // 旧租约在对端断开后可能只留下终止邮箱。终止邮箱不能继续承载新消息，
                // 也不能阻止 auto_open 重新排队协商，否则调用方会拿到 Closed 并误判为路由不可用。
                let stale_terminal = routes
                    .get(&key)
                    .is_some_and(|mailbox| mailbox.snapshot().state.is_terminal());
                if stale_terminal {
                    routes.remove(&key);
                }
                if let Some(mailbox) = routes.get(&key) {
                    let receipt = mailbox.push(self.routes.policy.limits, bytes)?;
                    return Ok((ChannelSender { registry: self.routes.clone(), key, mailbox: mailbox.clone() }, receipt));
                }
                if !self.routes.policy.auto_open.contains(&key.1) {
                    return Err(ChannelSendError::Closed(bytes));
                }
                let Some(open_mailbox) = sessions
                    .get(&peer)
                    .and_then(|entry| entry.connections.last())
                else {
                    return Err(ChannelSendError::Closed(bytes));
                };
                open_mailbox.with(|pending| {
                    if pending.opens.len() >= self.routes.policy.limits.messages {
                        return Err(ChannelSendError::Backpressure(bytes));
                    }
                    let mailbox = Arc::new(ChannelMailbox::default());
                    let receipt = mailbox.push(self.routes.policy.limits, bytes)?;
                    let sender = ChannelSender { registry: self.routes.clone(), key: key.clone(), mailbox: mailbox.clone() };
                    routes.insert(key.clone(), mailbox.clone());
                    pending.opens.push_back(PendingPluginChannel {
                        service_name: service.into(),
                        wire_trust,
                        sender: PluginRouteGuard {
                            registry: self.routes.clone(),
                            key,
                            mailbox,
                        },
                    });
                    waker = pending.waker();
                    Ok((sender, receipt))
                })
            })
        });
        if let Some(wake) = waker {
            wake();
        }
        result
    }

    /// 请求新通道，不发送占位消息；租约可用于取消尚未完成的协商。
    pub(crate) fn open_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
        initial_payload: Option<Vec<u8>>,
        wire_trust: Option<u32>,
    ) -> anyhow::Result<ChannelSender> {
        let mut waker = None;
        let result = self.sessions.with(|sessions| {
            anyhow::ensure!(self.is_active(), RouteRequestError::Inactive);
            let key = (peer.to_string(), self.routes.policy.key(service), RouteSlot::Send);
            anyhow::ensure!(
                self.routes.policy.auto_open.contains(&key.1),
                RouteRequestError::ServiceUnavailable
            );
            let open_mailbox = sessions
                .get(&peer)
                .ok_or(RouteRequestError::Unauthenticated)?
                .connections.last()
                .ok_or(RouteRequestError::NotReady)?;
            self.routes.routes.with(|routes| {
                anyhow::ensure!(!routes.contains_key(&key), RouteRequestError::AlreadyOpen);
                open_mailbox.with(|pending| {
                    anyhow::ensure!(
                        pending.opens.len() < self.routes.policy.limits.messages,
                        RouteRequestError::QueueFull
                    );
                    let mailbox = Arc::new(ChannelMailbox::default());
                    if let Some(payload) = initial_payload {
                        mailbox.push(self.routes.policy.limits, payload)?;
                    }
                    routes.insert(key.clone(), mailbox.clone());
                    let guard = PluginRouteGuard {
                        registry: self.routes.clone(),
                        key,
                        mailbox,
                    };
                    let sender = guard.sender();
                    pending.opens.push_back(PendingPluginChannel {
                        service_name: service.into(),
                        sender: guard,
                        wire_trust,
                    });
                    waker = pending.waker();
                    Ok(sender)
                })
            })
        });
        if let Some(wake) = waker {
            wake();
        }
        result
    }

    pub(crate) fn enqueue_topic(
        &self,
        peer: ShortDeviceId,
        envelope: crate::domain::topic::TopicEnvelope,
    ) -> anyhow::Result<DeliveryReceipt> {
        let mut wakers = Vec::new();
        let result = self.sessions.with(|sessions| {
            anyhow::ensure!(self.is_active(), RouteRequestError::Inactive);
            let entry = sessions
                .get_mut(&peer)
                .ok_or(RouteRequestError::Unauthenticated)?;
            anyhow::ensure!(!entry.connections.is_empty() || !entry.topic_only.is_empty(), RouteRequestError::NotReady);
            ensure_topic_capacity(entry, &envelope, self.routes.policy.limits)?;
            entry.topics.retain(|topic| topic.delivery.is_queued());
            let pending = PendingDelivery::new(envelope);
            let receipt = pending.receipt();
            entry.topics.push_back(PendingTopic { delivery: pending, audience: crate::domain::topic::TopicAudience::All });
            collect_topic_wakers(entry, true, &mut wakers);
            Ok(receipt)
        });
        for wake in wakers {
            wake();
        }
        result
    }

    /// 一次广播在当前认证对端集合中全有或全无入队；返回接受发布的对端数量。
    pub(crate) fn broadcast_topic(
        &self,
        local_id: &str,
        envelope: crate::domain::topic::TopicEnvelope,
    ) -> anyhow::Result<usize> {
        self.broadcast_topic_tracked(local_id, envelope).map(|receipts| receipts.len())
    }

    pub(crate) fn broadcast_topic_tracked(
        &self, local_id: &str, envelope: crate::domain::topic::TopicEnvelope,
    ) -> anyhow::Result<Vec<(ShortDeviceId, DeliveryReceipt)>> {
        self.broadcast_topic_to(local_id, envelope, crate::domain::topic::TopicAudience::All)
    }

    pub(crate) fn broadcast_topic_to(
        &self, local_id: &str, envelope: crate::domain::topic::TopicEnvelope, audience: crate::domain::topic::TopicAudience,
    ) -> anyhow::Result<Vec<(ShortDeviceId, DeliveryReceipt)>> {
        let mut wakers = Vec::new();
        let result = self.sessions.with(|sessions| {
            anyhow::ensure!(self.is_active(), RouteRequestError::Inactive);
            let has_topics = |entry: &PeerSessions| !entry.connections.is_empty()
                || (audience == crate::domain::topic::TopicAudience::All && !entry.topic_only.is_empty());
            for (peer, entry) in sessions.iter().filter(|(_, entry)| has_topics(entry)) {
                ensure_topic_capacity(entry, &envelope, self.routes.policy.limits)?;
                envelope.encode_sync(local_id, &[peer.to_string()])?;
            }
            let mut accepted = Vec::new();
            let include_topic_only = audience == crate::domain::topic::TopicAudience::All;
            for (peer, entry) in sessions.iter_mut().filter(|(_, entry)| has_topics(entry)) {
                entry.topics.retain(|topic| topic.delivery.is_queued());
                let pending = PendingDelivery::new(envelope.clone());
                accepted.push((*peer, pending.receipt()));
                entry.topics.push_back(PendingTopic { delivery: pending, audience });
                collect_topic_wakers(entry, include_topic_only, &mut wakers);
            }
            Ok(accepted)
        });
        for wake in wakers {
            wake();
        }
        result
    }

    pub(crate) fn clear_topic(&self, key: &crate::domain::topic::TopicKey) {
        self.sessions.with(|sessions| {
            for entry in sessions.values_mut() {
                entry.topics.retain(|topic| &topic.delivery.payload().key != key);
            }
        });
    }
}

fn ensure_topic_capacity(
    entry: &PeerSessions,
    envelope: &crate::domain::topic::TopicEnvelope,
    limits: QueueLimits,
) -> anyhow::Result<()> {
    let size = envelope
        .base_data
        .len()
        .saturating_add(envelope.extend_data.len());
    let queued = entry.topics.iter().map(|topic| &topic.delivery).filter(|delivery| delivery.is_queued());
    let count = queued.clone().count();
    let used = queued.fold(0usize, |total, topic| {
        let topic = topic.payload();
        total
            .saturating_add(topic.base_data.len())
            .saturating_add(topic.extend_data.len())
    });
    anyhow::ensure!(
        count < limits.messages && size <= limits.bytes.saturating_sub(used),
        RouteRequestError::QueueFull
    );
    Ok(())
}

impl SessionRegistration {
    /// 注册出站通道开通请求、主题发布或会话失效时的唤醒回调。
    pub fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.mailbox.with(|mailbox| {
            mailbox.waker = Some(waker);
        });
    }

    /// 在同一注册租约上提交 MessageCenter 就绪。尚未就绪或已经失效的连接不能接管待发消息。
    pub(crate) fn mark_message_center_ready(&mut self, peer: &PeerIdentity) -> anyhow::Result<()> {
        anyhow::ensure!(self.mode == RegistrationMode::Initializing && self.peer == peer.short_id,
            "MessageCenter 就绪与待初始化连接不匹配");
        let mut wake_self = None;
        let result = self.owner.sessions.with(|sessions| {
            anyhow::ensure!(self.owner.is_active(), "会话运行代次已经结束");
            let entry = sessions.get_mut(&self.peer).ok_or_else(|| anyhow::anyhow!("待初始化连接已失效"))?;
            anyhow::ensure!(entry.identity.cert_did == peer.cert_did, "MessageCenter 就绪证书身份不匹配");
            let index = entry.initializing.iter().position(|mailbox| Arc::ptr_eq(mailbox, &self.mailbox))
                .ok_or_else(|| anyhow::anyhow!("待初始化连接已失效"))?;
            entry.initializing.remove(index);
            let mut transferred = false;
            if let Some(previous) = entry.connections.last() {
                let mut opens = previous.with(PeerMailbox::take_opens);
                if !opens.is_empty() {
                    transferred = true;
                    self.mailbox.with(|current| current.append_opens(&mut opens));
                }
            }
            if transferred || !entry.topics.is_empty() {
                wake_self = self.mailbox.with(PeerMailbox::waker);
            }
            entry.connections.push(self.mailbox.clone());
            entry.identity = peer.clone();
            self.mode = RegistrationMode::Full;
            Ok(())
        });
        if let Some(wake) = wake_self {
            wake();
        }
        result
    }

    pub fn take_open_requests(&self) -> Vec<PendingPluginChannel> {
        if !self.owner.is_active() || self.mode != RegistrationMode::Full {
            return Vec::new();
        }
        self.mailbox.with(|mailbox| mailbox.opens.drain(..).collect())
    }

    pub fn take_topics(&self) -> Vec<crate::domain::topic::TopicEnvelope> {
        self.claim_topics().into_iter().map(ClaimedDelivery::into_untracked).collect()
    }

    pub fn claim_topics(&self) -> Vec<ClaimedDelivery<crate::domain::topic::TopicEnvelope>> {
        if !matches!(self.mode, RegistrationMode::Full | RegistrationMode::Topics) { return Vec::new(); }
        self.owner.sessions.with(|sessions| {
            if !self.owner.is_active() {
                return Vec::new();
            }
            let Some(entry) = sessions.get_mut(&self.peer) else {
                return Vec::new();
            };
            if !entry
                .connections
                .iter()
                .rev()
                .find(|mailbox| mailbox.with(|m| m.prefer_topics))
                .or_else(|| entry.connections.last())
                .or_else(|| entry.topic_only.last())
                .is_some_and(|mailbox| Arc::ptr_eq(mailbox, &self.mailbox))
            {
                return Vec::new();
            }
            entry.topics.drain(..).filter_map(|topic| topic.delivery.claim()).collect()
        })
    }
}

impl Drop for SessionRegistration {
    fn drop(&mut self) {
        let mut wakers = Vec::new();
        self.owner.sessions.with(|sessions| {
            if let Some(entry) = sessions.get_mut(&self.peer) {
                let connections = match self.mode {
                    RegistrationMode::Full => &mut entry.connections,
                    RegistrationMode::Initializing => &mut entry.initializing,
                    RegistrationMode::Topics => &mut entry.topic_only,
                    RegistrationMode::Direct => &mut entry.direct_only,
                };
                connections.retain(|mailbox| !Arc::ptr_eq(mailbox, &self.mailbox));
                if let Some(next) = connections.last().filter(|_| self.mode == RegistrationMode::Full) {
                    let mut opens = self.mailbox.with(PeerMailbox::take_opens);
                    if !opens.is_empty() {
                        next.with(|target| {
                            target.append_opens(&mut opens);
                            if let Some(waker) = target.waker() {
                                wakers.push(waker);
                            }
                        });
                    }
                }
                // 只支持 Topic 的 BLE 链路仍在时，也不能继续使用最后一条 WLAN 物理会话的 RPC/Stream 邮箱。
                if entry.connections.is_empty() && entry.direct_only.is_empty() && self.mode != RegistrationMode::Topics {
                    let peer = self.peer.to_string();
                    self.owner.routes.routes.with(|routes| {
                        routes.retain(|(key, _, _), mailbox| {
                            if key != &peer { return true; }
                            mailbox.close(CloseReason::PeerClosed);
                            false
                        });
                    });
                }
                if entry.connections.is_empty() {
                    entry.topics.retain(|topic| !entry.topic_only.is_empty() && topic.audience == crate::domain::topic::TopicAudience::All);
                }
                if !entry.topics.is_empty() {
                    collect_topic_wakers(entry, true, &mut wakers);
                }
                if entry.connections.is_empty() && entry.initializing.is_empty() && entry.topic_only.is_empty() && entry.direct_only.is_empty() {
                    sessions.remove(&self.peer);
                }
            }
        });
        for wake in wakers {
            wake();
        }
    }
}

impl PluginRouteGuard {
    pub fn sender(&self) -> ChannelSender {
        ChannelSender {
            registry: self.registry.clone(),
            key: self.key.clone(),
            mailbox: self.mailbox.clone(),
        }
    }

    pub fn is_current(&self) -> bool {
        self.sender().is_open()
    }

    /// 只允许当前数据工作者确认租约建立。过期或被替换的工作者不得发布成功状态。
    pub fn mark_established(&self) -> bool {
        self.registry.routes.with(|routes| {
            if !self.registry.is_active() || !routes.get(&self.key).is_some_and(|current| Arc::ptr_eq(current, &self.mailbox)) {
                return false;
            }
            self.mailbox.advance(ChannelState::Open)
        })
    }

    pub(crate) fn mark_negotiating(&self) -> bool {
        self.is_current() && self.mailbox.advance(ChannelState::Negotiating)
    }

    pub(crate) fn close_with_reason(&self, reason: CloseReason) {
        self.sender().close_with_reason(reason);
    }

    /// 领取后载荷不参与通道替换，工作者必须提交或由凭据自动结算。
    pub fn claim_pending(&self) -> Vec<ClaimedDelivery> {
        self.registry.routes.with(|routes| {
            if !self.registry.is_active() || !routes.get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox)) {
                return Vec::new();
            }
            self.mailbox.claim(self.sender().lease_id().key())
        })
    }

    /// 旧消费者不能报告提交结果；仅保留兼容行为，凭据保守结算为未知。
    pub fn take_pending(&self) -> Vec<Vec<u8>> {
        self.claim_pending().into_iter().map(ClaimedDelivery::into_untracked).collect()
    }
}

impl Drop for PluginRouteGuard {
    fn drop(&mut self) {
        self.registry.routes.with(|routes| {
            if routes
                .get(&self.key)
                .is_some_and(|mailbox| Arc::ptr_eq(mailbox, &self.mailbox))
            {
                self.mailbox.abandoned();
                routes.remove(&self.key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk::{DeliveryFailure, DeliveryState};

    #[test]
    fn inbound_stream_never_replaces_an_outbound_lease_or_receives_queued_rpc() {
        let sessions = SessionHandle::new(Arc::new(RoutePolicy::default()));
        let routes = &sessions.routes;
        let inbound = routes.register_inbound_stream("FIXTURE_PEER", "fixture-stream");
        assert!(routes.sender_for("FIXTURE_PEER", "fixture-stream").is_none());
        assert!(routes.broadcast_payload("fixture-stream", vec![1]).is_err());
        let outbound = routes.register("FIXTURE_PEER", "fixture-stream");
        assert!(inbound.sender().is_open() && outbound.sender().is_open());
        assert_eq!(routes.active().len(), 1);
        let next = routes.register_inbound_stream("FIXTURE_PEER", "fixture-stream");
        assert!(!inbound.sender().is_open());
        drop(inbound);
        assert!(next.sender().is_open() && outbound.sender().is_open());
        drop(outbound);
        assert!(next.sender().is_open());
        let another = routes.register("FIXTURE_PEER", "fixture-stream");
        sessions.close_service("fixture-stream");
        assert!(!next.sender().is_open() && !another.sender().is_open());
        drop(next);
        assert!(routes.active().is_empty());
    }

    #[test]
    fn request_receipts_survive_replacement_and_distinguish_worker_outcome() {
        let routes = PluginRoutes::default();
        let first = routes.register("FIXTURE_PEER", "fixture-service");
        let sender = first.sender();
        let delivered = sender.send_tracked(vec![1]).unwrap();
        let abandoned = sender.send_tracked(vec![2]).unwrap();
        let mut claimed = first.claim_pending().into_iter();
        assert_eq!(delivered.snapshot().state, DeliveryState::Claimed);
        let pending = sender.send_tracked(vec![3]).unwrap();
        let lease_bound = sender.send_lease_bound(vec![4]).unwrap();
        let pending_id = pending.snapshot().id;
        let replacement = routes.register("FIXTURE_PEER", "fixture-service");
        assert_eq!(sender.snapshot().state, ChannelState::Superseded);
        assert_eq!(pending.snapshot().state, DeliveryState::Queued);
        assert_eq!(lease_bound.snapshot().state, DeliveryState::NotSent);
        assert_eq!(lease_bound.claimed_lease(), None);
        claimed.next().unwrap().submit_with(|bytes| {
            assert_eq!(bytes, &[1]);
            Ok::<_, std::io::Error>(())
        }).unwrap();
        drop(claimed);
        assert_eq!(abandoned.snapshot().state, DeliveryState::NotSent);
        let mut replacements = replacement.claim_pending();
        assert_eq!(replacements.len(), 1);
        let next = replacements.pop().unwrap();
        assert_eq!(pending.claimed_lease(), Some(replacement.sender().lease_id().key()));
        assert_eq!(delivered.claimed_lease(), Some(sender.lease_id().key()));
        let result = next.submit_with(|bytes| {
            assert_eq!(bytes, &[3]);
            Err(std::io::Error::other("模拟部分提交后断连"))
        });
        assert!(result.is_err());
        drop(first);
        assert_eq!(pending.snapshot().id, pending_id);
        assert_eq!(pending.snapshot().state, DeliveryState::OutcomeUnknown);
        assert_eq!(delivered.snapshot().state, DeliveryState::Submitted);
        assert!(replacement.is_current());
    }

    #[test]
    fn cancel_queued_and_generation_revoke_settle_receipts_without_events() {
        let session = SessionHandle::default();
        let route = session.routes.register("FIXTURE_PEER", "fixture-service");
        let sender = route.sender();
        let cancelled = sender.send_tracked(vec![1]).unwrap();
        let waiting = sender.send_tracked(vec![2]).unwrap();
        assert!(cancelled.cancel_queued());
        let mut claims = route.claim_pending();
        assert_eq!(claims.len(), 1);
        assert!(!waiting.cancel_queued());
        let unsent = sender.send_tracked(vec![3]).unwrap();
        session.invalidate();
        assert_eq!(sender.wait_open(Duration::ZERO).close_reason, Some(CloseReason::GenerationStopped));
        assert_eq!(cancelled.snapshot().failure, Some(DeliveryFailure::Cancelled));
        assert_eq!(unsent.wait_terminal(Duration::ZERO).state, DeliveryState::NotSent);
        drop(claims.pop());
        assert_eq!(waiting.snapshot().state, DeliveryState::NotSent);
    }

    #[test]
    fn lease_failure_remains_queryable_after_route_removal() {
        let routes = PluginRoutes::default();
        let guard = routes.register("FIXTURE_PEER", "fixture-service");
        let sender = guard.sender();
        let receipt = sender.send_tracked(vec![1]).unwrap();
        assert!(guard.mark_negotiating());
        sender.lease_id().confirmed();
        assert_eq!(sender.snapshot().state, ChannelState::Confirmed);
        sender.lease_id().failed(Some(123), "模拟协商失败".into());
        drop(guard);
        let snapshot = sender.wait_open(Duration::ZERO);
        assert_eq!(snapshot.state, ChannelState::Failed);
        assert_eq!(snapshot.wire_status, Some(123));
        assert_eq!(snapshot.detail.as_deref(), Some("模拟协商失败"));
        assert_eq!(receipt.snapshot().state, DeliveryState::NotSent);
        assert_eq!(receipt.snapshot().failure, Some(DeliveryFailure::ChannelClosed {
            reason: Some(CloseReason::TransportError), wire_status: Some(123), detail: Some("模拟协商失败".into()),
        }));
        assert!(!sender.is_open());
    }

    #[test]
    fn route_guard_is_scoped_to_peer_service_and_generation() {
        let registry = PluginRoutes::default();
        let first = registry.register("ABCDEF01", "cast");
        let other = registry.register("ABCDEF02", "cast");
        let remote_file = registry.register("ABCDEF01", "DistributedFile");
        registry
            .sender_for("abcdef01", "cast")
            .unwrap()
            .send(vec![1])
            .unwrap();
        let replacement = registry.register("ABCDEF01", "com.xiaomi.mirror:cast");
        drop(first);
        registry
            .sender_for("ABCDEF01", "cast")
            .unwrap()
            .send(vec![2])
            .unwrap();
        assert_eq!(replacement.take_pending(), vec![vec![1], vec![2]]);
        assert!(other.take_pending().is_empty());
        assert!(remote_file.take_pending().is_empty());
        drop(replacement);
        assert!(registry.sender_for("ABCDEF01", "cast").is_none());
    }

    #[test]
    fn queued_packets_reuse_one_opening_channel_and_do_not_cross_peers() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer =
            PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did-1", None).unwrap();
        let other =
            PeerIdentity::from_authenticated(Some("ABCDEF02"), "fixture-did-2", None).unwrap();
        assert!(handle
            .send_or_open_channel(peer.short_id, "fixture-service", vec![9])
            .is_err());
        let registration = handle.register(&peer).unwrap();
        let second = handle.register(&other).unwrap();
        handle
            .send_or_open_channel(peer.short_id, "fixture-service", vec![1])
            .unwrap();
        handle
            .send_or_open_channel(peer.short_id, "fixture-service", vec![2])
            .unwrap();
        assert!(second.take_open_requests().is_empty());
        let mut requests = registration.take_open_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests.pop().unwrap().sender.take_pending(),
            vec![vec![1], vec![2]]
        );
    }

    #[test]
    fn closing_preferred_physical_session_falls_back_to_other_direction() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer =
            PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did-1", None).unwrap();
        let first = handle.register(&peer).unwrap();
        let second = handle.register(&peer).unwrap();
        handle
            .send_or_open_channel(peer.short_id, "fixture-service", vec![3])
            .unwrap();
        drop(second);
        let mut requests = first.take_open_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests.pop().unwrap().sender.take_pending(), vec![vec![3]]);
    }

    #[test]
    fn authenticated_but_initializing_wlan_does_not_claim_rpc_or_topic_work() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service", "fixture-mirror"])));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert", None).unwrap();
        let topic = crate::domain::topic::TopicEnvelope {
            key: crate::domain::topic::TopicKey::Static(42),
            sequence: 0,
            base_data: vec![],
            extend_data: vec![5],
        };
        let initializing = handle.register_initializing_wlan(&peer).unwrap();
        // 认证身份可以查询，但在没有已就绪根线路时不能接受新的业务开通任务。
        assert_eq!(handle.peer_identity(peer.short_id), Some(peer.clone()));
        assert!(handle.send_or_open(peer.short_id, "fixture-service", vec![1]).is_err());
        assert!(handle.open_channel(peer.short_id, "fixture-mirror", Some(vec![9]), None).is_err());
        assert!(handle.enqueue_topic(peer.short_id, topic.clone()).is_err());
        assert!(initializing.take_open_requests().is_empty());
        assert!(initializing.take_topics().is_empty());
        let ready = handle.register(&peer).unwrap();
        // 已存在一条可用根线路时，新建但未就绪的同设备会话既不能抢走待发任务，也不能阻塞新任务。
        let lease = handle.send_or_open_with_trust_tracked(peer.short_id, "fixture-service", vec![2], None).unwrap();
        let mut reconnect = handle.register_initializing_wlan(&peer).unwrap();
        handle.enqueue_topic(peer.short_id, topic.clone()).unwrap();
        let mirror = handle.open_channel(peer.short_id, "fixture-mirror", Some(vec![3]), None).unwrap();
        assert!(reconnect.take_open_requests().is_empty());
        assert!(reconnect.take_topics().is_empty());
        assert_eq!(ready.take_topics(), vec![topic.clone()]);
        let work = ready.take_open_requests();
        assert_eq!(work.len(), 2);
        assert_eq!(work[0].sender.sender().lease_id(), lease);
        assert_eq!(work[0].sender.take_pending(), vec![vec![2]]);
        assert_eq!(work[1].sender.sender().lease_id(), mirror.lease_id());
        assert_eq!(work[1].sender.take_pending(), vec![vec![3]]);
        drop(work);
        drop(initializing);
        // 就绪提交后，才可以转移旧会话尚未取走的工作，同时保留原业务租约和 FIFO。
        let lease = handle.send_or_open_with_trust_tracked(peer.short_id, "fixture-service", vec![4], None).unwrap();
        handle.enqueue_topic(peer.short_id, topic.clone()).unwrap();
        reconnect.mark_message_center_ready(&peer).unwrap();
        assert!(ready.take_open_requests().is_empty());
        assert!(ready.take_topics().is_empty());
        assert_eq!(reconnect.take_topics(), vec![topic]);
        let requests = reconnect.take_open_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].sender.sender().lease_id(), lease);
        assert_eq!(requests[0].sender.take_pending(), vec![vec![4]]);
        assert!(reconnect.mark_message_center_ready(&peer).is_err());
    }

    #[test]
    fn initializing_wlan_cannot_keep_a_disconnected_ready_mailbox_alive() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert", None).unwrap();
        let ready = handle.register(&peer).unwrap();
        let mut reconnect = handle.register_initializing_wlan(&peer).unwrap();
        let sender = handle.open_channel(peer.short_id, "fixture-service", None, None).unwrap();
        drop(ready);
        assert!(!sender.is_open());
        assert!(handle.open_channel(peer.short_id, "fixture-service", None, None).is_err());
        assert!(reconnect.take_open_requests().is_empty());
        handle.invalidate();
        assert!(reconnect.mark_message_center_ready(&peer).is_err());
    }

    #[test]
    fn channel_worker_establishment_and_handoff_survive_lease_closure() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert", None).unwrap();
        let ready = handle.register(&peer).unwrap();
        let sender = handle.send_or_open_with_trust_handle(peer.short_id, "fixture-service", vec![1], None).unwrap();
        assert!(sender.is_open());
        assert!(!sender.was_established());
        assert!(!sender.was_handed_off());
        let pending = ready.take_open_requests().pop().unwrap();
        let replacement = handle.routes.register(&peer.short_id.to_string(), "fixture-service");
        assert!(!sender.is_open());
        assert!(!pending.sender.mark_established());
        assert!(!sender.was_established());
        assert!(sender.was_handed_off());
        let current = replacement.sender();
        assert!(replacement.mark_established());
        assert!(current.was_established());
        assert_eq!(replacement.take_pending(), vec![vec![1]]);
        drop(replacement);
        assert!(!current.is_open());
        assert!(current.was_established());
        assert!(!current.was_handed_off());
    }

    #[test]
    fn old_sender_never_reaches_replacement_channel_or_generation() {
        let policy = Arc::new(RoutePolicy::new(&[], &["fixture-service"]).with_limits(
            QueueLimits {
                messages: 2,
                bytes: 8,
            },
        ));
        let first = SessionHandle::new(policy.clone());
        let second = SessionHandle::new(policy);
        let peer =
            PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did-1", None).unwrap();
        let _first_peer = first.register(&peer).unwrap();
        let _second_peer = second.register(&peer).unwrap();
        let route = first.routes.register("ABCDEF01", "fixture-service");
        let sender = route.sender();
        sender.send(vec![1, 2, 3, 4]).unwrap();
        sender.send(vec![5, 6, 7, 8]).unwrap();
        assert_eq!(
            sender.send(vec![9]),
            Err(ChannelSendError::Backpressure(vec![9]))
        );
        let replacement = first.routes.register("ABCDEF01", "fixture-service");
        assert!(!sender.is_open());
        assert_eq!(sender.send(vec![9]), Err(ChannelSendError::Closed(vec![9])));
        sender.close();
        assert!(replacement.is_current());
        assert_eq!(
            replacement.take_pending(),
            vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8]]
        );
        first.invalidate();
        let old_after_stop = first.routes.register("ABCDEF01", "fixture-service");
        assert!(!old_after_stop.is_current());
        assert!(first.register(&peer).is_err());
        let other = second.routes.register("ABCDEF01", "fixture-service");
        assert!(other.sender().send(vec![10]).is_ok());
        assert_eq!(other.take_pending(), vec![vec![10]]);
    }

    #[test]
    fn distinct_authenticated_identities_cannot_share_a_short_id() {
        let handle = SessionHandle::default();
        let a = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did-a", None).unwrap();
        let b = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did-b", None).unwrap();
        let registration = handle.register(&a).unwrap();
        assert!(handle.register(&b).is_err());
        assert_eq!(handle.peer_identity(a.short_id), Some(a.clone()));
        drop(registration);
        assert!(handle.register(&b).is_ok());
    }

    #[test]
    fn legacy_certificate_lookup_uses_exact_registered_identity() {
        let handle = SessionHandle::default();
        let peer =
            PeerIdentity::from_authenticated(Some("01020304"), "fixture-cert-a", None).unwrap();
        let _registration = handle.register(&peer).unwrap();
        assert_eq!(
            handle.resolve_authenticated_peer("fixture-cert-a"),
            Some(peer.clone())
        );
        assert_eq!(handle.resolve_authenticated_peer("01020304"), Some(peer));
        assert!(handle
            .resolve_authenticated_peer("FIXTURE-CERT-A")
            .is_none());
        assert!(handle
            .resolve_authenticated_peer("fixture-cert-b")
            .is_none());
    }

    #[test]
    fn topic_only_connection_does_not_take_wlan_open_requests() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did", None).unwrap();
        let ble = handle.register_topic_session(&peer).unwrap();
        assert!(handle
            .send_or_open(peer.short_id, "fixture-service", vec![1])
            .is_err());
        let wlan = handle.register(&peer).unwrap();
        handle
            .send_or_open(peer.short_id, "fixture-service", vec![2])
            .unwrap();
        let topic = crate::domain::topic::TopicEnvelope {
            key: crate::domain::topic::TopicKey::Static(42),
            sequence: 0,
            base_data: Vec::new(),
            extend_data: vec![3],
        };
        handle.enqueue_topic(peer.short_id, topic.clone()).unwrap();
        assert!(ble.take_open_requests().is_empty());
        assert!(ble.take_topics().is_empty());
        assert_eq!(wlan.take_topics().len(), 1);
        let requests = wlan.take_open_requests();
        assert_eq!(requests.len(), 1);
        let old = requests[0].sender.sender();
        handle.enqueue_topic(peer.short_id, topic).unwrap();
        drop(wlan);
        assert!(!old.is_open());
        assert_eq!(ble.take_topics()[0].extend_data, vec![3]);
        drop(ble);
        assert!(handle.peer_identity(peer.short_id).is_none());
    }

    #[test]
    fn topic_requiring_reverse_stream_cannot_fall_back_to_topic_only_session() {
        use crate::domain::topic::{TopicAudience, TopicEnvelope, TopicKey};
        let handle = SessionHandle::default();
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did", None).unwrap();
        let ble = handle.register_topic_session(&peer).unwrap();
        let topic = TopicEnvelope { key: TopicKey::Static(2), sequence: 1, base_data: vec![1], extend_data: vec![] };
        assert!(handle.broadcast_topic_to("01020304", topic.clone(), TopicAudience::StreamCapable).unwrap().is_empty());

        let wlan = handle.register(&peer).unwrap();
        let receipts = handle.broadcast_topic_to("01020304", topic.clone(), TopicAudience::StreamCapable).unwrap();
        assert_eq!(receipts.len(), 1);
        assert!(ble.take_topics().is_empty());
        drop(wlan);
        assert_eq!(receipts[0].1.snapshot().state, crate::sdk::DeliveryState::NotSent);
        assert!(ble.take_topics().is_empty());
        assert_eq!(handle.broadcast_topic("01020304", topic.clone()).unwrap(), 1);
        assert_eq!(ble.take_topics(), vec![topic]);
    }

    #[test]
    fn direct_service_root_reserves_identity_without_message_center_mailboxes() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-direct-cert", None).unwrap();
        let other = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-other-cert", None).unwrap();
        let direct = handle.register_direct_session(&peer).unwrap();
        let topic = crate::domain::topic::TopicEnvelope {
            key: crate::domain::topic::TopicKey::Static(42), sequence: 0,
            base_data: Vec::new(), extend_data: vec![1],
        };
        assert!(handle.register(&other).is_err());
        assert!(handle.send_or_open(peer.short_id, "fixture-service", vec![2]).is_err());
        assert!(handle.enqueue_topic(peer.short_id, topic.clone()).is_err());
        assert_eq!(handle.broadcast_topic("01020304", topic.clone()).unwrap(), 0);
        let wlan = handle.register(&peer).unwrap();
        handle.send_or_open(peer.short_id, "fixture-service", vec![3]).unwrap();
        handle.enqueue_topic(peer.short_id, topic).unwrap();
        assert!(direct.take_open_requests().is_empty());
        assert!(direct.take_topics().is_empty());
        assert_eq!(wlan.take_open_requests().len(), 1);
        assert_eq!(wlan.take_topics().len(), 1);
        drop(wlan);
        assert_eq!(handle.peer_identity(peer.short_id), Some(peer.clone()));
        drop(direct);
        assert!(handle.peer_identity(peer.short_id).is_none());
    }

    #[test]
    fn broadcast_backpressure_is_atomic_across_recipients() {
        let routes = PluginRoutes::new(Arc::new(RoutePolicy::default().with_limits(QueueLimits {
            messages: 1,
            bytes: 4,
        })));
        let a = routes.register("ABCDEF01", "fixture-service");
        let b = routes.register("ABCDEF02", "fixture-service");
        a.sender().send(vec![1]).unwrap();
        assert_eq!(
            routes.broadcast_payload("fixture-service", vec![2]),
            Err(ChannelSendError::Backpressure(vec![2]))
        );
        assert!(b.take_pending().is_empty());
        assert_eq!(a.take_pending(), vec![vec![1]]);
        assert_eq!(routes.broadcast_payload("fixture-service", vec![2]), Ok(2));
        assert_eq!(a.take_pending(), vec![vec![2]]);
        assert_eq!(b.take_pending(), vec![vec![2]]);
    }

    #[test]
    fn topic_delivery_is_per_peer_and_settles_without_event_consumers() {
        use crate::domain::topic::{TopicEnvelope, TopicKey};
        let handle = SessionHandle::default();
        let a = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-a", None).unwrap();
        let b = PeerIdentity::from_authenticated(Some("ABCDEF02"), "fixture-b", None).unwrap();
        let first = handle.register(&a).unwrap();
        let second = handle.register_topic_session(&b).unwrap();
        let topic = TopicEnvelope {
            key: TopicKey::Static(42), sequence: 0, base_data: vec![1], extend_data: vec![2],
        };
        let receipts: HashMap<_, _> = handle.broadcast_topic_tracked("01020304", topic.clone()).unwrap().into_iter().collect();
        let claim = first.claim_topics().pop().unwrap();
        assert_eq!(receipts[&a.short_id].snapshot().state, DeliveryState::Claimed);
        assert!(receipts[&b.short_id].cancel_queued());
        assert!(second.claim_topics().is_empty());
        claim.submit_with(|payload| {
            assert_eq!(payload, &topic);
            Ok::<_, std::io::Error>(())
        }).unwrap();
        assert_eq!(receipts[&a.short_id].snapshot().state, DeliveryState::Submitted);
        assert_eq!(receipts[&b.short_id].snapshot().state, DeliveryState::NotSent);
        let lost = handle.enqueue_topic(b.short_id, topic.clone()).unwrap();
        let queued = handle.enqueue_topic(b.short_id, topic).unwrap();
        let mut claims = second.claim_topics();
        drop(claims.pop());
        claims.pop().unwrap().submit_with(|_| Err(std::io::Error::other("模拟提交中断"))).unwrap_err();
        assert_eq!(lost.snapshot().state, DeliveryState::OutcomeUnknown);
        assert_eq!(queued.snapshot().state, DeliveryState::NotSent);
    }

    #[test]
    fn topic_broadcast_does_not_partially_enqueue_on_backpressure() {
        let handle =
            SessionHandle::new(Arc::new(RoutePolicy::default().with_limits(QueueLimits {
                messages: 1,
                bytes: 8,
            })));
        let first =
            PeerIdentity::from_authenticated(Some("01020304"), "fixture-cert-a", None).unwrap();
        let second =
            PeerIdentity::from_authenticated(Some("05060708"), "fixture-cert-b", None).unwrap();
        let a = handle.register(&first).unwrap();
        let b = handle.register_topic_session(&second).unwrap();
        let publication = crate::domain::topic::TopicEnvelope {
            key: crate::domain::topic::TopicKey::Static(42),
            sequence: 0,
            base_data: vec![1],
            extend_data: vec![2],
        };
        handle
            .enqueue_topic(first.short_id, publication.clone())
            .unwrap();
        assert!(handle
            .broadcast_topic("0A0B0C0D", publication.clone())
            .is_err());
        assert!(b.take_topics().is_empty());
        assert_eq!(a.take_topics().len(), 1);
        assert_eq!(
            handle
                .broadcast_topic("0A0B0C0D", publication.clone())
                .unwrap(),
            2
        );
        assert_eq!(a.take_topics(), vec![publication.clone()]);
        assert_eq!(b.take_topics(), vec![publication]);
    }

    #[test]
    fn cancelled_stream_requests_are_bounded_and_never_enqueue_rpc_bytes() {
        let handle = SessionHandle::new(Arc::new(
            RoutePolicy::new(&[], &["fixture-stream"]).with_limits(QueueLimits {
                messages: 2,
                bytes: 8,
            }),
        ));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-did", None).unwrap();
        let registration = handle.register(&peer).unwrap();
        let first = handle.open_channel(peer.short_id, "fixture-stream", None, None).unwrap();
        first.close();
        let second = handle.open_channel(peer.short_id, "fixture-stream", None, None).unwrap();
        second.close();
        assert!(handle.open_channel(peer.short_id, "fixture-stream", None, None).is_err());
        let requests = registration.take_open_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(
            |request| !request.sender.is_current() && request.sender.take_pending().is_empty()
        ));
        let third = handle.open_channel(peer.short_id, "fixture-stream", None, None).unwrap();
        let live = registration.take_open_requests().pop().unwrap();
        assert!(live.sender.is_current());
        assert!(live.sender.take_pending().is_empty());
        handle.close_service("fixture-stream");
        assert!(!third.is_open());
    }

    #[test]
    fn rpc_route_can_open_without_placeholder_payload_and_carries_explicit_wire_trust() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-rpc"])));
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-did", None).unwrap();
        let registration = handle.register(&peer).unwrap();
        let lease = handle.open_channel(peer.short_id, "fixture-rpc", None, Some(0x28)).unwrap();
        let requests = registration.take_open_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].wire_trust, Some(0x28));
        assert!(requests[0].sender.take_pending().is_empty());
        lease.send(vec![7]).unwrap();
        assert_eq!(requests[0].sender.take_pending(), vec![vec![7]]);
        lease.close();
        assert!(!requests[0].sender.is_current());
    }

    #[test]
    fn send_or_open_with_trust_reuses_open_or_opening_mailbox_fifo() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["shared_channel"])));
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-did", None).unwrap();
        let registration = handle.register(&peer).unwrap();

        // 首次调用排队建链并保留显式信任级别 0x30；再次发送必须复用同一路由邮箱而非报 AlreadyOpen。
        let first_lease = handle
            .send_or_open_with_trust_tracked(peer.short_id, "com.milink.service:shared_channel", vec![1], Some(0x30))
            .unwrap();
        let second_lease = handle
            .send_or_open_with_trust_tracked(peer.short_id, "com.milink.service:shared_channel", vec![2], Some(0x30))
            .unwrap();

        let requests = registration.take_open_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(first_lease, second_lease);
        assert_eq!(first_lease, requests[0].sender.sender().lease_id());
        assert_eq!(requests[0].wire_trust, Some(0x30));
        assert_eq!(requests[0].sender.take_pending(), vec![vec![1], vec![2]]);

        // 建链完成后（PendingPluginChannel 已被取走），后续调用直接追加到已建立邮箱。
        handle
            .send_or_open_with_trust(peer.short_id, "com.milink.service:shared_channel", vec![3], Some(0x30))
            .unwrap();
        assert!(registration.take_open_requests().is_empty());
        assert_eq!(requests[0].sender.take_pending(), vec![vec![3]]);
    }

    #[test]
    fn send_or_open_replaces_terminal_mailbox_and_requeues_route() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["shared_channel"])));
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-did", None).unwrap();
        let registration = handle.register(&peer).unwrap();

        handle
            .send_or_open_with_trust(peer.short_id, "com.milink.service:shared_channel", vec![1], Some(0x30))
            .unwrap();
        let first = registration.take_open_requests().pop().expect("首轮应排队建链");
        let old_sender = first.sender.sender();
        old_sender.close();
        assert!(!old_sender.is_open());

        let (_, receipt) = handle
            .send_or_open_with_receipt(
                peer.short_id,
                "com.milink.service:shared_channel",
                vec![2],
                Some(0x30),
            )
            .unwrap();
        assert!(!receipt.snapshot().state.is_terminal());
        let second = registration.take_open_requests().pop().expect("终止租约应重新排队建链");
        assert_ne!(second.sender.sender().lease_id(), old_sender.lease_id());
        assert_eq!(second.sender.take_pending(), vec![vec![2]]);
    }

    #[test]
    fn session_registration_waker_fires_on_open_topic_and_invalidate() {
        use std::sync::atomic::AtomicUsize;

        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-did", None).unwrap();
        let registration = handle.register(&peer).unwrap();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);
        registration.set_waker(Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        }));

        // 1. 通道开通入队触发唤醒。
        let _sender = handle
            .open_channel(peer.short_id, "fixture-service", None, None)
            .unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        // 2. 主题入队触发唤醒。
        let topic = crate::domain::topic::TopicEnvelope {
            key: crate::domain::topic::TopicKey::Static(42),
            sequence: 1,
            base_data: vec![1],
            extend_data: vec![2],
        };
        let _receipt = handle.enqueue_topic(peer.short_id, topic.clone()).unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 2);

        // 3. 主题广播触发唤醒。
        assert_eq!(handle.broadcast_topic("01020304", topic).unwrap(), 1);
        assert_eq!(wakes.load(Ordering::SeqCst), 3);

        // 4. 会话代次失效触发唤醒。
        handle.invalidate();
        assert_eq!(wakes.load(Ordering::SeqCst), 4);
    }
}
