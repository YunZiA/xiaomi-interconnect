//! 独立的逻辑服务注册表。查找与启停属于注册表，业务回调始终在注册锁外执行。

use super::context::{ChannelContext, ChannelSender, CloseReason, StreamContext};
use crate::domain::channel::{AuthenticatedTrust, MediumKind};
use crate::{channel_rpc::{ChannelSocketConnection, EncryptedChannelStream}, driver_api::StopToken};
use anyhow::{ensure, Result};
use std::collections::{HashMap, HashSet};
use crate::util::lock_policy::{CriticalRwLock, LatchMutex};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

pub use crate::domain::channel::{MediumPolicy, TrustPolicy};

/// 逻辑服务的准入策略与空闲超时配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelProfile {
    pub trust_policy: TrustPolicy,
    pub medium_policy: MediumPolicy,
    /// 通道无有效流量时的空闲超时时长；注册时不允许为零。
    pub idle_timeout: Duration,
}

/// 已认证同网试探可模拟的建连拒绝原因。数值来自互联通信服务 6.0.510 的状态表。
/// 仅用于显式登记的试探线路，不代表本机实际的无线资源状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum LanFallbackProbeStatus {
    #[default]
    ChannelNotSupported = 52020,
    P2pInUse = 26009,
    P2pCreatedByOther = 15035,
    LocalApInUse = 26013,
}

/// 已认证 WLAN 路由的线路兼容参数，不改变服务认证及介质准入策略。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WlanChannelProfile {
    pub app_id: Option<String>,
    pub platform_type: u32,
    pub proxy_conn_type: u32,
    /// 只允许这些完整的 WLAN 线路服务名。空列表沿用注册表的别名匹配。
    /// 规范名称仍用于内部路由和租约，不能替代对端报文中的完整名称。
    pub allowed_wire_services: Vec<String>,
    /// 在同一局域网内仍必须走 Wi-Fi Direct 的完整线路服务名。
    /// 空列表表示同网优先沿用 WLAN，由调用方的直连偏好决定是否升级。
    pub p2p_required_wire_services: Vec<String>,
    pub allowed_wire_trust_levels: Vec<u32>,
    pub default_wire_trust: u32,
    /// 线路 SyncInfo/Request 的回传超时值（毫秒），不改变本地协商资源上限。
    pub wire_timeout_ms: u32,
    /// 出站开通等待上限；需要介质回退的业务可缩短等待时间，不改变线路认证要求。
    pub outbound_open_timeout: Duration,
    pub further_confirm: bool,
    /// 仅明确登记的服务可接受旧端口应答省略用户密钥的格式。
    pub compatible_socket_response: bool,
    /// 部分旧 RPC 业务返回未套 Packet::Bytes 的已加密业务正文。
    pub allow_unwrapped_rpc: bool,
    /// 允许对端在已认证 WLAN 物理会话上以 `WIFI_P2P (32)` 或 `ServerQuery` 试探升级时，
    /// 忽略升级查询并继续在当前 WLAN 会话上完成数据 Socket 协商（不执行隐式切网）。
    pub accept_p2p_upgrade_fallback: bool,
    /// 当已认证 WLAN 会话上的对端请求 `WIFI_P2P (32)` 或携带 `ServerQuery` 且平台具备 P2P 能力时，
    /// 是否允许按策略应答 `ServerQuery` 并在收到 `ServerAvailable` 后升级至手机 GO 组。
    pub allow_p2p_upgrade: bool,
    /// 当收到该完整服务名的 `WIFI_P2P (32)` 请求且物理网卡掩码证明双方同网且偏好非 `Always` 时，
    /// 立即回复 `52020`（`channel not support`）促使对端改走 WLAN（`medium 128`）。
    pub lan_fallback_wire_service: Option<String>,
    /// 仅在自动模式下试探同网回退的另一个完整服务名。`None` 关闭试探，不影响已验证的回退线路。
    pub lan_fallback_probe_wire_service: Option<String>,
    /// 只影响上面的试探线路，常规回退始终使用 52020。
    pub lan_fallback_probe_status: LanFallbackProbeStatus,
}

