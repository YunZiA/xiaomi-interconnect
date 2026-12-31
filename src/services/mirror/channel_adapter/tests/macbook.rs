//! 用同一份显示事件验证身份、认证介质及租约隔离，避免通话事件替换屏幕参数。

use super::*;
use crate::services::mirror::protocol::{proto_simple_event, screen_config, ProtoSimpleEvent};
use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey, SecretKey};

fn fixture_event(port: u16) -> ProtoSimpleEvent {
    let key = SecretKey::generate_from_rng(&mut rand::rng())
        .public_key()
        .to_public_key_der()
        .unwrap();
    let octets: Vec<_> = key.as_bytes().iter().map(|&byte| byte as i8).collect();
    ProtoSimpleEvent {
        session_id: 0,
        event: 23,
        value: Some(proto_simple_event::Value::VStr(
            serde_json::json!({"keyBytes": octets, "port": port}).to_string(),
        )),
    }
}

#[test]
fn mac_display_ignores_call_events_and_expires_with_its_lease() {
    let service = MirrorCastChannelService::new("FIXTURE_MAC", "测试电脑");
    service.replace_local_identity("FIXTURE_MAC", DeviceMode::MacBook);
    let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-display", None).unwrap();
    let id = peer.short_id.to_string();
    let routes = PluginRoutes::default();
    let (route, ctx) = fixture_context(&routes, &peer);
    let display = fixture_event(0);
    assert!(display.extract_mirror_call_key().is_none());
    let display = MirrorCastMessage::SimpleEvent(display).encode();
    let call = MirrorCastMessage::SimpleEvent(fixture_event(12345)).encode();
    for event in [&call, &display, &call] {
        assert!(service.handle_cast_rpc(&ctx, event).unwrap().is_empty());
    }
    assert!(route.claim_pending().is_empty());
    let create = fixture_display(101, screen_config::ON_CREATE);
    service.handle_cast_rpc(&ctx, &create).unwrap();
    let screen = service.screen_config(&id, 0).unwrap();
    assert_eq!(screen.signaling_lease, Some(ctx.sender.lease_id().key()));
    assert!(screen.miplay_auth_params.is_some());

    drop(route);
    let (_new_route, next) = fixture_context(&routes, &peer);
    service.handle_cast_rpc(&next, &fixture_display(102, screen_config::ON_CREATE)).unwrap();
    assert!(service.screen_config(&id, 0).unwrap().miplay_auth_params.is_none());
}

#[test]
fn mac_display_does_not_bind_other_events_or_numbered_sessions() {
    let service = MirrorCastChannelService::new("FIXTURE_MAC", "测试电脑");
    service.replace_local_identity("FIXTURE_MAC", DeviceMode::MacBook);
    let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-display", None).unwrap();
    let routes = PluginRoutes::default();
    let (route, ctx) = fixture_context(&routes, &peer);
    for (event, session_id) in [(21, 0), (22, 0), (23, 101)] {
        let offer = ProtoSimpleEvent { event, session_id, ..fixture_event(0) };
        let payload = MirrorCastMessage::SimpleEvent(offer).encode();
        service.handle_cast_rpc(&ctx, &payload).unwrap();
    }
    assert!(route.claim_pending().is_empty());
    service.handle_cast_rpc(&ctx, &fixture_display(101, screen_config::ON_CREATE)).unwrap();
    let screen = service.screen_config(&peer.short_id.to_string(), 0).unwrap();
    assert!(screen.miplay_auth_params.is_none());
}

#[test]
fn mac_display_requires_current_macbook_and_same_account_wlan() {
    let service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
    let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-display", None).unwrap();
    let routes = PluginRoutes::default();
    let offer = MirrorCastMessage::SimpleEvent(fixture_event(0)).encode();
    for (mode, medium, trust) in [
        (DeviceMode::MacBook, MediumKind::Ble, AuthenticatedTrust::SameAccount),
        (DeviceMode::MacBook, MediumKind::Wlan, AuthenticatedTrust::D2d),
        (DeviceMode::XiaomiPc, MediumKind::Wlan, AuthenticatedTrust::SameAccount),
    ] {
        service.replace_local_identity(
            if mode == DeviceMode::MacBook { "FIXTURE_MAC" } else { "FIXTURE_PC" },
            mode,
        );
        let (route, mut ctx) = fixture_context(&routes, &peer);
        ctx.medium = medium;
        ctx.trust = trust;
        service.handle_cast_rpc(&ctx, &offer).unwrap();
        assert_eq!(route.claim_pending().len(), 1);
        service.handle_cast_rpc(&ctx, &fixture_display(101, screen_config::ON_CREATE)).unwrap();
        let screen = service.screen_config(&peer.short_id.to_string(), 0).unwrap();
        assert!(screen.miplay_auth_params.is_none());
    }
}
