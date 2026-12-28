//! MessageCenter 主题注册及当前认证路由的有界应答收集。

use super::wire::{self, DynamicTopicRecord, StaticTopicRecord, TopicRecord, MAX_STATIC_BASE_DATA_LEN, MAX_TOPIC_SEQUENCE};
use crate::{
    delivery::{ClaimedDelivery, DeliveryReceipt, PendingDelivery},
    domain::peer::PeerIdentity,
    domain::channel::{AuthenticatedTrust, ChannelDirection, MediumKind, TrustPolicy},
    util::lock_policy::{CriticalMutex, CriticalRwLock},
    wire::sync_frame::build_message_center_sync,
};
use anyhow::{ensure, Result};
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
};

pub use crate::domain::topic::{TopicEnvelope, TopicKey};

impl TopicKey {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Static(id) => ensure!((1..=0xfd).contains(id), "静态 Topic ID 保留或超出线路宽度"),
            Self::Dynamic(name) => {
                ensure!(name.len() <= u8::MAX as usize, "动态 Topic 名称超出线路宽度");
                wire::validate_dynamic_topic_name(name.as_bytes())?;
            }
        }
        Ok(())
    }
}

impl From<TopicRecord> for TopicEnvelope {
    fn from(record: TopicRecord) -> Self {
        match record {
            TopicRecord::Static(record) => Self {
                key: TopicKey::Static(record.topic_id.into()), sequence: record.sequence,
                base_data: record.base_data, extend_data: record.extend_data,
            },
            TopicRecord::Dynamic(record) => Self {
                key: TopicKey::Dynamic(record.topic_name), sequence: record.sequence,
                base_data: Vec::new(), extend_data: record.extend_data,
            },
        }
    }
}

impl TopicEnvelope {
    pub(crate) fn validate(&self) -> Result<()> {
        self.key.validate()?;
        ensure!(self.sequence <= MAX_TOPIC_SEQUENCE, "Topic 序号超出四位");
        match &self.key {
            TopicKey::Static(_) => ensure!((1..=MAX_STATIC_BASE_DATA_LEN).contains(&self.base_data.len()), "静态 Topic baseData 长度无效"),
            TopicKey::Dynamic(_) => ensure!(self.base_data.is_empty(), "动态 Topic 使用名称作为键"),
        }
        ensure!(self.extend_data.len() <= wire::MAX_RX_MESSAGE_CENTER_DATA_LEN, "Topic extendData 超出接收上限");
        Ok(())
    }

    /// 编码为 command-4 同步帧；动态 Topic 使用当前协议路由提供的来源与目标标识。
    pub fn encode_sync(&self, local_id: &str, destination_ids: &[String]) -> Result<Vec<u8>> {
        self.validate()?;
        let data = match &self.key {
            TopicKey::Static(id) => wire::encode_static_topic_message(&[StaticTopicRecord {
                topic_id: *id as u8, sequence: self.sequence, base_data: self.base_data.clone(), extend_data: self.extend_data.clone(),
            }])?,
            TopicKey::Dynamic(name) => wire::encode_addressed_dynamic_topic_message(&DynamicTopicRecord {
                sequence: self.sequence, topic_name: name.clone(), extend_data: self.extend_data.clone(),
            }, local_id, destination_ids)?,
        };
        build_message_center_sync(&data)
    }
}

/// 仅由已经完成逻辑通道认证的协议会话构造；不使用发现短 ID 或账号哈希推断信任。
#[derive(Clone, Debug)]
pub struct TopicRouteContext {
    pub peer: PeerIdentity,
    pub medium: MediumKind,
    pub direction: ChannelDirection,
    pub trust: AuthenticatedTrust,
    pub channel_id: u32,
}

struct ReplyState {
    accepting: bool,
    bytes: usize,
    envelopes: Vec<PendingDelivery<TopicEnvelope>>,
    outcome: Option<LocalOutcome>,
}

struct LocalOutcome {
    expected: TypeId,
    value: Option<Box<dyn Any + Send>>,
}

/// 回调异常退出也会关闭本地结果和线路应答窗口，避免保存的 Context 在其他线程继续使用。
struct CallbackScope(Arc<CriticalMutex<ReplyState>>);