impl Default for WlanChannelProfile {
    fn default() -> Self {
        Self {
            app_id: None,
            platform_type: 1,
            proxy_conn_type: 2,
            allowed_wire_services: Vec::new(),
            p2p_required_wire_services: Vec::new(),
            allowed_wire_trust_levels: vec![0x10],
            default_wire_trust: 0x10,
            wire_timeout_ms: 10_000,
            outbound_open_timeout: Duration::from_secs(30),
            further_confirm: true,
            compatible_socket_response: false,
            allow_unwrapped_rpc: false,
            accept_p2p_upgrade_fallback: false,
            allow_p2p_upgrade: false,
            lan_fallback_wire_service: None,
            lan_fallback_probe_wire_service: None,
            lan_fallback_probe_status: LanFallbackProbeStatus::default(),
        }
    }
}

impl WlanChannelProfile {
    pub(crate) fn permits_wire_service(&self, service: &str) -> bool {
        self.allowed_wire_services.is_empty() || self.allowed_wire_services.iter().any(|name| name == service)
    }

    /// 返回当前完整线路是否要求同网也优先完成 Wi-Fi Direct 升级。
    pub(crate) fn requires_p2p_on_lan(&self, service: &str) -> bool {
        self.p2p_required_wire_services.iter().any(|name| name == service)
    }

    /// 返回当前完整线路是否允许承载 P2P `ServerQuery` 升级请求（显式开启降级回退或同网必需 P2P）。
    pub(crate) fn accepts_p2p_upgrade_request(&self, service: &str) -> bool {
        self.accept_p2p_upgrade_fallback || self.requires_p2p_on_lan(service)
    }

    pub(crate) fn wire_trust(&self, requested: Option<u32>) -> Result<u32> {
        let trust = requested.unwrap_or(self.default_wire_trust);
        ensure!(self.allowed_wire_trust_levels.contains(&trust), "未登记的 WLAN 线路信任值");
        Ok(trust)
    }
}

/// 随服务声明附加到 mDNS 发现广播的 TLV 扩展记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdvExtensionRecord {
    pub tag: u8,
    /// 扩展载荷字节；受线路单字节长度限制，不得超过 255 字节。
    pub payload: Vec<u8>,
}

/// 逻辑服务的规范描述、别名、能力位与广播扩展。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceSpec {
    /// 规范服务名，作为注册表中的唯一主键及路由归一化结果；不能为空。
    pub canonical_name: String,
    /// 别名为完整名称或显式注册的裸名称。未注册的前缀/子串不构成服务。
    pub aliases: Vec<String>,
    /// 本服务贡献给设备能力位图的掩码；仅在服务处于启用状态时聚合。
    pub capability_mask: u32,
    pub profile: ChannelProfile,
    pub mdns_extensions: Vec<AdvExtensionRecord>,
}

/// 面向请求-响应语义的逻辑 RPC 通道处理器契约。
///
/// 同一逻辑服务可同时服务多条并发通道，所有回调均在注册表锁外执行。
pub trait RpcChannelHandler: Send + Sync + 'static {
    /// 通道完成准入并在工作线程就绪后触发一次。
    fn on_open(&self, _ctx: &ChannelContext) {}
    /// 原生 RPC 工作线程可安装独占的周期回调。回调先于邮箱发送轮询，
    /// 用于有启动消息、阶段门禁和定时业务请求的服务；返回的消息由同一线程发送。
    fn worker_poll(&self, _ctx: &ChannelContext) -> Option<RpcWorkerPoll> { None }
    /// 收到对端发送的业务载荷；返回的每个元素将依次加密发送回对端，返回错误将终止该通道。
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>>;
    /// 工作线程提交业务包后同步通知。成功只代表本地传输接受，不能推断对端业务结果。
    fn on_send_result(&self, _ctx: &ChannelContext, _payload: &[u8], _submitted: bool) {}
    /// 通道关闭或 `RpcChannel` 释放时保证至多触发一次。
    fn on_close(&self, _ctx: &ChannelContext, _reason: CloseReason) {}
}

/// 单条 RPC 工作线程独占的业务轮询状态；不要求服务在全局表保存协议阶段。
pub type RpcWorkerPoll = Box<dyn FnMut() -> Result<Vec<Vec<u8>>>>;

/// 同一逻辑服务只能注册一种线路处理器。未声明协议判别字段时不混合分派。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceChannelKind {
    Rpc,
    Stream,
}

