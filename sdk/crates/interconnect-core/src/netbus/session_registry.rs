//! 插件出站队列只投递给已注册的、同设备同服务的通道。

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use crate::netbus::peer::{canonical_peer_key, PeerIdentity, ShortDeviceId};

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

type RouteKey = (String, String);
type Mailbox = Arc<Mutex<VecDeque<Vec<u8>>>>;

/// 通道租约的不可操作标识，用于关联异步事件。不持有消息数据，也不能通过它发送或关闭通道。
#[derive(Clone)]
pub struct ChannelLeaseId(std::sync::Weak<Mutex<VecDeque<Vec<u8>>>>);

impl PartialEq for ChannelLeaseId {
    fn eq(&self, other: &Self) -> bool { self.0.ptr_eq(&other.0) }
}

impl Eq for ChannelLeaseId {}

impl std::fmt::Debug for ChannelLeaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChannelLeaseId(..)")
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ChannelSendError {
    Closed(Vec<u8>),
    Backpressure(Vec<u8>),
}

impl ChannelSendError {
    pub fn into_payload(self) -> Vec<u8> {
        match self {
            Self::Closed(bytes) | Self::Backpressure(bytes) => bytes,
        }
    }
}

impl std::fmt::Display for ChannelSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed(_) => "通道已关闭",
            Self::Backpressure(_) => "通道发送队列已满",
        })
    }
}

impl std::error::Error for ChannelSendError {}

fn push_bounded(
    mailbox: &Mailbox,
    limits: QueueLimits,
    bytes: Vec<u8>,
) -> Result<(), ChannelSendError> {
    let mut queue = mailbox.lock().unwrap_or_else(|e| e.into_inner());
    if !can_accept(&queue, limits, bytes.len()) {
        return Err(ChannelSendError::Backpressure(bytes));
    }
    queue.push_back(bytes);
    Ok(())
}

fn can_accept(queue: &VecDeque<Vec<u8>>, limits: QueueLimits, size: usize) -> bool {
    let used = queue
        .iter()
        .fold(0usize, |total, item| total.saturating_add(item.len()));
    queue.len() < limits.messages && size <= limits.bytes.saturating_sub(used)
}

