//! 手机端只捕获已认证的 WLAN 请求，不处理响铃、不返回热点凭据、不投递实际通知。

use super::*;
use crate::host::device_profile::{Business, IdentityPlan};
use crate::services::{
    hotspot::{HotspotMessage, RequestOpenHotspotPayload, HOTSPOT_FULL_SERVICE_NAME as HOTSPOT},
    notify_trans::{constants::METHOD_EXC_KEY, rpc_handler::SERVICE as NOTIFY, MessageEntity, TOPIC},
    ringfind::packet::RingFindPacket,
    shared_channel::protocol::{unwrap_caller_payload, CALLER_RINGFIND},
};
use interconnect_core::sdk::{
    ChannelContext, ChannelDirection, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceSpec,
    TopicContext, TopicEnvelope, TopicHandler, TopicKey, TrustPolicy,
};
use std::sync::mpsc;

const SHARED: &str = "com.milink.service:shared_channel";
const WAIT: Duration = Duration::from_secs(12);

struct Receiver {
    expected: ShortDeviceId,
    rings: mpsc::Sender<RingFindPacket>,
    hotspots: mpsc::Sender<HotspotMessage>,
    subscriptions: mpsc::Sender<serde_json::Value>,
    topics: mpsc::Sender<String>,
}

impl RpcChannelHandler for Receiver {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        ensure!(ctx.medium == MediumKind::Wlan && ctx.direction == ChannelDirection::Inbound);
        ensure!(ctx.peer.short_id == self.expected);
        match ctx.service_name.as_str() {
            SHARED => {
                if let Some((CALLER_RINGFIND, packet)) = unwrap_caller_payload(payload) {
                    self.rings.send(RingFindPacket::decode(packet)?)?;
                }
            }
            HOTSPOT => self.hotspots.send(HotspotMessage::decode(payload)?)?,
            NOTIFY => self.subscriptions.send(serde_json::from_slice(payload)?)?,
            _ => anyhow::bail!("收到未注册的服务"),
        }
        Ok(Vec::new())
    }
}

impl TopicHandler for Receiver {
    fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
        ensure!(ctx.route.medium == MediumKind::Wlan && ctx.route.peer.short_id == self.expected);
        self.topics.send(MessageEntity::decode(&payload.extend_data)?.method_name)?;
        Ok(())
    }
}

#[test]
fn secondary_xiaomi_pc_sends_ring_hotspot_and_notification_requests_over_wlan() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let expected = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    runtime.set_device_name("示例电脑").unwrap();
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    runtime.set_notification_relay_enabled(true).unwrap();
    runtime.set_identity_plan(
        runtime.account_session_generation(), DeviceMode::OtherPc,
        Some(IdentityPlan::pair(DeviceMode::OtherPc, DeviceMode::XiaomiPc)),
    ).unwrap();
    runtime.start_unified_service().unwrap();

    let engine = runtime.business_engine(Business::Ring).unwrap();
    assert!(!Arc::ptr_eq(&engine, &runtime.engine));
    let (rings, ring_rx) = mpsc::channel();
    let (hotspots, hotspot_rx) = mpsc::channel();
    let (subscriptions, subscription_rx) = mpsc::channel();
    let (topics, topic_rx) = mpsc::channel();
    let receiver = Arc::new(Receiver { expected, rings, hotspots, subscriptions, topics });
    let (phone, _, phone_id, _) = phone(&fixture);
    for (business, name) in [
        (Business::Ring, SHARED), (Business::Hotspot, HOTSPOT), (Business::Notification, NOTIFY),
    ] {
        assert!(Arc::ptr_eq(&engine, &runtime.business_engine(business).unwrap()));
        assert!(!runtime.engine.registry().is_enabled(name));
        assert!(engine.registry().is_enabled(name));
        phone.registry().register_rpc(ServiceSpec {
            canonical_name: name.into(),
            aliases: Vec::new(),
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::SameAccount,
                medium_policy: MediumPolicy::WlanOnly,
                idle_timeout: Duration::from_secs(30),
            },
            mdns_extensions: Vec::new(),
        }, receiver.clone()).unwrap();
        phone.registry().set_wlan_profile(name, engine.registry().wlan_profile(name).unwrap()).unwrap();
    }
    let topic = TopicKey::Dynamic(TOPIC.into());
    assert!(!runtime.engine.topics().is_enabled(&topic));
    assert!(engine.topics().is_enabled(&topic));
    phone.register_topic(topic, receiver).unwrap();
    phone.start().unwrap();
    let peer = phone_id.to_string();
    connect(&runtime.engine, &phone, phone_id);
    assert_eq!(runtime.start_hotspot(&peer, 0, 0).unwrap_err().code, "hotspot_route_unavailable");
    assert!(runtime.resolve_business_peer(Business::Ring, &peer).is_none());

    connect(&engine, &phone, phone_id);
    let subscription = subscription_rx.recv_timeout(WAIT).expect("未收到副身份通知订阅请求");
    assert_eq!(subscription["method"], "notificationTrans.subscribe");
    assert_eq!(subscription["params"][0], expected.to_string());
    assert_eq!(topic_rx.recv_timeout(WAIT).unwrap(), METHOD_EXC_KEY);

    // 显式指定已认证的虚构手机，空目标会进入本机响铃路径。
    runtime.start_ringfind("", "", &peer).unwrap();
    let ring = ring_rx.recv_timeout(WAIT).expect("未收到响铃请求");
    assert!(matches!(ring, RingFindPacket::StartRing { user_name, device_name, .. }
        if user_name == ACCOUNT && device_name == runtime.business_device_name(Business::Ring).unwrap()
            && device_name != runtime.device_name()));
    runtime.stop_ringfind(&peer);
    assert!(matches!(ring_rx.recv_timeout(WAIT).unwrap(), RingFindPacket::StopRing { .. }));
    assert!(!runtime.plugin_host.ringfind.impl_handle().is_ringing());

    assert_eq!(runtime.start_hotspot(&peer, 0, 0).unwrap(), 1);
    assert_eq!(hotspot_rx.recv_timeout(WAIT).unwrap(),
        HotspotMessage::RequestOpen(RequestOpenHotspotPayload::default()));
    assert_eq!(runtime.stop_hotspot(&peer).unwrap(), 1);
    assert_eq!(hotspot_rx.recv_timeout(WAIT).unwrap(), HotspotMessage::RequestCloseHotspot);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}