/// 面向长连接或大块字节流传输的加密流通道处理器契约。
pub trait StreamChannelHandler: Send + Sync + 'static {
    /// 独占该已认证通道的 `EncryptedChannelStream` 进行读写；方法返回即结束本次流通道。
    fn on_stream(&self, ctx: StreamContext, stream: EncryptedChannelStream<'_>) -> Result<()>;
}

#[derive(Clone)]
enum RegisteredHandler {
    Rpc(Arc<dyn RpcChannelHandler>),
    Stream(Arc<dyn StreamChannelHandler>),
}

impl RegisteredHandler {
    fn kind(&self) -> ServiceChannelKind {
        match self {
            Self::Rpc(_) => ServiceChannelKind::Rpc,
            Self::Stream(_) => ServiceChannelKind::Stream,
        }
    }
}

struct RegisteredService {
    spec: ServiceSpec,
    handler: RegisteredHandler,
    enabled: AtomicBool,
    senders: LatchMutex<Vec<ChannelSender>>,
    wlan_profile: CriticalRwLock<WlanChannelProfile>,
}

#[derive(Default)]
struct RegistryState {
    services: HashMap<String, Arc<RegisteredService>>,
    aliases: HashMap<String, String>,
}

/// 每个引擎独占的逻辑服务注册表；服务处理器可以在不同通道并发执行。
///
/// 注册冲突与准入规则：
/// - `canonical_name` 与所有 `aliases` 均不能为空白，且同一注册内不能重复。
/// - `profile.idle_timeout` 不得为零；`mdns_extensions` 单条载荷不得超过 255 字节。
/// - 按 `rsplit(':')` 提取的**裸名称**全局唯一：不同服务的规范名或别名即使完整前缀不同，只要裸名称冲突也会被拒绝，避免路由租约互相覆盖。
/// - 同一服务只能注册为 RPC 或 Stream 之一，不得混合。
pub struct ServiceRegistry {
    state: CriticalRwLock<RegistryState>,
}

impl Default for ServiceRegistry {
    fn default() -> Self {
        Self {
            state: CriticalRwLock::new(RegistryState::default(), "逻辑服务注册表"),
        }
    }
}

impl ServiceRegistry {
    /// 复用业务处理器，目标引擎独立持有启停状态、线路策略与发送租约。
    /// 调用者需显式选择服务并决定是否开启，避免继承另一身份的准入状态。
    pub fn register_shared_handler(&self, source: &Self, name: &str, enabled: bool) -> Result<()> {
        let entry = source.lookup(name).ok_or_else(|| anyhow::anyhow!("未注册的业务服务 {name}"))?;
        let profile = entry.wlan_profile.read()?.clone();
        self.register(entry.spec.clone(), entry.handler.clone())?;
        self.set_wlan_profile(name, profile)?;
        self.set_enabled(name, enabled)
    }

    /// 注册一条 RPC 逻辑服务；违反命名、超时、扩展长度或裸名称冲突规则时返回错误。
    pub fn register_rpc(&self, spec: ServiceSpec, handler: Arc<dyn RpcChannelHandler>) -> Result<()> {
        self.register(spec, RegisteredHandler::Rpc(handler))
    }

    /// 注册一条加密流逻辑服务；违反命名、超时、扩展长度或裸名称冲突规则时返回错误。
    pub fn register_stream(&self, spec: ServiceSpec, handler: Arc<dyn StreamChannelHandler>) -> Result<()> {
        self.register(spec, RegisteredHandler::Stream(handler))
    }

    fn register(&self, spec: ServiceSpec, handler: RegisteredHandler) -> Result<()> {
        ensure!(!spec.canonical_name.trim().is_empty(), "服务名不能为空");
        ensure!(!spec.profile.idle_timeout.is_zero(), "服务空闲超时不能为空");
        let mut names = HashSet::new();
        for name in std::iter::once(&spec.canonical_name).chain(&spec.aliases) {
            ensure!(!name.trim().is_empty() && names.insert(name.as_str()), "重复或空服务别名");
        }
        for extension in &spec.mdns_extensions {
            ensure!(extension.payload.len() <= u8::MAX.into(), "广播扩展记录超过字节长度上限");
        }
        let mut state = self.state.write()?;
        // SessionHandle 的路由键按裸名称归一化。不同服务的裸名称也不能重叠，
        // 否则 RPC 与 Stream 会互相取代发送租约，即使其完整服务名不同。
        for name in &names {
            let bare = name.rsplit(':').next().unwrap_or(name);
            ensure!(!state.aliases.keys().any(|existing| existing.rsplit(':').next() == Some(bare)), "服务裸名称冲突: {name}");
        }
        let canonical = spec.canonical_name.clone();
        for name in names {
            state.aliases.insert(name.to_string(), canonical.clone());
        }
        state.services.insert(canonical, Arc::new(RegisteredService {
            spec,
            handler,
            enabled: AtomicBool::new(true),
            senders: LatchMutex::new(Vec::new()),
            wlan_profile: CriticalRwLock::new(WlanChannelProfile::default(), "服务 WLAN 通道策略"),
        }));
        Ok(())
    }