#[derive(Clone)]
pub struct PluginRoutes {
    routes: Arc<Mutex<HashMap<RouteKey, Mailbox>>>,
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
        ChannelLeaseId(Arc::downgrade(&self.mailbox))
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
            && self
                .registry
                .routes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox))
    }

    /// 成功只代表字节已进入该通道的有限队列。失败时返回原始载荷。
    pub fn send(&self, payload: Vec<u8>) -> Result<(), ChannelSendError> {
        let routes = self
            .registry
            .routes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.registry.is_active()
            || !routes
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox))
        {
            return Err(ChannelSendError::Closed(payload));
        }
        push_bounded(&self.mailbox, self.registry.policy.limits, payload)
    }

    pub fn close(&self) {
        let mut routes = self
            .registry
            .routes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if routes
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox))
        {
            routes.remove(&self.key);
        }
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
        let key = (canonical_peer_key(peer), self.policy.key(service));
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        let mailbox = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(previous) = self
            .is_active()
            .then(|| routes.insert(key.clone(), mailbox.clone()))
            .flatten()
        {
            // 路由切换时保留仍未由旧通道取出的待发送数据。
            let mut previous = previous.lock().unwrap_or_else(|e| e.into_inner());
            mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&mut previous);
        }
        PluginRouteGuard {
            registry: self.clone(),
            key,
            mailbox,
        }
    }

    pub fn active(&self) -> Vec<RouteKey> {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// 查询当前通道的受限发送句柄；应用在锁外读取业务队列。
    pub fn sender_for(&self, peer: &str, service: &str) -> Option<ChannelSender> {
        let key = (canonical_peer_key(peer), self.policy.key(service));
        let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_active() {
            return None;
        }
        let mailbox = routes.get(&key)?.clone();
        Some(ChannelSender {
            registry: self.clone(),
            key,
            mailbox,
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
        let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        let matching: Vec<_> = routes
            .iter()
            .filter(|((_, name), _)| *name == key)
            .map(|(_, mailbox)| mailbox)
            .collect();
        if !self.is_active() || matching.is_empty() {
            return Err(ChannelSendError::Closed(payload));
        }
        if matching.iter().any(|mailbox| {
            let queue = mailbox.lock().unwrap_or_else(|e| e.into_inner());
            !can_accept(&queue, self.policy.limits, payload.len())
        }) {
            return Err(ChannelSendError::Backpressure(payload));
        }
        for mailbox in &matching {
            let mut queue = mailbox.lock().unwrap_or_else(|e| e.into_inner());
            queue.push_back(payload.clone());
        }
        Ok(matching.len())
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

#[derive(Default)]
struct PeerMailbox {
    opens: VecDeque<PendingPluginChannel>,
    prefer_topics: bool,
}

impl PeerMailbox {
    fn append(&mut self, previous: &mut Self) {
        self.opens.append(&mut previous.opens);
    }
}

type OpenMailbox = Arc<Mutex<PeerMailbox>>;

/// 宿主可跨线程请求业务通道，真正的握手及 I/O 仍由已认证的物理会话线程执行。
#[derive(Clone, Default)]
pub struct SessionHandle {
    sessions: Arc<Mutex<HashMap<ShortDeviceId, PeerSessions>>>,
    pub routes: PluginRoutes,
}

struct PeerSessions {
    identity: PeerIdentity,
    connections: Vec<OpenMailbox>,
    topic_only: Vec<OpenMailbox>,
    direct_only: Vec<OpenMailbox>,
    topics: VecDeque<crate::message_center::TopicEnvelope>,
}

pub struct SessionRegistration {
    owner: SessionHandle,
    peer: ShortDeviceId,
    mailbox: OpenMailbox,
    mode: RegistrationMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegistrationMode { Full, Topics, Direct }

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
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        self.routes.active.store(false, Ordering::Release);
        sessions.clear();
        self.routes
            .routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 禁用服务时清理所有具体通道及尚未协商的请求；之后重新启用不会复活旧句柄。
    pub fn close_service(&self, service: &str) {
        let key = self.routes.policy.key(service);
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        self.routes
            .routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(_, name), _| name != &key);
        for entry in sessions.values() {
            for mailbox in &entry.connections {
                mailbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .opens
                    .retain(|pending| self.routes.policy.key(&pending.service_name) != key);
            }
        }
    }

    pub fn active_peers(&self) -> Vec<ShortDeviceId> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect()
    }

    pub fn peer_identity(&self, peer: ShortDeviceId) -> Option<PeerIdentity> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer)
            .map(|entry| entry.identity.clone())
    }

    /// 兼容旧字符串调用。完整证书标识优先精确匹配，不把未知 DID 的前四字节当成其他已认证对端。
    pub fn resolve_authenticated_peer(&self, value: &str) -> Option<PeerIdentity> {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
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
    }

    /// 只有已完成认证的物理会话才可注册。不同证书身份占用同一短 ID 时拒绝歧义。
    pub fn register(&self, peer: &PeerIdentity) -> anyhow::Result<SessionRegistration> {
        self.register_with_mode(peer, RegistrationMode::Full, false)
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
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(self.is_active(), "会话运行代次已经结束");
        anyhow::ensure!(!peer.cert_did.trim().is_empty(), "缺少已认证对端的完整身份");
        let mailbox = Arc::new(Mutex::new(PeerMailbox {
            prefer_topics,
            ..Default::default()
        }));
        let entry = sessions
            .entry(peer.short_id)
            .or_insert_with(|| PeerSessions {
                identity: peer.clone(),
                connections: Vec::new(),
                topic_only: Vec::new(),
                direct_only: Vec::new(),
                topics: VecDeque::new(),
            });
        anyhow::ensure!(
            entry.identity.cert_did == peer.cert_did,
            "对端短 ID 对应多个证书身份"
        );
        if mode != RegistrationMode::Direct || (entry.connections.is_empty() && entry.topic_only.is_empty()) {
            entry.identity = peer.clone();
        }
        let connections = match mode {
            RegistrationMode::Full => &mut entry.connections,
            RegistrationMode::Topics => &mut entry.topic_only,
            RegistrationMode::Direct => &mut entry.direct_only,
        };
        if let Some(previous) = connections.last() {
            mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&mut previous.lock().unwrap_or_else(|e| e.into_inner()));
        }
        connections.push(mailbox.clone());
        Ok(SessionRegistration {
            owner: self.clone(),
            peer: peer.short_id,
            mailbox,
            mode,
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
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_active() {
            return Err(ChannelSendError::Closed(bytes));
        }
        let key = (peer.to_string(), self.routes.policy.key(service));
        let mut routes = self.routes.routes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mailbox) = routes.get(&key) {
            return push_bounded(mailbox, self.routes.policy.limits, bytes);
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
        let mut pending = open_mailbox.lock().unwrap_or_else(|e| e.into_inner());
        if pending.opens.len() >= self.routes.policy.limits.messages {
            return Err(ChannelSendError::Backpressure(bytes));
        }
        let mailbox = Arc::new(Mutex::new(VecDeque::new()));
        push_bounded(&mailbox, self.routes.policy.limits, bytes)?;
        routes.insert(key.clone(), mailbox.clone());
        pending.opens.push_back(PendingPluginChannel {
            service_name: service.into(),
            wire_trust: None,
            sender: PluginRouteGuard {
                registry: self.routes.clone(),
                key,
                mailbox,
            },
        });
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn open_stream(
        &self,
        peer: ShortDeviceId,
        service: &str,
    ) -> anyhow::Result<ChannelSender> {
        self.open_channel(peer, service, None, None)
    }

    /// 请求新通道，不发送占位消息；租约可用于取消尚未完成的协商。
    pub(crate) fn open_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
        initial_payload: Option<Vec<u8>>,
        wire_trust: Option<u32>,
    ) -> anyhow::Result<ChannelSender> {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(self.is_active(), "流通道运行代次已结束");
        let key = (peer.to_string(), self.routes.policy.key(service));
        anyhow::ensure!(
            self.routes.policy.auto_open.contains(&key.1),
            "流服务未注册"
        );
        let open_mailbox = sessions
            .get(&peer)
            .and_then(|entry| entry.connections.last())
            .ok_or_else(|| anyhow::anyhow!("流通道对端未认证"))?;
        let mut routes = self.routes.routes.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(!routes.contains_key(&key), "该对端已有流通道或正在协商");
        let mut pending = open_mailbox.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(
            pending.opens.len() < self.routes.policy.limits.messages,
            "通道协商队列已满"
        );
        let mailbox = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(payload) = initial_payload {
            push_bounded(&mailbox, self.routes.policy.limits, payload)
                .map_err(|_| anyhow::anyhow!("通道初始消息超出容量"))?;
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
        Ok(sender)
    }

    pub(crate) fn enqueue_topic(
        &self,
        peer: ShortDeviceId,
        envelope: crate::message_center::TopicEnvelope,
    ) -> anyhow::Result<()> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(self.is_active(), "Topic 运行代次已结束");
        let entry = sessions
            .get_mut(&peer)
            .filter(|entry| !entry.connections.is_empty() || !entry.topic_only.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Topic 对端未认证"))?;
        ensure_topic_capacity(entry, &envelope, self.routes.policy.limits)?;
        entry.topics.push_back(envelope);
        Ok(())
    }

    /// 一次广播在当前认证对端集合中全有或全无入队；返回接受发布的对端数量。
    pub(crate) fn broadcast_topic(
        &self,
        local_id: &str,
        envelope: crate::message_center::TopicEnvelope,
    ) -> anyhow::Result<usize> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(self.is_active(), "Topic 运行代次已结束");
        let has_topics = |entry: &PeerSessions| !entry.connections.is_empty() || !entry.topic_only.is_empty();
        for (peer, entry) in sessions.iter().filter(|(_, entry)| has_topics(entry)) {
            ensure_topic_capacity(entry, &envelope, self.routes.policy.limits)?;
            envelope.encode_sync(local_id, &[peer.to_string()])?;
        }
        let mut accepted = 0;
        for entry in sessions.values_mut().filter(|entry| has_topics(entry)) {
            entry.topics.push_back(envelope.clone());
            accepted += 1;
        }
        Ok(accepted)
    }

    pub(crate) fn clear_topic(&self, key: &crate::message_center::TopicKey) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        for entry in sessions.values_mut() {
            entry.topics.retain(|topic| &topic.key != key);
        }
    }
}

