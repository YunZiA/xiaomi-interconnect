//! 手机发送应用时可复用已建立的双向 cast 通道。这里只申请空的 WLAN 信令租约，
//! 不创建投屏操作或请求显示。实际开屏仍由手机预备事件或本机用户操作触发。

use crate::services::mirror::protocol::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE, MIRROR_CAST_SERVICE_ID,
    MIRROR_CAST_TRUST_LEVEL,
};
use interconnect_core::sdk::{
    ChannelLeaseKey, ChannelSender, EngineRoutes, EngineSnapshot, MediumKind, MessageCenterPeer,
    PeerMetadata, PeerMetadataSnapshot, ShortDeviceId,
};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct RelayStandby(Mutex<HashMap<ShortDeviceId, Attempt>>);

struct Attempt {
    sender: Option<ChannelSender>,
    retry_at: Instant,
    delay: Duration,
}

fn supports_relay(ready: &MessageCenterPeer, metadata: &[PeerMetadataSnapshot]) -> bool {
    ready.medium == MediumKind::Wlan
        && metadata.iter().any(|entry| {
            entry.medium == MediumKind::Wlan
                && entry.peer.short_id == ready.peer.short_id
                && entry.peer.cert_did == ready.peer.cert_did
                && entry.metadata.device_type == 1
                && advertises_cast(&entry.metadata)
        })
}

pub(crate) fn advertises_cast(metadata: &PeerMetadata) -> bool {
    metadata.business_services.iter().any(|service| {
        service.service_name == MIRROR_CAST_FULL_SERVICE_NAME
            || (service.service_name == MIRROR_CAST_SERVICE_ID
                && (service.package_name.is_empty() || service.package_name == MIRROR_CAST_PACKAGE))
    })
}

impl RelayStandby {
    #[cfg(test)]
    pub(crate) fn track_fixture(&self, id: ShortDeviceId, sender: ChannelSender) {
        let now = Instant::now();
        let mut attempt = Attempt::new(now);
        attempt.try_open(now, || Some(sender));
        self.0.lock().unwrap().insert(id, attempt);
    }

    pub(crate) fn tick(&self, routes: &EngineRoutes, snapshot: &EngineSnapshot, enabled: bool) {
        if !enabled {
            self.clear();
            return;
        }
        let now = Instant::now();
        let mut peers = self.0.lock().unwrap();
        peers.retain(|id, _| {
            snapshot
                .message_center_peers
                .iter()
                .any(|ready| ready.medium == MediumKind::Wlan && ready.peer.short_id == *id)
        });
        for ready in &snapshot.message_center_peers {
            let id = ready.peer.short_id;
            if !supports_relay(ready, &snapshot.peer_metadata)
                || routes
                    .sender_for(&id.to_string(), MIRROR_CAST_FULL_SERVICE_NAME)
                    .is_some()
            {
                continue;
            }
            let attempt = peers.entry(id).or_insert_with(|| Attempt::new(now));
            attempt.try_open(now, || {
                // SDK 在同一把路由锁下检查已有邮箱和申请新租约，不能覆盖并发开通的通道。
                match routes.open_rpc_channel(
                    id, MIRROR_CAST_FULL_SERVICE_NAME, None, Some(MIRROR_CAST_TRUST_LEVEL),
                ) {
                    Ok(sender) => {
                        tracing::info!(lease=?sender.lease_id().key(), "应用流转已申请 WLAN 待机通道");
                        Some(sender)
                    }
                    Err(error) => {
                        tracing::debug!(code=error.code().as_str(), "应用流转待机通道未入队");
                        None
                    }
                }
            });
        }
    }