    fn lookup(&self, service: &str) -> Option<Arc<RegisteredService>> {
        let state = self.state.read().ok()?;
        let key = state.aliases.get(service).or_else(|| {
            state.aliases.get(service.rsplit(':').next().unwrap_or(service))
        })?;
        state.services.get(key).cloned()
    }

    /// 查询给定服务名（完整名、已注册别名或匹配已注册裸名称）是否已注册。
    pub fn contains(&self, service: &str) -> bool {
        self.lookup(service).is_some()
    }

    /// 读取既有注册的线路策略（包含已禁用服务）。该查询不构成认证或开通许可。
    pub fn profile(&self, service: &str) -> Option<ChannelProfile> {
        self.lookup(service).map(|entry| entry.spec.profile.clone())
    }

    /// 注册服务的 WLAN 线路差异；只接受明确支持的信任值，不改变实际认证等级。
    pub fn set_wlan_profile(&self, service: &str, profile: WlanChannelProfile) -> Result<()> {
        let entry = self.lookup(service).ok_or_else(|| anyhow::anyhow!("服务未注册: {service}"))?;
        let registered_wire_name = |wire: &str| {
            wire.split_once(':').is_some_and(|(package, name)| {
                !package.trim().is_empty() && !name.trim().is_empty() && !name.contains(':')
            }) && self.lookup(wire).is_some_and(|target| Arc::ptr_eq(&target, &entry))
        };
        ensure!(profile.allowed_wire_services.iter().all(|wire| registered_wire_name(wire)),
            "WLAN 线路名必须是当前服务已注册的完整名称");
        ensure!(profile.p2p_required_wire_services.iter().all(|wire| {
            registered_wire_name(wire) && profile.permits_wire_service(wire)
        }), "同网必需 P2P 线路名必须是当前服务允许的完整名称");
        ensure!(profile.allowed_wire_trust_levels.iter().all(|trust| matches!(trust, 0x10 | 0x28 | 0x30)),
            "不支持的 WLAN 线路信任值");
        profile.wire_trust(None)?;
        ensure!(profile.app_id.as_ref().is_none_or(|app| !app.trim().is_empty()), "WLAN 应用标识为空");
        ensure!(
            profile
                .lan_fallback_wire_service
                .as_ref()
                .is_none_or(|svc| !svc.trim().is_empty()),
            "WLAN 同网回退服务名为空"
        );
        if let Some(probe) = &profile.lan_fallback_probe_wire_service {
            ensure!(
                registered_wire_name(probe) && profile.permits_wire_service(probe),
                "WLAN 同网回退试探必须指定当前服务的完整线路名"
            );
        }
        ensure!(matches!(profile.platform_type, 1 | 2 | 5) && profile.proxy_conn_type == 2,
            "不支持的 WLAN Socket 协商参数");
        ensure!(matches!(profile.wire_timeout_ms, 10_000 | 15_000 | 20_000), "不支持的 WLAN 线路协商时限");
        ensure!(!profile.outbound_open_timeout.is_zero() && profile.outbound_open_timeout <= Duration::from_secs(30), "WLAN 出站开通等待时限必须在 0 至 30 秒之间且不为零");
        *entry.wlan_profile.write()? = profile;
        Ok(())
    }

    pub fn wlan_profile(&self, service: &str) -> Option<WlanChannelProfile> {
        self.lookup(service)
            .and_then(|entry| entry.wlan_profile.read().ok().map(|profile| profile.clone()))
    }

    /// 收发线路上的服务名在归一化前校验，避免同一裸名称的其他包借用业务注册。
    pub(crate) fn wlan_wire_profile(&self, service: &str) -> Option<WlanChannelProfile> {
        self.wlan_profile(service).filter(|profile| profile.permits_wire_service(service))
    }