impl CallbackScope {
    fn close(&self) -> (Vec<PendingDelivery<TopicEnvelope>>, Option<Box<dyn Any + Send>>) {
        let mut out = (Vec::new(), None);
        self.0.teardown(|state| {
            state.accepting = false;
            let outgoing = std::mem::take(&mut state.envelopes);
            let local = state.outcome.take().and_then(|outcome| outcome.value);
            out = (outgoing, local);
        });
        out
    }
}

impl Drop for CallbackScope {
    fn drop(&mut self) { drop(self.close()); }
}

#[derive(Clone)]
pub struct TopicContext {
    pub route: TopicRouteContext,
    key: TopicKey,
    sequence: u8,
    replies: Arc<CriticalMutex<ReplyState>>,
}

impl TopicContext {
    /// 旧业务调用者使用的本地结果窗口，不属于线上 Topic 回复。
    #[doc(hidden)]
    pub fn has_local_result(&self) -> bool {
        self.replies.lock().is_ok_and(|state| state.outcome.is_some())
    }

    /// 迁移期同步业务适配：交付一项仅供本地调用者消费的分类结果。
    /// 它不会被编码为线上回复；普通 Topic 回调无需使用，也不拥有此槽位。
    #[doc(hidden)]
    pub fn complete<T: Any + Send>(&self, value: T) -> Result<()> {
        let mut state = self.replies.lock()?;
        ensure!(state.accepting, "Topic 本地结果窗口已关闭");
        let outcome = state.outcome.as_mut().ok_or_else(|| anyhow::anyhow!("当前 Topic 调用没有本地结果接收槽"))?;
        ensure!(outcome.expected == TypeId::of::<T>() && outcome.value.is_none(), "Topic 本地结果类型不匹配或已交付");
        outcome.value = Some(Box::new(value));
        Ok(())
    }

    /// 沿当前认证路由应答同一主题。仅在本次同步业务回调内有效；
    /// 异步发布应使用引擎的主题投递能力，而非持有本次应答槽位。
    pub fn reply(&self, base_data: Vec<u8>, extend_data: Vec<u8>) -> Result<()> {
        self.reply_tracked(base_data, extend_data).map(|_| ())
    }

    /// 应答与主动发布共用交付凭据，但仍保持原线路的回复序号与认证路由。
    pub fn reply_tracked(&self, base_data: Vec<u8>, extend_data: Vec<u8>) -> Result<DeliveryReceipt> {
        let mut state = self.replies.lock()?;
        ensure!(state.accepting, "Topic 回调应答窗口已关闭");
        let len = base_data.len().saturating_add(extend_data.len());
        ensure!(state.envelopes.len() < 32 && state.bytes.saturating_add(len) <= 64 * 1024,
            "Topic 应答队列已满");
        let envelope = TopicEnvelope {
            key: self.key.clone(),
            sequence: self.sequence.wrapping_add(1 + state.envelopes.len() as u8) & MAX_TOPIC_SEQUENCE,
            base_data, extend_data,
        };
        envelope.validate()?;
        // 回复采用发送上限，不将接收兼容长度误用为发送能力。
        ensure!(envelope.extend_data.len() <= 0x3fff, "Topic 应答超出发送长度");
        state.bytes += len;
        let pending = PendingDelivery::new(envelope);
        let receipt = pending.receipt();
        state.envelopes.push(pending);
        Ok(receipt)
    }
}

pub trait TopicHandler: Send + Sync + 'static {
    fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()>;
}

struct RegisteredTopic {
    handler: Arc<dyn TopicHandler>,
    trust: TrustPolicy,
    enabled: AtomicBool,
}

/// 引擎实例的主题注册表。未知主题不触发业务；业务回调不在 Registry 锁内执行。
pub struct TopicRegistry {
    entries: CriticalRwLock<HashMap<TopicKey, Arc<RegisteredTopic>>>,
}

impl Default for TopicRegistry {
    fn default() -> Self {
        Self {
            entries: CriticalRwLock::new(HashMap::new(), "MessageCenter 主题注册表"),
        }
    }
}

impl TopicRegistry {
    pub fn register(&self, key: TopicKey, handler: Arc<dyn TopicHandler>) -> Result<()> {
        self.register_with_policy(key, TrustPolicy::SameAccount, handler)
    }

