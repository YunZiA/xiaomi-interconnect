//! 区分握手端口声明与远程目录访问能力。妙享 18.06.01 的 HandshakeMessage
//! 用第 5 个字段传递 HTTP 资源端口，远程内容服务还要单独判断是否启用。

use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

/// 当前设备和信令租约的资源声明。只用于诊断，不能据此建立未授权的连接。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "port", rename_all = "snake_case")]
pub enum FileServerAdvertisement {
    /// 当前租约和地址上还没有收到对端握手。
    #[default]
    Unobserved,
    /// 已收到握手，第 5 个字段缺省或为 0。
    NotAdvertised,
    InvalidPort,
    Advertised(NonZeroU16),
}

impl FileServerAdvertisement {
    pub(super) fn from_handshake(port: u32) -> Self {
        match u16::try_from(port).map(NonZeroU16::new) {
            Ok(Some(port)) => Self::Advertised(port),
            Ok(None) => Self::NotAdvertised,
            Err(_) => Self::InvalidPort,
        }
    }

    /// 日志只记录协商结果，不记录对端地址和端口。
    pub(super) fn status(self) -> &'static str {
        match self {
            Self::Unobserved => "unobserved",
            Self::NotAdvertised => "not_advertised",
            Self::InvalidPort => "invalid_port",
            Self::Advertised(_) => "advertised",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use interconnect_core::sdk::protocol::session_registry::PluginRoutes;
    use serde_json::json;

    const PEER: &str = "fixture-phone";

    fn handshake(port: u32) -> Vec<u8> {
        MirrorCastMessage::Handshake(ProtoHandshake {
            file_server_port: port,
            ..Default::default()
        })
        .encode()
    }

    fn snapshot(service: &MirrorCastChannelService) -> serde_json::Value {
        let sessions = service.sessions_snapshot();
        let session = sessions.iter().find(|s| s.peer_id == PEER).unwrap();
        serde_json::to_value(session).unwrap()["file_server"].clone()
    }

    #[test]
    fn only_authenticated_peer_handshakes_replace_the_announcement() {
        let svc = MirrorCastChannelService::new("fixture-desktop", "测试电脑");
        svc.handle_channel_payload(PEER, &handshake(12345)).unwrap();
        assert_eq!(snapshot(&svc), json!({"status": "unobserved"}));
        let routes = PluginRoutes::default();
        let route = routes.register(PEER, MIRROR_CAST_FULL_SERVICE_NAME);
        for (port, expected) in [
            (1, json!({"status": "advertised", "port": 1})),
            (65535, json!({"status": "advertised", "port": 65535})),
            (65538, json!({"status": "invalid_port"})),
            (u32::MAX, json!({"status": "invalid_port"})),
            (12345, json!({"status": "advertised", "port": 12345})),
            (0, json!({"status": "not_advertised"})),
        ] {
            svc.handle_authenticated_channel_payload(PEER, &handshake(port), &route.sender())
                .unwrap();
            assert_eq!(snapshot(&svc), expected);
        }
    }

    #[test]
    fn relay_and_phone_cast_replies_do_not_announce_a_remote_file_server() {
        for reason in [1, 2] {
            let svc = MirrorCastChannelService::new("fixture-desktop", "测试电脑");
            let routes = PluginRoutes::default();
            let route = routes.register(PEER, MIRROR_CAST_FULL_SERVICE_NAME);
            let prepare = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                session_id: 101,
                event: 16,
                value: Some(proto_simple_event::Value::VUint32(reason)),
            });
            let replies = svc
                .handle_authenticated_channel_payload(PEER, &prepare.encode(), &route.sender())
                .unwrap();
            assert!(replies
                .iter()
                .any(|frame| frame.first() == Some(&msg_type::HANDSHAKE)));

            let display = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                ProtoScreenConfigurationChanged {
                    session_id: 101,
                    configuration: screen_config::ON_CREATE,
                    port: 12345,
                    ..Default::default()
                },
            ));
            svc.handle_authenticated_channel_payload(PEER, &display.encode(), &route.sender())
                .unwrap();
            assert_eq!(snapshot(&svc), json!({"status": "unobserved"}));
        }
    }

    #[test]
    fn lease_replacement_address_change_and_close_invalidate_the_port() {
        let svc = MirrorCastChannelService::new("fixture-desktop", "测试电脑");
        let routes = PluginRoutes::default();
        let first = routes.register(PEER, MIRROR_CAST_FULL_SERVICE_NAME);
        let old = first.sender();
        svc.set_peer_ip(PEER, "192.0.2.1");
        svc.handle_authenticated_channel_payload(PEER, &handshake(12345), &old)
            .unwrap();
        let replacement = routes.register(PEER, MIRROR_CAST_FULL_SERVICE_NAME);
        let current = replacement.sender();
        assert_eq!(snapshot(&svc), json!({"status": "unobserved"}));
        svc.handle_authenticated_channel_payload(
            PEER,
            &MirrorCastMessage::Heartbeat.encode(),
            &current,
        )
        .unwrap();
        assert_eq!(snapshot(&svc), json!({"status": "unobserved"}));
        svc.handle_authenticated_channel_payload(PEER, &handshake(23456), &current)
            .unwrap();
        svc.close_signaling_lease(PEER, old.lease_id().key());
        svc.handle_authenticated_channel_payload(PEER, &handshake(12345), &old)
            .unwrap();
        svc.set_peer_ip(PEER, "192.0.2.1");
        assert_eq!(
            snapshot(&svc),
            json!({"status": "advertised", "port": 23456})
        );
        svc.set_peer_ip(PEER, "192.0.2.2");
        assert_eq!(snapshot(&svc), json!({"status": "unobserved"}));
        svc.handle_authenticated_channel_payload(PEER, &handshake(23456), &current)
            .unwrap();
        svc.close_signaling_lease(PEER, current.lease_id().key());
        assert_eq!(snapshot(&svc), json!({"status": "unobserved"}));
    }
}