    /// 返回已注册服务的通道类型（`Rpc` 或 `Stream`）；未注册时返回 `None`。
    pub fn channel_kind(&self, service: &str) -> Option<ServiceChannelKind> {
        self.lookup(service).map(|entry| entry.handler.kind())
    }

    /// 返回服务是否已注册且处于启用状态。
    pub fn is_enabled(&self, service: &str) -> bool {
        self.lookup(service).is_some_and(|entry| entry.enabled.load(Ordering::Acquire))
    }

    /// 逻辑通道分配资源前查询服务准入策略；数据通道交付时仍须重新检查。
    pub(crate) fn admitted_spec(
        &self,
        service: &str,
        trust: AuthenticatedTrust,
        medium: MediumKind,
    ) -> Result<ServiceSpec> {
        let entry = self.lookup(service).ok_or_else(|| anyhow::anyhow!("逻辑服务未注册"))?;
        ensure!(entry.enabled.load(Ordering::Acquire), "逻辑服务已禁用");
        ensure!(entry.spec.profile.trust_policy != TrustPolicy::SameAccount || trust == AuthenticatedTrust::SameAccount,
            "对端未满足同账号认证策略");
        ensure!(entry.spec.profile.medium_policy.admits(medium), "通道介质不符合服务策略");
        Ok(entry.spec.clone())
    }

    /// 动态切换已注册服务的启用状态；禁用时立即关闭该服务当前持有的全部通道发送句柄。
    pub fn set_enabled(&self, service: &str, enabled: bool) -> Result<()> {
        let entry = self.lookup(service).ok_or_else(|| anyhow::anyhow!("服务未注册: {service}"))?;
        let to_close = entry.senders.with(|senders| {
            entry.enabled.store(enabled, Ordering::Release);
            if !enabled {
                std::mem::take(senders)
            } else {
                Vec::new()
            }
        });
        for sender in to_close {
            sender.close();
        }
        Ok(())
    }

    /// 聚合所有当前已启用服务的 `capability_mask` 位图。
    pub fn capability_mask(&self) -> u32 {
        self.state
            .read()
            .map(|state| {
                state
                    .services
                    .values()
                    .filter(|entry| entry.enabled.load(Ordering::Acquire))
                    .fold(0, |mask, entry| mask | entry.spec.capability_mask)
            })
            .unwrap_or(0)
    }

    /// 返回当前已启用的全部服务规范（按 `canonical_name` 升序排列）。
    pub fn specifications(&self) -> Vec<ServiceSpec> {
        let Ok(state) = self.state.read() else { return Vec::new(); };
        let mut specs: Vec<_> = state.services.values().filter(|entry| entry.enabled.load(Ordering::Acquire))
            .map(|entry| entry.spec.clone()).collect();
        specs.sort_by(|a, b| a.canonical_name.cmp(&b.canonical_name));
        specs
    }

    /// 返回全部已注册的服务规范（不论当前启用状态，按 `canonical_name` 升序排列）。
    pub fn registered_specifications(&self) -> Vec<ServiceSpec> {
        let Ok(state) = self.state.read() else { return Vec::new(); };
        let mut specs: Vec<_> = state
            .services
            .values()
            .map(|entry| entry.spec.clone())
            .collect();
        specs.sort_by(|a, b| a.canonical_name.cmp(&b.canonical_name));
        specs
    }

    pub(crate) fn route_specifications(&self) -> Vec<ServiceSpec> {
        self.registered_specifications()
    }

    /// 协议会话认证完成后调用。未注册、关闭、认证或介质策略不匹配时不启动回调。
    /// 迁移期间由应用已有认证会话桥接，最终由 SDK 会话管理器独占调用。
    pub fn attach_authenticated_rpc(&self, ctx: ChannelContext) -> Result<RpcChannel> {
        let (entry, ctx) = self.attach(ctx, ServiceChannelKind::Rpc)?;
        let RegisteredHandler::Rpc(handler) = &entry.handler else { unreachable!() };
        let handler = handler.clone();
        handler.on_open(&ctx);
        Ok(RpcChannel { entry, handler, ctx, closed: false })
    }