    pub(crate) fn owns(&self, id: ShortDeviceId, lease: ChannelLeaseKey) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|attempt| attempt.sender.as_ref())
            .is_some_and(|sender| sender.lease_id().key() == lease)
    }

    pub(crate) fn clear(&self) {
        for (_, attempt) in self.0.lock().unwrap().drain() {
            if let Some(sender) = attempt.sender {
                sender.close();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::{
        protocol::session_registry::PluginRoutes, BusinessServiceInfo, PeerIdentity,
    };

    #[test]
    fn only_authenticated_wlan_phone_with_matching_cast_metadata_is_eligible() {
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-phone", None).unwrap();
        let mut ready = MessageCenterPeer {
            peer: peer.clone(),
            medium: MediumKind::Wlan,
        };
        let mut entries = [PeerMetadataSnapshot {
            peer,
            medium: MediumKind::Wlan,
            metadata: PeerMetadata {
                device_type: 1,
                ..Default::default()
            },
        }];
        assert!(!supports_relay(&ready, &entries));
        entries[0]
            .metadata
            .business_services
            .push(BusinessServiceInfo {
                package_name: MIRROR_CAST_PACKAGE.into(),
                service_name: MIRROR_CAST_SERVICE_ID.into(),
                ..Default::default()
            });
        assert!(supports_relay(&ready, &entries));
        ready.medium = MediumKind::Ble;
        assert!(!supports_relay(&ready, &entries));
        ready.medium = MediumKind::Wlan;
        entries[0].medium = MediumKind::Ble;
        assert!(!supports_relay(&ready, &entries));
        entries[0].medium = MediumKind::Wlan;
        entries[0].metadata.device_type = 4;
        assert!(!supports_relay(&ready, &entries));
        entries[0].metadata.device_type = 1;
        entries[0].peer.cert_did = "fixture-other".into();
        assert!(!supports_relay(&ready, &entries));
    }

    #[test]
    fn duplicate_open_is_suppressed_and_fast_failures_back_off() {
        let routes = PluginRoutes::default();
        let route = routes.register("F1F2F3F4", MIRROR_CAST_FULL_SERVICE_NAME);
        let now = Instant::now();
        let mut attempt = Attempt::new(now);
        attempt.try_open(now, || Some(route.sender()));
        attempt.try_open(now, || panic!("不可重复协商"));
        assert!(route.mark_established());
        attempt.try_open(now + Duration::from_secs(1), || panic!("不可替换活动通道"));
        route.sender().close();
        attempt.try_open(now + Duration::from_secs(2), || panic!("短时断开须退避"));
        attempt.try_open(now + Duration::from_secs(30), || None);
        attempt.try_open(now + Duration::from_secs(89), || panic!("重试间隔应延长"));
        assert_eq!(attempt.retry_at, now + Duration::from_secs(90));
    }

    #[test]
    fn disabling_standby_does_not_close_a_replacement_lease() {
        let routes = PluginRoutes::default();
        let id = ShortDeviceId::from_bytes([0xf1, 0xf2, 0xf3, 0xf4]);
        let standby = RelayStandby::default();
        let old = routes.register(&id.to_string(), MIRROR_CAST_FULL_SERVICE_NAME);
        standby.track_fixture(id, old.sender());
        let new = routes.register(&id.to_string(), MIRROR_CAST_FULL_SERVICE_NAME);
        assert!(!standby.owns(id, new.sender().lease_id().key()));
        standby.clear();
        assert!(new.sender().is_open());
    }
}

impl Attempt {
    fn new(now: Instant) -> Self {
        Self {
            sender: None,
            retry_at: now,
            delay: Duration::from_secs(30),
        }
    }

    fn try_open(&mut self, now: Instant, open: impl FnOnce() -> Option<ChannelSender>) {
        if let Some(sender) = &self.sender {
            if sender.is_open() {
                return;
            }
            let result = sender.snapshot();
            tracing::info!(lease=?sender.lease_id().key(), opened=result.was_established,
                status=?result.wire_status, reason=?result.close_reason, "应用流转待机通道已结束");
            if result.was_established && now >= self.retry_at {
                *self = Self::new(now);
            }
            self.sender = None;
        }
        if now >= self.retry_at {
            self.retry_at = now + self.delay;
            self.delay = (self.delay * 2).min(Duration::from_secs(300));
            self.sender = open();
        }
    }
}
