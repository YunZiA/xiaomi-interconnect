//! 类型 21 主身份与投屏副身份并行时，仅后者可提交投屏信令。
//! 虚构手机只记录指令，不返回建屏事件，不启动渲染或访问系统窗口。

use super::*;
use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
use crate::host::device_profile::{Business, IdentityPlan};
use crate::services::mirror::protocol::{
    screen_action, MirrorCastMessage, ProtoAppInfo, ProtoRecentApps, MIRROR_CAST_FULL_SERVICE_NAME,
    MIRROR_RECENT_APPS_FULL_SERVICE_NAME, RECENT_APPS_ACTION_RESPONSE,
};
use interconnect_core::sdk::{
    ble::{build_fcc0_service_data, XiaomiBleAdvertisement},
    ChannelContext, ChannelProfile, EngineEvent, MediumPolicy, RpcChannelHandler, ServiceSpec, TrustPolicy,
};
use std::sync::mpsc;

const PACKAGE: &str = "example.fixture";

struct CastCollector {
    expected: ShortDeviceId,
    tx: mpsc::Sender<ScreenRequest>,
}

#[derive(Debug, PartialEq)]
enum ScreenRequest {
    Mirror,
    App(String),
}

impl RpcChannelHandler for CastCollector {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        ensure!(ctx.medium == MediumKind::Wlan && ctx.peer.short_id == self.expected);
        // 开屏后会补发信任查询、握手和屏幕参数，应用请求不依赖这些帧的到达顺序。
        for msg in MirrorCastMessage::decode_all(payload)? {
            match msg {
                MirrorCastMessage::RecentApps(query) => {
                    ensure!(query == ProtoRecentApps::request());
                    let reply = ProtoRecentApps {
                        action: RECENT_APPS_ACTION_RESPONSE,
                        app_info: vec![ProtoAppInfo {
                            package_name: PACKAGE.into(),
                            sub_screen_enabled: true,
                            ..Default::default()
                        }],
                        ..Default::default()
                    };
                    return Ok(vec![MirrorCastMessage::RecentApps(reply).encode()]);
                }
                MirrorCastMessage::ScreenAction(a) if a.action == screen_action::OPEN_MIRROR_SCREEN => {
                    self.tx.send(ScreenRequest::Mirror)?;
                }
                MirrorCastMessage::RequestAppScreen(r) => {
                    self.tx.send(ScreenRequest::App(r.package_name))?;
                }
                _ => {}
            }
        }
        Ok(Vec::new())
    }
}