    /// 与 RPC 一致的认证、介质与运行代次准入。回调在数据 Socket worker 中执行。
    pub(crate) fn attach_authenticated_stream(&self, ctx: ChannelContext) -> Result<StreamChannel> {
        let (entry, ctx) = self.attach(ctx, ServiceChannelKind::Stream)?;
        let RegisteredHandler::Stream(handler) = &entry.handler else { unreachable!() };
        let handler = handler.clone();
        Ok(StreamChannel { entry, handler, ctx, closed: false })
    }

    /// 迁移入口：由既有已认证会话交付其独立数据 Socket 及代次令牌。
    /// Registry 仍负责通道类型、身份上下文匹配、启停与信任/介质策略，不将 Socket 连通视为认证。
    pub fn serve_authenticated_stream(
        &self,
        ctx: ChannelContext,
        connection: &mut ChannelSocketConnection,
        stop: &StopToken,
        alive: Arc<AtomicBool>,
    ) -> Result<()> {
        self.serve_authenticated_stream_for_account(ctx, connection, stop, alive, None)
    }

    /// 旧业务的同账号自动接收必须由已验证证书明确提供账号主体，不使用宿主当前账号替代。
    pub fn serve_authenticated_stream_for_account(
        &self,
        ctx: ChannelContext,
        connection: &mut ChannelSocketConnection,
        stop: &StopToken,
        alive: Arc<AtomicBool>,
        authenticated_account: Option<&str>,
    ) -> Result<()> {
        ensure!(authenticated_account.is_none() || ctx.trust == AuthenticatedTrust::SameAccount,
            "同账号证明与通道信任级别不匹配");
        self.attach_authenticated_stream(ctx)?.serve_for_account(connection, stop, alive, authenticated_account)
    }

    /// 兼容客户端已协商的借用 Socket。候选密钥必须来自同一次已认证路由的 Channel 协商。
    pub fn serve_authenticated_borrowed_stream(
        &self,
        ctx: ChannelContext,
        session: &mut crate::wire::kcp::XiaomiKcpSession,
        transport_key: &[u8; 32],
        fallback_key: Option<&[u8; 32]>,
        stop: &StopToken,
        alive: Arc<AtomicBool>,
    ) -> Result<()> {
        self.attach_authenticated_stream(ctx)?.serve_borrowed(
            session,
            transport_key,
            fallback_key,
            crate::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
            stop,
            alive,
            None,
        )
    }

    fn attach(&self, mut ctx: ChannelContext, kind: ServiceChannelKind) -> Result<(Arc<RegisteredService>, ChannelContext)> {
        let entry = self.lookup(&ctx.service_name).ok_or_else(|| anyhow::anyhow!("逻辑服务未注册"))?;
        ensure!(entry.handler.kind() == kind, "已注册通道类型不匹配");
        ensure!(entry.enabled.load(Ordering::Acquire), "逻辑服务已禁用");
        ensure!(!ctx.peer.cert_did.is_empty() && ctx.channel_id != 0 && ctx.sender.is_open()
            && ctx.sender.matches(ctx.peer.short_id, &ctx.service_name), "通道未建立或上下文不匹配");
        ensure!(entry.spec.profile.trust_policy != TrustPolicy::SameAccount || ctx.trust == AuthenticatedTrust::SameAccount,
            "对端未满足同账号认证策略");
        ensure!(entry.spec.profile.medium_policy.admits(ctx.medium), "通道介质不符合服务策略");
        ctx.service_name = entry.spec.canonical_name.clone();
        entry.senders.with(|senders| {
            ensure!(entry.enabled.load(Ordering::Acquire), "逻辑服务已禁用");
            senders.retain(ChannelSender::is_open);
            senders.push(ctx.sender.clone());
            Ok(())
        })?;
        Ok((entry, ctx))
    }
}

/// 单条 RPC 的业务生命周期与发送句柄。通道被替换或者服务被关闭时不可继续分发。
pub struct RpcChannel {
    entry: Arc<RegisteredService>,
    handler: Arc<dyn RpcChannelHandler>,
    ctx: ChannelContext,
    closed: bool,
}

impl RpcChannel {
    /// 返回归一化后的通道上下文。
    pub fn context(&self) -> &ChannelContext {
        &self.ctx
    }

    /// 返回该服务配置的空闲超时时长。
    pub fn idle_timeout(&self) -> Duration {
        self.entry.spec.profile.idle_timeout
    }