fn ensure_topic_capacity(
    entry: &PeerSessions,
    envelope: &crate::message_center::TopicEnvelope,
    limits: QueueLimits,
) -> anyhow::Result<()> {
    let size = envelope
        .base_data
        .len()
        .saturating_add(envelope.extend_data.len());
    let used = entry.topics.iter().fold(0usize, |total, topic| {
        total
            .saturating_add(topic.base_data.len())
            .saturating_add(topic.extend_data.len())
    });
    anyhow::ensure!(
        entry.topics.len() < limits.messages && size <= limits.bytes.saturating_sub(used),
        "Topic 发送队列已满"
    );
    Ok(())
}

impl SessionRegistration {
    pub fn take_open_requests(&self) -> Vec<PendingPluginChannel> {
        if !self.owner.is_active() || self.mode != RegistrationMode::Full {
            return Vec::new();
        }
        self.mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .opens
            .drain(..)
            .collect()
    }

    pub fn take_topics(&self) -> Vec<crate::message_center::TopicEnvelope> {
        if self.mode == RegistrationMode::Direct { return Vec::new(); }
        let mut sessions = self
            .owner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
            .find(|mailbox| {
                mailbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .prefer_topics
            })
            .or_else(|| entry.connections.last())
            .or_else(|| entry.topic_only.last())
            .is_some_and(|mailbox| Arc::ptr_eq(mailbox, &self.mailbox))
        {
            return Vec::new();
        }
        entry.topics.drain(..).collect()
    }
}