    pub fn register_with_policy(&self, key: TopicKey, trust: TrustPolicy, handler: Arc<dyn TopicHandler>) -> Result<()> {
        key.validate()?;
        let mut entries = self.entries.write()?;
        ensure!(!entries.contains_key(&key), "Topic 已注册");
        entries.insert(key, Arc::new(RegisteredTopic { handler, trust, enabled: AtomicBool::new(true) }));
        Ok(())
    }

    pub fn contains(&self, key: &TopicKey) -> bool {
        self.entries.read().is_ok_and(|entries| entries.contains_key(key))
    }

    pub fn set_enabled(&self, key: &TopicKey, enabled: bool) -> Result<()> {
        let entry = self.entries.read()?.get(key).cloned().ok_or_else(|| anyhow::anyhow!("Topic 未注册"))?;
        entry.enabled.store(enabled, Ordering::Release);
        Ok(())
    }

    pub fn is_enabled(&self, key: &TopicKey) -> bool {
        self.entries
            .read()
            .is_ok_and(|entries| entries.get(key).is_some_and(|entry| entry.enabled.load(Ordering::Acquire)))
    }

    /// 兼容专用线路上的命名主题。已登记项即使禁用也不会流入旧业务回调。
    pub fn dispatch_named_topic(
        &self,
        route: &TopicRouteContext,
        record: DynamicTopicRecord,
        active: impl Fn() -> bool,
        legacy: impl FnOnce(&str, &str, &[u8]) -> Vec<Vec<u8>>,
    ) -> Result<Vec<TopicEnvelope>> {
        let envelope = TopicEnvelope::from(TopicRecord::Dynamic(record));
        if self.contains(&envelope.key) {
            return self.dispatch_authenticated(route, envelope, active);
        }
        if !active() || route.peer.cert_did.is_empty() || route.channel_id == 0
            || route.trust != AuthenticatedTrust::SameAccount {
            return Ok(Vec::new());
        }
        envelope.validate()?;
        let TopicKey::Dynamic(name) = &envelope.key else { unreachable!() };
        let replies = legacy(name, &route.peer.short_id.to_string(), &envelope.extend_data);
        if !active() { return Ok(Vec::new()); }
        Ok(replies.into_iter().take(32).enumerate().map(|(index, extend_data)| TopicEnvelope {
            key: envelope.key.clone(), sequence: envelope.sequence.wrapping_add(1 + index as u8) & MAX_TOPIC_SEQUENCE,
            base_data: Vec::new(), extend_data,
        }).collect())
    }

    /// 只有有效认证路由可投递业务。回调期间路由失效或服务禁用时丢弃待发送回复。
    pub fn dispatch_authenticated(
        &self, route: &TopicRouteContext, payload: TopicEnvelope, is_active: impl Fn() -> bool,
    ) -> Result<Vec<TopicEnvelope>> {
        self.dispatch_authenticated_tracked(route, payload, is_active)
            .map(|replies| replies.into_iter().map(ClaimedDelivery::into_untracked).collect())
    }

    pub(crate) fn dispatch_authenticated_tracked(
        &self, route: &TopicRouteContext, payload: TopicEnvelope, is_active: impl Fn() -> bool,
    ) -> Result<Vec<ClaimedDelivery<TopicEnvelope>>> {
        self.dispatch_inner(route, payload, is_active, None)
            .map(|(replies, _)| replies.into_iter().filter_map(PendingDelivery::claim).collect())
    }

    /// 迁移期同步适配入口：由注册 Handler 分类后返回本地动作；业务数据不透传到通用协议注册表。
    /// 本地结果只能完成一次，并与线路回复共同受认证、启用及运行代次约束。
    #[doc(hidden)]
    pub fn dispatch_authenticated_with_result<T: Any + Send>(
        &self, route: &TopicRouteContext, payload: TopicEnvelope, is_active: impl Fn() -> bool,
    ) -> Result<(Vec<TopicEnvelope>, Option<T>)> {
        let (replies, local) = self.dispatch_inner(route, payload, is_active,
            Some(LocalOutcome { expected: TypeId::of::<T>(), value: None }))?;
        let local = local.map(|value| value.downcast::<T>().map(|value| *value)
            .map_err(|_| anyhow::anyhow!("Topic 本地结果类型不匹配"))).transpose()?;
        Ok((replies.into_iter().filter_map(PendingDelivery::claim).map(ClaimedDelivery::into_untracked).collect(), local))
    }