    pub(crate) fn worker_poll(&self) -> Option<RpcWorkerPoll> {
        self.handler.worker_poll(&self.ctx)
    }

    /// 返回本 RPC 通道是否仍处于可分发状态（未关闭、服务启用且底层发送句柄有效）。
    pub fn is_open(&self) -> bool {
        !self.closed && self.entry.enabled.load(Ordering::Acquire) && self.ctx.sender.is_open()
    }

    /// 将入站业务载荷分发给已注册的 `RpcChannelHandler`；通道已关闭时返回错误。
    pub fn on_message(&self, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        ensure!(self.is_open(), "RPC 通道已关闭");
        self.handler.on_message(&self.ctx, payload)
    }

    pub(crate) fn on_send_result(&self, payload: &[u8], submitted: bool) {
        self.handler.on_send_result(&self.ctx, payload, submitted);
    }

    /// 关闭通道、释放发送句柄并幂等地触发 `RpcChannelHandler::on_close`。
    pub fn close(&mut self, reason: CloseReason) {
        if !self.closed {
            self.closed = true;
            self.ctx.sender.close_with_reason(reason);
            self.handler.on_close(&self.ctx, reason);
        }
    }
}

/// 运行代次内的一次性加密流业务。Handler 返回即结束通道。
pub(crate) struct StreamChannel {
    entry: Arc<RegisteredService>,
    handler: Arc<dyn StreamChannelHandler>,
    ctx: ChannelContext,
    closed: bool,
}

impl StreamChannel {
    pub(crate) fn is_open(&self) -> bool {
        !self.closed && self.entry.enabled.load(Ordering::Acquire) && self.ctx.sender.is_open()
    }

    pub(crate) fn context(&self) -> StreamContext {
        StreamContext::from(&self.ctx)
    }

    pub(crate) fn serve_for_account(
        &self,
        connection: &mut ChannelSocketConnection,
        stop: &StopToken,
        alive: Arc<AtomicBool>,
        authenticated_account: Option<&str>,
    ) -> Result<()> {
        self.serve_for_account_with_fallback(connection, stop, alive, authenticated_account, None)
    }

    pub(crate) fn serve_for_account_with_fallback(
        &self,
        connection: &mut ChannelSocketConnection,
        stop: &StopToken,
        alive: Arc<AtomicBool>,
        authenticated_account: Option<&str>,
        fallback_key: Option<&[u8; 32]>,
    ) -> Result<()> {
        ensure!(connection.server_channel_id == self.ctx.channel_id, "流通道协商标识不一致");
        self.serve_borrowed(
            &mut connection.session,
            &connection.transport_key,
            fallback_key,
            connection.max_fragment_plaintext_len,
            stop,
            alive,
            authenticated_account,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn serve_borrowed(
        &self,
        session: &mut crate::wire::kcp::XiaomiKcpSession,
        transport_key: &[u8; 32],
        fallback_key: Option<&[u8; 32]>,
        max_fragment_plaintext_len: usize,
        stop: &StopToken,
        alive: Arc<AtomicBool>,
        authenticated_account: Option<&str>,
    ) -> Result<()> {
        ensure!(self.is_open() && !stop.is_stopped() && alive.load(Ordering::Acquire), "流通道已关闭");
        let stream = EncryptedChannelStream::new(session, *transport_key)
            .with_fallback_key(fallback_key)
            .with_max_fragment_plaintext_len(max_fragment_plaintext_len)
            .with_admission(stop.clone(), self.ctx.sender.clone(), alive, self.entry.spec.profile.idle_timeout);
        let mut ctx = self.context();
        ctx.authenticated_account = authenticated_account.filter(|account| !account.is_empty()).map(str::to_owned);
        self.handler.on_stream(ctx, stream)
    }
}

impl Drop for StreamChannel {
    fn drop(&mut self) {
        self.closed = true;
        self.ctx.sender.close();
    }
}

#[cfg(test)]
mod tests;

impl Drop for RpcChannel {
    fn drop(&mut self) {
        let reason = if !self.entry.enabled.load(Ordering::Acquire) {
            CloseReason::ServiceDisabled
        } else if !self.ctx.sender.is_open() {
            CloseReason::Replaced
        } else {
            CloseReason::LocalClosed
        };
        self.close(reason);
    }
}
