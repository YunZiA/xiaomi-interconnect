//! 模拟两个身份都收到相同对端及租约的事件，确保只有被分配热点的通道能推进重试。

use super::*;
use crate::host::device_profile::{DeviceMode, IdentityPlan};
use crate::runtime::service_bus::ServiceStopToken;
use crate::services::{clipboard::history::OutboundClipboardHistory, hotspot::HotspotAction};
use interconnect_core::sdk::{
    BusinessServiceInfo, MediumKind, PeerIdentity, ShortDeviceId,
    protocol::session_registry::PluginRoutes,
};

#[test]
fn secondary_hotspot_ignores_primary_metadata_and_retries_only_its_own_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open_for_test(dir.path()).unwrap();
    let mut plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::MacBook);
    plan.assign(Business::Hotspot, DeviceMode::MacBook);
    runtime.sdk_host.set_assignment(Some(plan)).unwrap();
    assert!(!runtime.owns_business(Business::Hotspot));

    let stop = ServiceStopToken::default();
    let p2p = runtime.build_p2p_client(stop.clone(), Arc::new(OutboundClipboardHistory::new()));
    let generation = Arc::new(ServiceGeneration::new(1, stop, None, p2p));
    runtime.transport.install_generation(generation.clone());
    let peer = PeerIdentity {
        short_id: ShortDeviceId::from_bytes(*b"TEST"),
        cert_did: "example-phone".into(),
        endpoint: None,
    };
    let metadata = |package: &str| PeerMetadata {
        device_type: 1,
        business_services: vec![BusinessServiceInfo {
            package_name: package.into(),
            service_name: HOTSPOT_SERVICE_NAME.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let hotspot = &runtime.plugin_host.hotspot;
    let (token, payload) = hotspot.begin_open("EXAMPLE_PHONE", &peer.short_id.to_string(), 0, 2);
    let routes = PluginRoutes::default();
    let route = routes.register(&token.peer, HOTSPOT_SERVICE_NAME);
    let sender = route.sender();
    let receipt = sender.send_tracked(payload).unwrap();
    assert!(hotspot.bind_wlan_delivery(&token, sender.lease_id(), receipt, 0x30));
    let rejected = EngineEvent::LogicalChannelFailed {
        peer: peer.clone(),
        service_name: HOTSPOT_FULL_SERVICE_NAME.into(),
        trust_level: 0x30,
        status: Some(52019),
        detail: "示例拒绝".into(),
        lease_id: sender.lease_id(),
    };
    runtime.consume_sdk_event(&generation, EngineEvent::PeerMetadataUpdated {
        peer: peer.clone(),
        medium: MediumKind::Wlan,
        metadata: metadata("example.primary"),
    });
    runtime.consume_sdk_event(&generation, rejected.clone());
    assert_eq!(hotspot.resolve_peer_service(&token.peer, ""), HOTSPOT_FULL_SERVICE_NAME);
    assert_eq!(hotspot.last_route_failure(&token), (None, None));

    // 直接注入归属校验后的事件与快照，避免启动网络驱动。
    let (tx, events) = std::sync::mpsc::channel();
    let mut secondary = SecondaryHotspot {
        engine: runtime.engine.clone(),
        events,
        observed: Vec::new(),
    };
    tx.send(rejected).unwrap();
    secondary.consume(&runtime, &generation, vec![PeerMetadataSnapshot {
        peer,
        medium: MediumKind::Wlan,
        metadata: metadata("example.secondary"),
    }]);
    assert_eq!(hotspot.resolve_peer_service(&token.peer, ""), format!("example.secondary:{HOTSPOT_SERVICE_NAME}"));
    assert_eq!(hotspot.last_route_failure(&token).0, Some(52019));
    sender.close();
    drop(route);
    let (actions, _) = runtime.automatic_hotspot_actions();
    assert!(matches!(actions.as_slice(), [HotspotAction::RetryWlan { trust: 0x28, .. }]));
    runtime.shutdown_daemon_runtime();
}
