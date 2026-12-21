//! MirrorOS3 的 DisplayManagerImpl.openDisplay 存在逐屏协商和 WLAN 通道材料两种路径。
//! 对已提交消息 62 且回传 session_id=0 的窗口，区分通道建立时的交换与逐屏要约。

use super::*;

impl MirrorCastPeerSession {
    /// 换端口与重发保留原屏幕归属。新窗口只接受同租约内唯一、已提交的发送应用请求。
    pub(super) fn uses_window_auth(&self, screen: u32, session: u64, source: i32) -> bool {
        if session != 0 || screen == 0 || !self.signaling_lease_is_live() {
            return false;
        }
        if let Some(existing) = self
            .screens
            .get(&screen)
            .filter(|s| s.session_id == session)
        {
            return existing.uses_window_auth;
        }
        source == create_screen_reason::SEND_APP
            && self.relays.awaiting_app_window()
            && self.used_offers.len() == 1
            && !matches!(
                self.pending_channel_auth,
                PendingChannelAuth::Ambiguous | PendingChannelAuth::Pending(_)
            )
            && self
                .relays
                .window_auth
                .as_ref()
                .is_some_and(|auth| auth.ready_key(self.signaling_lease_key()).is_some())
    }

    pub(super) fn auth_for_display(
        &self,
        display: &MirrorScreenDisplayConfig,
    ) -> Option<MiPlayCallKey> {
        if display.uses_window_auth {
            let lease = self.signaling_lease_key()?;
            if display.signaling_lease != Some(lease) || !self.signaling_lease_is_live() {
                return None;
            }
            return self.relays.window_auth.as_ref()?.ready_key(Some(lease));
        }
        self.auth_for_session(display.session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::protocol::session_registry::PluginRoutes;
    use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey, SecretKey};
    use std::time::Duration;

    fn event(id: u64, event: i32, value: proto_simple_event::Value) -> MirrorCastMessage {
        MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: id,
            event,
            value: Some(value),
        })
    }

    fn display(screen_id: u32, configuration: i32) -> MirrorCastMessage {
        MirrorCastMessage::ScreenConfigurationChanged(Box::new(ProtoScreenConfigurationChanged {
            session_id: 0,
            screen_id,
            configuration,
            on_create_from: create_screen_reason::SEND_APP,
            port: 7236 + screen_id,
            ..Default::default()
        }))
    }

    #[test]
    fn early_exchange_is_scoped_to_confirmed_unnumbered_app_windows_on_one_lease() {
        check_window_exchange(true);
    }

    #[test]
    fn failed_early_reply_cannot_authorize_an_unnumbered_app_window() {
        check_window_exchange(false);
    }

    fn check_window_exchange(submitted: bool) {
        let peer = "F1F2F3F4";
        let service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let routes = PluginRoutes::default();
        let route = routes.register(peer, MIRROR_CAST_FULL_SERVICE_NAME);
        let sender = route.sender();
        let lease = sender.lease_id().key();
        let receive = |msg: MirrorCastMessage| {
            service
                .handle_authenticated_channel_payload(peer, &msg.encode(), &sender)
                .unwrap()
        };
        receive(MirrorCastMessage::Raw {
            msg_type: msg_type::CAPABILITIES,
            payload: app_relay::Capabilities {
                capabilities: HashMap::from([("example.fixture".into(), "app_drag_drop;".into())]),
                is_handshake: false,
            }
            .encode_to_vec(),
        });
        let key = SecretKey::generate_from_rng(&mut rand::rng())
            .public_key()
            .to_public_key_der()
            .unwrap();
        receive(event(
            0,
            23,
            proto_simple_event::Value::VStr(
                serde_json::json!({"keyBytes":key.as_bytes()}).to_string(),
            ),
        ));
        let mut replies = route.claim_pending();
        assert_eq!(replies.len(), 1);
        let result = replies.pop().unwrap().submit_with(|_| {
            if submitted {
                Ok(())
            } else {
                Err("模拟发送失败")
            }
        });
        assert_eq!(result.is_ok(), submitted);
        for screen_id in [1, 2] {
            let replies = receive(event(
                100 + u64::from(screen_id),
                16,
                proto_simple_event::Value::VUint32(1),
            ));
            assert_eq!(replies.last().unwrap()[0], msg_type::REQUEST_APP_SCREEN);
            let matches_window = |screen, session, source| {
                service.sessions.read().unwrap()[peer].uses_window_auth(screen, session, source)
            };
            assert!(!matches_window(
                screen_id,
                0,
                create_screen_reason::SEND_APP
            ));
            for reply in replies {
                service.signal_result(peer, lease, &reply, true);
            }
            assert!(!matches_window(0, 0, create_screen_reason::SEND_APP));
            assert!(!matches_window(
                screen_id,
                42,
                create_screen_reason::SEND_APP
            ));
            assert!(!matches_window(
                screen_id,
                0,
                create_screen_reason::OUTBOUND_APP
            ));
            receive(display(screen_id, screen_config::ON_CREATE));
            let cfg = service.screen_config(peer, screen_id).unwrap();
            if !submitted {
                assert!(!cfg.uses_window_auth);
                assert!(service
                    .wait_authenticated_display(peer, &cfg, Duration::ZERO, || false)
                    .is_none());
                return;
            }
            assert!(cfg.uses_window_auth);
            assert!(service
                .wait_authenticated_display(peer, &cfg, Duration::ZERO, || false)
                .is_some());
        }
        receive(display(3, screen_config::ON_CREATE));
        assert!(service.screen_config(peer, 3).is_none());
        receive(display(1, screen_config::ON_HIDE));
        assert!(service.screen_config(peer, 1).is_none());
        let second = service.screen_config(peer, 2).unwrap();
        assert!(second.miplay_auth_params.is_some());
        let _replacement = routes.register(peer, MIRROR_CAST_FULL_SERVICE_NAME);
        assert!(service
            .wait_authenticated_display(peer, &second, Duration::ZERO, || false)
            .is_none());
    }
}