    fn dispatch_inner(
        &self, route: &TopicRouteContext, payload: TopicEnvelope, is_active: impl Fn() -> bool,
        outcome: Option<LocalOutcome>,
    ) -> Result<(Vec<PendingDelivery<TopicEnvelope>>, Option<Box<dyn Any + Send>>)> {
        ensure!(is_active() && !route.peer.cert_did.is_empty() && route.channel_id != 0, "MessageCenter 未建立认证路由");
        payload.validate()?;
        let Some(entry) = self.entries.read()?.get(&payload.key).cloned() else { return Ok((Vec::new(), None)); };
        if !entry.enabled.load(Ordering::Acquire) { return Ok((Vec::new(), None)); }
        ensure!(entry.trust != TrustPolicy::SameAccount || route.trust == AuthenticatedTrust::SameAccount, "Topic 未满足同账号信任要求");
        let replies = Arc::new(CriticalMutex::new(
            ReplyState { accepting: true, bytes: 0, envelopes: Vec::new(), outcome },
            "Topic 回调应答状态",
        ));
        let context = TopicContext {
            route: route.clone(), key: payload.key.clone(), sequence: payload.sequence,
            replies: replies.clone(),
        };
        let scope = CallbackScope(replies);
        let result = entry.handler.on_payload(&context, payload);
        let (outgoing, local) = scope.close();
        result?;
        if !is_active() || !entry.enabled.load(Ordering::Acquire) { return Ok((Vec::new(), None)); }
        Ok((outgoing, local))
    }
}

/// Topic 发布序号属于运行代次；重启须构造新的序号表。
pub struct TopicSequencer(CriticalMutex<HashMap<TopicKey, u8>>);

impl Default for TopicSequencer {
    fn default() -> Self {
        Self(CriticalMutex::new(HashMap::new(), "Topic 发布序号表"))
    }
}

impl TopicSequencer {
    pub fn next(&self, key: TopicKey) -> Result<u8> {
        key.validate()?;
        let mut sequences = self.0.lock()?;
        let value = sequences.entry(key).or_insert(0);
        let next = *value;
        *value = value.wrapping_add(1) & MAX_TOPIC_SEQUENCE;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use super::*;
    use crate::domain::peer::ShortDeviceId;

    #[derive(Default)]
    struct Handler(Mutex<Vec<TopicContext>>);
    impl TopicHandler for Handler {
        fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
            self.0.lock().unwrap().push(ctx.clone());
            ctx.reply(payload.base_data, payload.extend_data)?;
            Ok(())
        }
    }

    fn route(trust: AuthenticatedTrust) -> TopicRouteContext {
        TopicRouteContext {
            peer: PeerIdentity { short_id: ShortDeviceId::from_bytes([1,2,3,4]), cert_did: "fixture-cert".into(), endpoint: None },
            medium: MediumKind::Wlan, direction: ChannelDirection::Inbound, trust, channel_id: 2,
        }
    }