#[test]
fn secondary_macbook_owns_wlan_mirror_and_recent_app_requests() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let mac = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let expected = ShortDeviceId::from_hex(&mac.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    runtime.set_mirror_relay_enabled(true).unwrap();
    let plan = IdentityPlan::pair(DeviceMode::OtherPc, DeviceMode::MacBook);
    runtime.set_identity_plan(
        runtime.account_session_generation(), DeviceMode::OtherPc, Some(plan),
    ).unwrap();
    runtime.start_unified_service().unwrap();
    let engine = runtime.business_engine(Business::Mirror).unwrap();
    assert!(!Arc::ptr_eq(&engine, &runtime.engine));
    assert!(!runtime.engine.registry().is_enabled(MIRROR_CAST_FULL_SERVICE_NAME));
    assert!(engine.registry().is_enabled(MIRROR_CAST_FULL_SERVICE_NAME));
    let profile = engine.registry().wlan_profile("cast").unwrap();
    assert!(!profile.allow_p2p_upgrade && !profile.accept_p2p_upgrade_fallback);
    assert_eq!(profile.lan_fallback_wire_service, None);

    let (tx, rx) = mpsc::channel();
    let collector = Arc::new(CastCollector { expected, tx });
    let (phone, id) = phone_with_cast_handler(
        &fixture, "phone-secondary-cast", collector.clone(),
    );
    phone.registry().register_rpc(ServiceSpec {
        canonical_name: MIRROR_RECENT_APPS_FULL_SERVICE_NAME.into(),
        aliases: Vec::new(),
        capability_mask: 0,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::SameAccount,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: Duration::from_secs(30),
        },
        mdns_extensions: Vec::new(),
    }, collector).unwrap();
    phone.registry().set_wlan_profile(
        MIRROR_RECENT_APPS_FULL_SERVICE_NAME,
        engine.registry().wlan_profile(MIRROR_RECENT_APPS_FULL_SERVICE_NAME).unwrap(),
    ).unwrap();
    phone.start().unwrap();
    let peer = id.to_string();
    connect(&runtime.engine, &phone, id);
    assert_eq!(runtime.query_recent_apps(&peer).unwrap_err().code, "device_offline");
    assert_eq!(runtime.open_recent_app(&peer, 0, PACKAGE).unwrap_err().code, "device_offline");
    assert!(rx.try_recv().is_err());

    connect(&engine, &phone, id);
    let mut data = build_fcc0_service_data(id.to_bytes(), account_hash_for_uid(ACCOUNT), "示例手机", &[]);
    data[2] = 1;
    let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
    let mut candidate = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
    candidate.ip_addresses = vec![Ipv4Addr::LOCALHOST.to_string()];
    candidate.kcp_port = Some(phone.snapshot().wlan_endpoint.unwrap().port());
    engine.discovery().unwrap().record_ble_device(candidate);

    let (_, apps) = runtime.query_recent_apps(&peer).unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].package_name, PACKAGE);
    assert_eq!(runtime.open_mirror_screen(&peer, "").unwrap(), (true, false));
    let wait = Duration::from_secs(10);
    assert_eq!(rx.recv_timeout(wait).unwrap(), ScreenRequest::Mirror);
    assert_eq!(runtime.open_recent_app(&peer, 0, PACKAGE).unwrap(), 1);
    assert_eq!(rx.recv_timeout(wait).unwrap(), ScreenRequest::App(PACKAGE.into()));
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    runtime.stop_mirror_screen(&peer, "");
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn secondary_xiaomi_pc_reverses_only_its_own_cast_fallback_over_wlan() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let expected = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    runtime.set_mirror_relay_enabled(true).unwrap();
    let plan = IdentityPlan::pair(DeviceMode::OtherPc, DeviceMode::XiaomiPc);
    runtime.set_identity_plan(
        runtime.account_session_generation(), DeviceMode::OtherPc, Some(plan),
    ).unwrap();
    runtime.start_unified_service().unwrap();
    let engine = runtime.business_engine(Business::Mirror).unwrap();
    let profile = engine.registry().wlan_profile("cast").unwrap();
    assert!(!profile.allow_p2p_upgrade && profile.accept_p2p_upgrade_fallback);
    assert_eq!(profile.lan_fallback_wire_service.as_deref(), Some(MIRROR_CAST_FULL_SERVICE_NAME));

    let (tx, rx) = mpsc::channel();
    let (phone, id) = phone_with_cast_handler(
        &fixture, "phone-secondary-takeover", Arc::new(CastCollector { expected, tx }),
    );
    phone.start().unwrap();
    connect(&engine, &phone, id);
    let peer = engine.snapshot().message_center_peers.into_iter()
        .find(|entry| entry.peer.short_id == id && entry.medium == MediumKind::Wlan).unwrap().peer;
    // 回环地址不满足真实同网检测。模拟 SDK 发出 52020 后的事件，反向开屏走实际认证通道。
    let intercept = |wire: &str| EngineEvent::InboundLanFallbackTriggered {
        peer: peer.clone(),
        service_name: MIRROR_CAST_FULL_SERVICE_NAME.into(),
        wire_service: wire.into(),
    };
    runtime.consume_lan_cast_fallback(&runtime.engine, intercept(MIRROR_CAST_FULL_SERVICE_NAME));
    runtime.consume_lan_cast_fallback(&engine, intercept("fixture:cast"));
    assert!(!runtime.plugin_host.cast.is_device_active(&id.to_string()));
    runtime.consume_lan_cast_fallback(&engine, intercept(MIRROR_CAST_FULL_SERVICE_NAME));
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), ScreenRequest::Mirror);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    runtime.stop_mirror_screen(&id.to_string(), "");
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}
