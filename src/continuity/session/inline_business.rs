//! 已协商逻辑载荷的中立业务兼容注册表。
//! 独立数据 Socket 仍通过 SDK RPC/Stream 注册；此入口仅用于历史逻辑代理或直接内联载荷。

use crate::continuity::netbus::peer::PeerIdentity;
use crate::continuity::netbus::session_registry::SessionHandle;
use interconnect_core::driver_api::StopToken;
use interconnect_core::sdk::{MediumKind, MediumPolicy, ServiceRegistry, TrustPolicy};
use std::{collections::HashMap, sync::Arc};

pub(crate) struct InlineRouteContext<'a> {
    pub(crate) service_name: &'a str,
    /// 上游已验证的对端身份；旧交互式兼容线路可能没有完整证书证明。
    pub(crate) peer: Option<&'a PeerIdentity>,
    /// 仅来自上游已完成证书/同账号验证的原始帐号，不是证书的 pairwise uid。
    pub(crate) authenticated_account: Option<&'a str>,
    pub(crate) channel_id: u32,
    pub(crate) medium: MediumKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineTrustPolicy {
    Authenticated,
    /// 只允许显式登记的旧交互式协议自行取得用户许可，不将内联传输视为已认证。
    LegacyInteractive,
}

pub(crate) trait InlineBusinessHandler: Send + Sync + 'static {
    fn on_payload(
        &self,
        ctx: &InlineRouteContext<'_>,
        payload: &[u8],
        alive: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<u8>>;
}

struct RegisteredInline {
    canonical_name: String,
    trust: InlineTrustPolicy,
    medium: MediumPolicy,
    handler: Arc<dyn InlineBusinessHandler>,
}

/// 注册完成后，运行代次的各会话共享只读路由表；SDK 服务启停实时生效。
#[derive(Clone, Default)]
pub(crate) struct InlineBusinessRegistry {
    services: Option<Arc<ServiceRegistry>>,
    generation: Option<(StopToken, SessionHandle)>,
    exact: Arc<HashMap<String, Arc<RegisteredInline>>>,
    bare: Arc<HashMap<String, Arc<RegisteredInline>>>,
}

impl InlineBusinessRegistry {
    pub(crate) fn new(services: Arc<ServiceRegistry>) -> Self {
        Self {
            services: Some(services),
            ..Default::default()
        }
    }

    pub(crate) fn for_generation(
        services: Arc<ServiceRegistry>,
        stop: StopToken,
        sessions: SessionHandle,
    ) -> Self {
        Self {
            generation: Some((stop, sessions)),
            ..Self::new(services)
        }
    }