    #[test]
    fn tracked_reply_reports_actual_submission_or_revocation() {
        use crate::sdk::DeliveryState;
        #[derive(Default)]
        struct Probe(Mutex<Option<DeliveryReceipt>>);
        impl TopicHandler for Probe {
            fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
                *self.0.lock().unwrap() = Some(ctx.reply_tracked(payload.base_data, payload.extend_data)?);
                Ok(())
            }
        }
        let topics = TopicRegistry::default();
        let key = TopicKey::Dynamic("fixture.topic".into());
        let probe = Arc::new(Probe::default());
        topics.register(key.clone(), probe.clone()).unwrap();
        let envelope = TopicEnvelope { key, sequence: 15, base_data: vec![], extend_data: vec![1] };
        let route = route(AuthenticatedTrust::SameAccount);
        let claims = topics.dispatch_authenticated_tracked(&route, envelope.clone(), || true).unwrap();
        let receipt = probe.0.lock().unwrap().clone().unwrap();
        assert_eq!(receipt.snapshot().state, DeliveryState::Claimed);
        claims.into_iter().next().unwrap().submit_with(|reply| {
            assert_eq!(reply.sequence, 0);
            Ok::<_, std::io::Error>(())
        }).unwrap();
        assert_eq!(receipt.snapshot().state, DeliveryState::Submitted);
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let claims = topics.dispatch_authenticated_tracked(&route, envelope, || checks.fetch_add(1, Ordering::AcqRel) == 0).unwrap();
        assert!(claims.is_empty());
        assert_eq!(probe.0.lock().unwrap().as_ref().unwrap().snapshot().state, DeliveryState::NotSent);
    }

    struct LocalActionProbe {
        last_context: Mutex<Option<TopicContext>>,
        invalidate: AtomicBool,
        active: AtomicBool,
    }

    struct PanickingHandler(Mutex<Option<TopicContext>>);

    impl TopicHandler for PanickingHandler {
        fn on_payload(&self, ctx: &TopicContext, _: TopicEnvelope) -> Result<()> {
            *self.0.lock().unwrap() = Some(ctx.clone());
            ctx.complete(9u8)?;
            panic!("模拟业务异常退出");
        }
    }

    #[test]
    fn callback_unwind_closes_retained_context() {
        let topics = TopicRegistry::default();
        let key = TopicKey::Static(41);
        let handler = Arc::new(PanickingHandler(Mutex::new(None)));
        topics.register(key.clone(), handler.clone()).unwrap();
        let payload = TopicEnvelope { key, sequence: 0, base_data: vec![9], extend_data: Vec::new() };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            topics.dispatch_authenticated_with_result::<u8>(&route(AuthenticatedTrust::SameAccount), payload, || true)
        }));
        assert!(result.is_err());
        let held = handler.0.lock().unwrap().clone().unwrap();
        assert!(held.complete(1u8).is_err());
        assert!(held.reply(vec![1], vec![]).is_err());
    }

    impl TopicHandler for LocalActionProbe {
        fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
            assert!(ctx.complete(String::from("错误结果类型")).is_err());
            ctx.complete(payload.base_data[0])?;
            assert!(ctx.complete(0u8).is_err());
            ctx.reply(payload.base_data, payload.extend_data)?;
            *self.last_context.lock().unwrap() = Some(ctx.clone());
            if self.invalidate.load(Ordering::Acquire) { self.active.store(false, Ordering::Release); }
            Ok(())
        }
    }

    #[test]
    fn local_outcome_is_typed_one_shot_and_does_not_escape_callback_generation() {
        let registry = TopicRegistry::default();
        let key = TopicKey::Static(42);
        let handler = Arc::new(LocalActionProbe { last_context: Mutex::new(None), invalidate: AtomicBool::new(false), active: AtomicBool::new(true) });
        registry.register(key.clone(), handler.clone()).unwrap();
        let route = route(AuthenticatedTrust::SameAccount);
        let payload = TopicEnvelope { key: key.clone(), sequence: 0, base_data: vec![9], extend_data: vec![5] };
        assert!(registry.dispatch_authenticated(&route, payload.clone(), || true).is_err());
        assert!(registry.dispatch_authenticated_with_result::<i32>(&route, payload.clone(), || true).is_err());
        let (replies, outcome) = registry.dispatch_authenticated_with_result::<u8>(&route, payload.clone(), || true).unwrap();
        assert_eq!(outcome, Some(9));
        assert_eq!(replies, [TopicEnvelope { sequence: 1, ..payload.clone() }]);
        assert!(handler.last_context.lock().unwrap().as_ref().unwrap().complete(3u8).is_err());

        handler.invalidate.store(true, Ordering::Release);
        let (replies, outcome) = registry.dispatch_authenticated_with_result::<u8>(&route, payload.clone(), || handler.active.load(Ordering::Acquire)).unwrap();
        assert!(replies.is_empty() && outcome.is_none());

        let checks = std::sync::atomic::AtomicUsize::new(0);
        let (replies, outcome) = registry.dispatch_authenticated_with_result::<u8>(&route, payload, || {
            if checks.fetch_add(1, Ordering::AcqRel) == 1 { registry.set_enabled(&key, false).unwrap(); }
            true
        }).unwrap();
        assert!(replies.is_empty() && outcome.is_none());
    }

    #[test]
    fn registry_requires_authentication_exact_topic_and_active_generation() {
        let registry = TopicRegistry::default();
        let handler = Arc::new(Handler::default());
        let key = TopicKey::Dynamic("fixture.topic".into());
        registry.register(key.clone(), handler.clone()).unwrap();
        assert!(registry.register(key.clone(), handler.clone()).is_err());
        let envelope = TopicEnvelope { key: key.clone(), sequence: 15, base_data: vec![], extend_data: vec![1] };
        assert!(registry.dispatch_authenticated(&route(AuthenticatedTrust::D2d), envelope.clone(), || true).is_err());
        assert!(registry.dispatch_authenticated(&route(AuthenticatedTrust::SameAccount), envelope.clone(), || false).is_err());
        let mut unauthenticated = route(AuthenticatedTrust::SameAccount);
        unauthenticated.peer.cert_did.clear();
        assert!(registry.dispatch_authenticated(&unauthenticated, envelope.clone(), || true).is_err());
        assert!(registry.dispatch_authenticated(&route(AuthenticatedTrust::SameAccount),
            TopicEnvelope { key: TopicKey::Dynamic("fixture".into()), ..envelope.clone() }, || true).unwrap().is_empty());
        assert!(handler.0.lock().unwrap().is_empty());

        let replies = registry.dispatch_authenticated(&route(AuthenticatedTrust::SameAccount), envelope.clone(), || true).unwrap();
        assert_eq!(replies, [TopicEnvelope { sequence: 0, ..envelope.clone() }]);
        let held = handler.0.lock().unwrap()[0].clone();
        assert!(held.reply(vec![], vec![2]).is_err());
        registry.set_enabled(&key, false).unwrap();
        assert!(registry.dispatch_authenticated(&route(AuthenticatedTrust::SameAccount), envelope, || true).unwrap().is_empty());
        assert_eq!(handler.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn named_topic_fallback_respects_registration_trust_sequence_and_revocation() {
        let topics = TopicRegistry::default();
        let record = DynamicTopicRecord {
            topic_name: "fixture.legacy".into(), sequence: 15, extend_data: vec![7],
        };
        let trusted = route(AuthenticatedTrust::SameAccount);
        let replies = topics.dispatch_named_topic(&trusted, record.clone(), || true, |name, _, data| {
            assert_eq!(name, "fixture.legacy");
            assert_eq!(data, [7]);
            vec![vec![8], vec![9]]
        }).unwrap();
        assert_eq!((replies[0].sequence, replies[1].sequence), (0, 1));
        let active = AtomicBool::new(true);
        let revoked = topics.dispatch_named_topic(&trusted, record.clone(), || active.load(Ordering::Acquire), |_, _, _| {
            active.store(false, Ordering::Release);
            vec![vec![8]]
        }).unwrap();
        assert!(revoked.is_empty());
        let denied = topics.dispatch_named_topic(&route(AuthenticatedTrust::D2d), record.clone(),
            || true, |_, _, _| panic!("未验证同账号")).unwrap();
        assert!(denied.is_empty());
        let key = TopicKey::Dynamic(record.topic_name.clone());
        topics.register(key.clone(), Arc::new(Handler::default())).unwrap();
        topics.set_enabled(&key, false).unwrap();
        let disabled = topics.dispatch_named_topic(&trusted, record, || true,
            |_, _, _| panic!("禁用后不能回落到旧回调")).unwrap();
        assert!(disabled.is_empty());
    }

    #[test]
    fn static_topics_and_publication_sequence_are_instance_local() {
        let key = TopicKey::Static(7);
        let first = TopicSequencer::default();
        let second = TopicSequencer::default();
        for sequence in 0..=15 { assert_eq!(first.next(key.clone()).unwrap(), sequence); }
        assert_eq!(first.next(key.clone()).unwrap(), 0);
        assert_eq!(second.next(key.clone()).unwrap(), 0);

        let registry = TopicRegistry::default();
        let handler = Arc::new(Handler::default());
        registry.register(key.clone(), handler).unwrap();
        let payload = TopicEnvelope { key, sequence: 4, base_data: vec![9], extend_data: vec![1,2,3] };
        let sync = payload.encode_sync("fixture-local", &[]).unwrap();
        let decoded = wire::decode_compatible_topic_sync_records(&sync).unwrap();
        assert_eq!(TopicEnvelope::from(decoded[0].clone()), payload);
        let replies = registry.dispatch_authenticated(&route(AuthenticatedTrust::SameAccount), payload.clone(), || true).unwrap();
        assert_eq!(replies, [TopicEnvelope { sequence: 5, ..payload }]);
    }
}
