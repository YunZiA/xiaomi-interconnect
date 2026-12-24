use super::*;
use crate::netbus::{peer::PeerIdentity, session_registry::SessionHandle};
use crate::domain::channel::ChannelDirection;

struct FixtureRpc;

impl RpcChannelHandler for FixtureRpc {
    fn on_message(&self, _: &ChannelContext, _: &[u8]) -> Result<Vec<Vec<u8>>> {
        Ok(Vec::new())
    }
}

struct FixtureStream;

impl StreamChannelHandler for FixtureStream {
    fn on_stream(&self, _: StreamContext, _: EncryptedChannelStream<'_>) -> Result<()> {
        Ok(())
    }
}

fn stream_spec() -> ServiceSpec {
    ServiceSpec {
        canonical_name: "fixture.pkg:stream".into(),
        aliases: vec!["stream".into(), "fixture.pkg:old_stream".into()],
        capability_mask: 4,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::SameAccount,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: Duration::from_secs(5),
        },
        mdns_extensions: Vec::new(),
    }
}

fn context(
    sessions: &SessionHandle,
) -> (
    crate::netbus::session_registry::PluginRouteGuard,
    ChannelContext,
) {
    let peer =
        PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-certificate", None).unwrap();
    let route = sessions
        .routes
        .register(&peer.short_id.to_string(), "stream");
    let ctx = ChannelContext {
        peer,
        service_name: "stream".into(),
        channel_id: 42,
        medium: MediumKind::Wlan,
        direction: ChannelDirection::Inbound,
        trust: AuthenticatedTrust::SameAccount,
        sender: route.sender(),
    };
    (route, ctx)
}

#[test]
fn stream_and_rpc_registrations_share_one_unambiguous_alias_namespace() {
    let registry = ServiceRegistry::default();
    registry
        .register_stream(stream_spec(), Arc::new(FixtureStream))
        .unwrap();
    assert_eq!(
        registry.channel_kind("fixture.pkg:old_stream"),
        Some(ServiceChannelKind::Stream)
    );
    assert_eq!(
        registry.channel_kind("fixture.compat:stream"),
        Some(ServiceChannelKind::Stream)
    );
    assert_eq!(registry.channel_kind("fixture.compat:old_stream"), None);
    assert_eq!(registry.channel_kind("fixture.unregistered"), None);
    assert_eq!(registry.capability_mask(), 4);
    assert!(registry
        .register_rpc(stream_spec(), Arc::new(FixtureRpc))
        .is_err());
    let mut conflicting = stream_spec();
    conflicting.canonical_name = "fixture.another:old_stream".into();
    conflicting.aliases.clear();
    assert!(registry
        .register_rpc(conflicting, Arc::new(FixtureRpc))
        .is_err());
    let mut rpc = stream_spec();
    rpc.canonical_name = "fixture.pkg:rpc".into();
    rpc.aliases = vec!["rpc".into()];
    registry.register_rpc(rpc, Arc::new(FixtureRpc)).unwrap();
    assert_eq!(registry.channel_kind("rpc"), Some(ServiceChannelKind::Rpc));
}

#[test]
fn lan_fallback_probe_requires_a_full_wire_name_for_the_registered_service() {
    let registry = ServiceRegistry::default();
    registry
        .register_stream(stream_spec(), Arc::new(FixtureStream))
        .unwrap();
    let mut other = stream_spec();
    other.canonical_name = "fixture.pkg:other".into();
    other.aliases.clear();
    registry.register_rpc(other, Arc::new(FixtureRpc)).unwrap();
    let probe = |name: &str| WlanChannelProfile {
        lan_fallback_probe_wire_service: Some(name.into()),
        ..Default::default()
    };
    for invalid in ["stream", ":stream", "a:b:stream", "fixture.pkg:other"] {
        assert!(registry.set_wlan_profile("stream", probe(invalid)).is_err());
    }
    assert_eq!(registry.wlan_profile("stream"), Some(WlanChannelProfile::default()));
    let valid = probe("fixture.compat:stream");
    registry.set_wlan_profile("stream", valid.clone()).unwrap();
    assert_eq!(registry.wlan_profile("stream"), Some(valid));
}

#[test]
fn stream_admission_checks_kind_trust_medium_identity_and_sender() {
    let registry = ServiceRegistry::default();
    registry
        .register_stream(stream_spec(), Arc::new(FixtureStream))
        .unwrap();
    let sessions = SessionHandle::default();
    let (_route, ctx) = context(&sessions);
    assert!(registry.attach_authenticated_rpc(ctx.clone()).is_err());
    let mut rejected = ctx.clone();
    rejected.medium = MediumKind::Ble;
    assert!(registry.attach_authenticated_stream(rejected).is_err());
    let mut rejected = ctx.clone();
    rejected.trust = AuthenticatedTrust::D2d;
    assert!(registry.attach_authenticated_stream(rejected).is_err());
    let mut rejected = ctx.clone();
    rejected.peer.cert_did.clear();
    assert!(registry.attach_authenticated_stream(rejected).is_err());
    let mut rejected = ctx.clone();
    rejected.peer.short_id = crate::netbus::peer::ShortDeviceId::from_bytes([0x11; 4]);
    assert!(registry.attach_authenticated_stream(rejected).is_err());
    let mut rejected = ctx.clone();
    rejected.channel_id = 0;
    assert!(registry.attach_authenticated_stream(rejected).is_err());
    let channel = registry.attach_authenticated_stream(ctx).unwrap();
    assert!(channel.is_open());
    assert_eq!(channel.context().service_name, stream_spec().canonical_name);
}

#[test]
fn stream_disabled_or_replaced_or_invalidated_never_reopens_old_sender() {
    let registry = ServiceRegistry::default();
    registry
        .register_stream(stream_spec(), Arc::new(FixtureStream))
        .unwrap();
    let old_generation = SessionHandle::default();
    let (_old_route, old_ctx) = context(&old_generation);
    let old_channel = registry
        .attach_authenticated_stream(old_ctx.clone())
        .unwrap();
    registry.set_enabled("stream", false).unwrap();
    assert!(!old_channel.is_open());
    assert!(registry
        .attach_authenticated_stream(old_ctx.clone())
        .is_err());
    registry.set_enabled("stream", true).unwrap();
    assert!(!old_channel.is_open());
    assert!(registry.attach_authenticated_stream(old_ctx).is_err());
    let (_route, ctx) = context(&old_generation);
    let generation_channel = registry.attach_authenticated_stream(ctx).unwrap();
    let (_replacement, replacement_ctx) = context(&old_generation);
    let replacement = registry
        .attach_authenticated_stream(replacement_ctx)
        .unwrap();
    assert!(!generation_channel.is_open());
    assert!(replacement.is_open());
    old_generation.invalidate();
    assert!(!replacement.is_open());
    let new_generation = SessionHandle::default();
    let (_new_route, new_ctx) = context(&new_generation);
    let new_channel = registry.attach_authenticated_stream(new_ctx).unwrap();
    assert!(new_channel.is_open());
    assert!(!replacement.is_open());
}