impl Drop for SessionRegistration {
    fn drop(&mut self) {
        let mut sessions = self
            .owner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = sessions.get_mut(&self.peer) {
            let connections = match self.mode {
                RegistrationMode::Full => &mut entry.connections,
                RegistrationMode::Topics => &mut entry.topic_only,
                RegistrationMode::Direct => &mut entry.direct_only,
            };
            connections.retain(|mailbox| !Arc::ptr_eq(mailbox, &self.mailbox));
            if let Some(next) = connections.last() {
                next.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append(&mut self.mailbox.lock().unwrap_or_else(|e| e.into_inner()));
            }
            // 只支持 Topic 的 BLE 链路仍在时，也不能继续使用最后一条 WLAN 物理会话的 RPC/Stream 邮箱。
            if entry.connections.is_empty() && entry.direct_only.is_empty() && self.mode != RegistrationMode::Topics {
                let peer = self.peer.to_string();
                self.owner
                    .routes
                    .routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(key, _), _| key != &peer);
            }
            if entry.connections.is_empty() && entry.topic_only.is_empty() {
                entry.topics.clear();
            }
            if entry.connections.is_empty() && entry.topic_only.is_empty() && entry.direct_only.is_empty() {
                sessions.remove(&self.peer);
            }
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
        self.registry.is_active()
            && self
                .registry
                .routes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&self.key)
                .is_some_and(|mailbox| Arc::ptr_eq(mailbox, &self.mailbox))
    }

    pub fn take_pending(&self) -> Vec<Vec<u8>> {
        let routes = self
            .registry
            .routes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.registry.is_active()
            || !routes
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.mailbox))
        {
            return Vec::new();
        }
        self.mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }
}

impl Drop for PluginRouteGuard {
    fn drop(&mut self) {
        let mut routes = self
            .registry
            .routes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if routes
            .get(&self.key)
            .is_some_and(|mailbox| Arc::ptr_eq(mailbox, &self.mailbox))
        {
            routes.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let topic = crate::message_center::TopicEnvelope {
            key: crate::message_center::TopicKey::Static(42),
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
    fn direct_service_root_reserves_identity_without_message_center_mailboxes() {
        let handle = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-service"])));
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-direct-cert", None).unwrap();
        let other = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-other-cert", None).unwrap();
        let direct = handle.register_direct_session(&peer).unwrap();
        let topic = crate::message_center::TopicEnvelope {
            key: crate::message_center::TopicKey::Static(42), sequence: 0,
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
        let publication = crate::message_center::TopicEnvelope {
            key: crate::message_center::TopicKey::Static(42),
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
        let first = handle.open_stream(peer.short_id, "fixture-stream").unwrap();
        first.close();
        let second = handle.open_stream(peer.short_id, "fixture-stream").unwrap();
        second.close();
        assert!(handle.open_stream(peer.short_id, "fixture-stream").is_err());
        let requests = registration.take_open_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(
            |request| !request.sender.is_current() && request.sender.take_pending().is_empty()
        ));
        let third = handle.open_stream(peer.short_id, "fixture-stream").unwrap();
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
}