    /// 裸别名仅在明确登记时匹配包名前缀。历史泛化名称可登记为完整匹配，
    /// 防止某个包名下含有同名片段就被误认为该业务。
    pub(crate) fn register(
        &mut self,
        canonical_name: &str,
        bare_aliases: &[&str],
        exact_aliases: &[&str],
        trust: InlineTrustPolicy,
        medium: MediumPolicy,
        handler: Arc<dyn InlineBusinessHandler>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.services
                .as_ref()
                .is_some_and(|registry| registry.contains(canonical_name)),
            "内联业务缺少已注册 SDK 服务"
        );
        let mut exact_names = std::collections::HashSet::new();
        for name in std::iter::once(&canonical_name).chain(exact_aliases) {
            anyhow::ensure!(
                !name.trim().is_empty() && exact_names.insert(*name),
                "重复或空内联服务名"
            );
            anyhow::ensure!(self.lookup(name).is_none(), "内联服务名冲突: {name}");
        }
        let mut bare_names = std::collections::HashSet::new();
        for name in bare_aliases {
            anyhow::ensure!(
                !name.trim().is_empty() && !name.contains(':') && bare_names.insert(*name),
                "无效内联裸别名"
            );
            anyhow::ensure!(
                !self.bare.contains_key(*name)
                    && !self
                        .exact
                        .keys()
                        .any(|existing| existing.rsplit(':').next() == Some(*name)),
                "内联裸别名冲突: {name}"
            );
        }
        let entry = Arc::new(RegisteredInline {
            canonical_name: canonical_name.into(),
            trust,
            medium,
            handler,
        });
        let exact = Arc::make_mut(&mut self.exact);
        for name in exact_names {
            exact.insert(name.into(), entry.clone());
        }
        let bare = Arc::make_mut(&mut self.bare);
        for name in bare_names {
            bare.insert(name.into(), entry.clone());
        }
        Ok(())
    }

    fn lookup(&self, service: &str) -> Option<&Arc<RegisteredInline>> {
        self.exact
            .get(service)
            .or_else(|| self.bare.get(service.rsplit(':').next().unwrap_or(service)))
    }

    /// 包括已禁用的注册项。已登记业务不能因返回空响应而回退到其他业务解析。
    pub(crate) fn contains(&self, service: &str) -> bool {
        self.lookup(service).is_some()
    }

    pub(crate) fn dispatch(
        &self,
        mut ctx: InlineRouteContext<'_>,
        payload: &[u8],
        mut route_alive: impl FnMut() -> bool,
    ) -> Option<Vec<u8>> {
        let entry = self.lookup(ctx.service_name)?;
        let services = self.services.as_ref()?;
        if ctx.channel_id == 0
            || payload.len()
                > interconnect_core::sdk::protocol::channel_rpc::MAX_CHANNEL_BUSINESS_PACKET_LEN
        {
            return None;
        }
        let profile = services.profile(&entry.canonical_name)?;
        if !profile.medium_policy.admits(ctx.medium) || !entry.medium.admits(ctx.medium) {
            return None;
        }
        ctx.peer = ctx.peer.filter(|peer| !peer.cert_did.is_empty());
        ctx.authenticated_account = ctx
            .authenticated_account
            .filter(|account| !account.is_empty());
        if ctx.peer.is_none() {
            ctx.authenticated_account = None;
            if entry.trust != InlineTrustPolicy::LegacyInteractive {
                return None;
            }
        }
        if profile.trust_policy == TrustPolicy::SameAccount && ctx.authenticated_account.is_none() {
            return None;
        }
        let mut active = || {
            self.generation
                .as_ref()
                .is_none_or(|(stop, sessions)| !stop.is_stopped() && sessions.is_active())
                && services.is_enabled(&entry.canonical_name)
                && route_alive()
        };
        if !active() {
            return None;
        }
        let response = entry.handler.on_payload(&ctx, payload, &mut active);
        if !active() {
            return None;
        }
        response.filter(|payload| payload.len() <= interconnect_core::sdk::protocol::channel_rpc::MAX_CHANNEL_BUSINESS_PACKET_LEN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::{
        ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceSpec,
    };
    use std::{sync::Mutex, time::Duration};

    struct FixtureRpc;
    impl RpcChannelHandler for FixtureRpc {
        fn on_message(&self, _: &ChannelContext, _: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
            Ok(Vec::new())
        }
    }
    type Calls = Arc<Mutex<Vec<(String, Option<String>)>>>;
    struct Probe(Calls);
    impl InlineBusinessHandler for Probe {
        fn on_payload(
            &self,
            ctx: &InlineRouteContext<'_>,
            payload: &[u8],
            _: &mut dyn FnMut() -> bool,
        ) -> Option<Vec<u8>> {
            self.0.lock().unwrap().push((
                ctx.service_name.into(),
                ctx.authenticated_account.map(str::to_owned),
            ));
            Some(payload.to_vec())
        }
    }
    fn registry(trust_policy: TrustPolicy) -> Arc<ServiceRegistry> {
        let registry = Arc::new(ServiceRegistry::default());
        registry
            .register_rpc(
                ServiceSpec {
                    canonical_name: "fixture.pkg:inline".into(),
                    aliases: vec!["inline".into()],
                    capability_mask: 0,
                    profile: ChannelProfile {
                        trust_policy,
                        medium_policy: MediumPolicy::WlanOnly,
                        idle_timeout: Duration::from_secs(5),
                    },
                    mdns_extensions: Vec::new(),
                },
                Arc::new(FixtureRpc),
            )
            .unwrap();
        registry
    }

    #[test]
    fn inline_callbacks_require_registered_alias_and_admitted_identity_medium_and_active_route() {
        let services = registry(TrustPolicy::SameAccount);
        let calls = Calls::default();
        let sessions = SessionHandle::default();
        let mut inline = InlineBusinessRegistry::for_generation(
            services.clone(),
            StopToken::default(),
            sessions.clone(),
        );
        inline
            .register(
                "fixture.pkg:inline",
                &["inline"],
                &["ExactLegacy"],
                InlineTrustPolicy::Authenticated,
                MediumPolicy::Any,
                Arc::new(Probe(calls.clone())),
            )
            .unwrap();
        assert!(inline.contains("fixture.compat:inline"));
        assert!(inline.contains("ExactLegacy"));
        assert!(!inline.contains("fixture.pkg:ExactLegacy"));
        assert!(!inline.contains("fixture.unregistered"));
        assert!(inline
            .register(
                "fixture.pkg:inline",
                &[],
                &[],
                InlineTrustPolicy::Authenticated,
                MediumPolicy::Any,
                Arc::new(Probe(calls.clone()))
            )
            .is_err());
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-certificate", None)
            .unwrap();
        let ctx = |peer, account, medium| InlineRouteContext {
            service_name: "fixture.compat:inline",
            peer,
            authenticated_account: account,
            medium,
            channel_id: 7,
        };
        assert!(inline
            .dispatch(
                ctx(None, Some("fixture-account"), MediumKind::Wlan),
                b"fixture",
                || true
            )
            .is_none());
        assert!(inline
            .dispatch(ctx(Some(&peer), None, MediumKind::Wlan), b"fixture", || {
                true
            })
            .is_none());
        assert!(inline
            .dispatch(
                ctx(Some(&peer), Some("fixture-account"), MediumKind::Ble),
                b"fixture",
                || true
            )
            .is_none());
        assert!(inline
            .dispatch(
                ctx(Some(&peer), Some("fixture-account"), MediumKind::Wlan),
                b"fixture",
                || false
            )
            .is_none());
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(
            inline.dispatch(
                ctx(Some(&peer), Some("fixture-account"), MediumKind::Wlan),
                b"fixture",
                || true
            ),
            Some(b"fixture".to_vec())
        );
        let mut checks = 0;
        assert!(inline
            .dispatch(
                ctx(Some(&peer), Some("fixture-account"), MediumKind::Wlan),
                b"fixture",
                || {
                    checks += 1;
                    checks == 1
                }
            )
            .is_none());
        assert_eq!(calls.lock().unwrap().len(), 2);
        services.set_enabled("inline", false).unwrap();
        assert!(inline.contains("fixture.compat:inline"));
        assert!(inline
            .dispatch(
                ctx(Some(&peer), Some("fixture-account"), MediumKind::Wlan),
                b"fixture",
                || true
            )
            .is_none());
        assert_eq!(calls.lock().unwrap().len(), 2);
        services.set_enabled("inline", true).unwrap();
        sessions.invalidate();
        assert!(inline
            .dispatch(
                ctx(Some(&peer), Some("fixture-account"), MediumKind::Wlan),
                b"fixture",
                || true
            )
            .is_none());
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn explicitly_interactive_legacy_routes_never_forward_unproven_account() {
        let services = registry(TrustPolicy::Authenticated);
        let calls = Calls::default();
        let mut inline = InlineBusinessRegistry::new(services);
        inline
            .register(
                "fixture.pkg:inline",
                &["inline"],
                &["ExactLegacy"],
                InlineTrustPolicy::LegacyInteractive,
                MediumPolicy::Any,
                Arc::new(Probe(calls.clone())),
            )
            .unwrap();
        let ctx = InlineRouteContext {
            service_name: "ExactLegacy",
            peer: None,
            authenticated_account: Some("unproven-account"),
            channel_id: 1,
            medium: MediumKind::Wlan,
        };
        assert_eq!(
            inline.dispatch(ctx, b"fixture", || true),
            Some(b"fixture".to_vec())
        );
        assert_eq!(*calls.lock().unwrap(), vec![("ExactLegacy".into(), None)]);
    }
}
