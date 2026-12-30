//! 投屏数据通道的业务控制、心跳及生命周期。不参与物理会话认证或端口协商。

use super::{protocol::MirrorCastChannelService, session::CastSession};
use crate::host::device_profile::DeviceMode;
use interconnect_core::sdk::{
    ChannelContext, ChannelDirection, ChannelProfile, CloseReason, MediumPolicy, RpcChannelHandler,
    RpcWorkerPoll, ServiceRegistry, ServiceSpec, TrustPolicy, WlanChannelProfile,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

struct NativeMirrorChannel {
    cast: Arc<CastSession>,
    service: Arc<MirrorCastChannelService>,
}

struct OperationOwner {
    cast: Arc<CastSession>,
    sender: interconnect_core::sdk::ChannelSender,
    operation: Option<Arc<interconnect_core::driver_api::StopToken>>,
}

impl Drop for OperationOwner {
    fn drop(&mut self) {
        if self.sender.snapshot().close_reason != Some(CloseReason::Replaced) {
            if let Some(operation) = self.operation.as_ref() {
                self.cast.finish_operation(operation);
            }
        }
    }
}

impl RpcChannelHandler for NativeMirrorChannel {
    fn worker_poll(&self, ctx: &ChannelContext) -> Option<RpcWorkerPoll> {
        let peer = ctx.peer.short_id.to_string();
        let peer_ip = ctx.peer.endpoint.map(|endpoint| endpoint.ip().to_string());
        if let Some(ip) = peer_ip.as_deref() {
            self.service.set_peer_ip(&peer, ip.to_owned());
        }
        let outbound = ctx.direction == ChannelDirection::Outbound;
        if !outbound
            && ctx.sender.snapshot().state == interconnect_core::sdk::ChannelState::Open
            && ctx.sender.is_open()
            && self
                .cast
                .prepare_for_inbound_lease(&peer, peer_ip.as_deref())
        {
            self.service.clear_session_for(&peer);
        }
        if ctx.sender.is_open() {
            self.service.bind_signaling_lease(&peer, &ctx.sender);
        }
        // 数据工作者只取得当前操作的身份，不能复位用户已撤销的操作。
        let cast = self.cast.clone();
        let service = self.service.clone();
        let sender = ctx.sender.clone();
        let mut owner = OperationOwner {
            cast: cast.clone(),
            sender: sender.clone(),
            operation: cast
                .operation_for(&peer)
                .filter(|operation| !operation.is_stopped()),
        };
        let mut started = None;
        let mut bootstrapped = false;
        let mut last_heartbeat = Instant::now();
        let mut saw_streaming = false;
        let mut closing = false;
        Some(Box::new(move || {
            use super::{protocol::MirrorCastMessage, session::CastSessionState};
            let now = Instant::now();
            if let Some(operation) = cast.operation_for(&peer) {
                if owner
                    .operation
                    .as_ref()
                    .is_some_and(|old| !Arc::ptr_eq(old, &operation))
                {
                    // 已经服务过旧操作的工作者不得接管新操作或领取它的反控消息。
                    sender.close();
                    return Ok(Vec::new());
                }
                if !operation.is_stopped() && owner.operation.is_none() {
                    owner.operation = Some(operation);
                    started = None;
                    saw_streaming = false;
                    closing = false;
                }
            }
            let Some(start) = started else {
                started = Some(now);
                if outbound && !bootstrapped {
                    bootstrapped = true;
                    // 显式解锁冷启动已由 `unlock_phone` 按序先发 `Handshake` 再发 `StatusAction(event_mode=1)`，
                    // 此处只补发屏幕参数，避免重复下发握手与被动 `StatusAction(event_mode=0)` 引发手机端状态冲突。
                    if service.unlock_request_pending(&peer) {
                        let _ = sender.send(service.build_sink_sync_screen_frame());
                    } else {
                        // `open_native_mirror_cast` 已在邮箱首条写入 OpenMirrorScreen；
                        // 紧随其后先发送接收端握手（含设备名），再补齐信任查询与屏幕参数，
                        // 同一租约仅发一次。
                        for frame in service.build_sink_bootstrap_frames() {
                            let _ = sender.send(frame);
                        }
                    }
                }
                return Ok(Vec::new());
            };
            let lease = sender.lease_id().key();
            let pending = service.poll_relay(&peer, lease);
            // 显式解锁可能紧接着投屏停止到达。请求存活期间仍须让原信令租约
            // 排空 Trust/Auth 帧，不能因旧投屏操作已撤销而提前关闭通道。
            let unlock_pending = service.unlock_request_pending(&peer);
            let in_use = pending || unlock_pending || cast.lease_active(&peer, lease);
            let stop_requested = !unlock_pending
                && (cast.is_stop_requested_for(&peer)
                    || owner
                        .operation
                        .as_ref()
                        .is_some_and(|operation| operation.is_stopped())
                    || !in_use
                        && peer_ip
                            .as_deref()
                            .is_some_and(|ip| cast.is_stop_requested_for(ip)));
            if closing && (!in_use || stop_requested) {
                sender.close();
                return Ok(Vec::new());
            }
            closing = false;
            let mut outbound_packets = service.drain_outbound_for(&peer);
            let state = cast.current_state_for(&peer);
            saw_streaming |= matches!(state, CastSessionState::Streaming);
            if stop_requested
                || !in_use
                    && (now.duration_since(start) >= Duration::from_secs(3600)
                        || (outbound
                            && !saw_streaming
                            && now.duration_since(start) >= Duration::from_secs(25))
                        || (saw_streaming
                            && !matches!(
                                state,
                                CastSessionState::Streaming | CastSessionState::Paused
                            )))
            {
                // 先由唯一 RPC worker 发送剩余业务命令，下一轮才撤销本次租约。
                closing = true;
                return Ok(outbound_packets);
            }
            if now.duration_since(last_heartbeat) >= Duration::from_secs(2) {
                last_heartbeat = now;
                outbound_packets.push(MirrorCastMessage::Heartbeat.encode());
            }
            Ok(outbound_packets)
        }))
    }

    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        if !ctx.sender.is_open() {
            return Ok(Vec::new());
        }
        let peer = ctx.peer.short_id.to_string();
        super::protocol::trace::packet(
            &peer,
            ctx.sender.lease_id().key(),
            "rx",
            "received",
            payload,
        );
        let mut replies =
            match self
                .service
                .handle_cast_rpc(ctx, payload)
            {
                Ok(replies) => replies,
                Err(error) => {
                    tracing::warn!(lease=?ctx.sender.lease_id().key(),%error,"投屏信令处理失败");
                    Vec::new()
                }
            };
        if self
            .service
            .owns_signaling_lease(&peer, ctx.sender.lease_id().key())
        {
            replies.extend(self.service.drain_outbound_for(&peer));
        }
        for reply in &replies {
            super::protocol::trace::packet(
                &peer,
                ctx.sender.lease_id().key(),
                "tx",
                "generated",
                reply,
            );
        }
        Ok(replies)
    }

    fn on_send_result(&self, ctx: &ChannelContext, payload: &[u8], submitted: bool) {
        let peer = ctx.peer.short_id.to_string();
        if submitted && ctx.sender.is_open() {
            self.service.bind_signaling_lease(&peer, &ctx.sender);
        }
        self.service.signal_result(
            &peer,
            ctx.sender.lease_id().key(),
            payload,
            submitted,
        );
    }

    fn on_close(&self, ctx: &ChannelContext, _reason: CloseReason) {
        self.cast
            .stop_lease(&ctx.peer.short_id.to_string(), ctx.sender.lease_id().key());
        self.service
            .close_signaling_lease(&ctx.peer.short_id.to_string(), ctx.sender.lease_id().key());
    }
}

pub(crate) fn register_native(
    registry: &ServiceRegistry,
    cast: Arc<CastSession>,
    service: Arc<MirrorCastChannelService>,
) -> anyhow::Result<()> {
    use crate::services::InterconnectService;
    registry.register_rpc(
        ServiceSpec {
            canonical_name: "com.xiaomi.mirror:cast".into(),
            aliases: vec!["cast".into(), "car-cast".into()],
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(3600),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(NativeMirrorChannel { cast, service }),
    )
}

/// 按当前设备身份与同网局域网优先开关登记投屏的 WLAN 线路参数。
///
/// 小米电脑（类型 4）会收到手机 `RemoteDevicePC` 按 `WIFI_P2P (32)` 发起的同网试探：
/// - 固定保持 `allow_p2p_upgrade = true` 与 `accept_p2p_upgrade_fallback = true` 表达协议契约能力，
///   运行时是否准许升级由 `P2pPolicy` 与 `HostAdapter` 单源动态裁决；
/// - 当 `prefer_lan_on_same_subnet` 为真时配置 `lan_fallback_wire_service`，同网回复 `52020`
///   并由上层反向发起 `WLAN (128)` 投屏接管；为假时清空该字段以便放行同网直连升级。
/// MacBook（类型 14）始终保留 WLAN 线路，不登记同网 P2P 回落或升级能力。
pub(crate) fn configure_wlan_profile(
    registry: &ServiceRegistry,
    mode: DeviceMode,
    prefer_lan_on_same_subnet: bool,
) -> anyhow::Result<()> {
    let mut profile = WlanChannelProfile {
        allowed_wire_trust_levels: vec![0x10, 0x30],
        default_wire_trust: 0x30,
        compatible_socket_response: true,
        allow_unwrapped_rpc: true,
        ..Default::default()
    };
    match mode {
        DeviceMode::XiaomiPc => {
            profile.accept_p2p_upgrade_fallback = true;
            profile.allow_p2p_upgrade = true;
            if prefer_lan_on_same_subnet {
                profile.lan_fallback_wire_service = Some(
                    super::protocol::MIRROR_CAST_FULL_SERVICE_NAME.to_owned(),
                );
            }
        }
        DeviceMode::MacBook | DeviceMode::OtherPc => {}
        // 平板沿用电脑证书；协议契约保留直连能力，实际入组由宿主策略动态判定。
        DeviceMode::XiaomiPad => {
            profile.accept_p2p_upgrade_fallback = true;
            profile.allow_p2p_upgrade = true;
        }
    }
    registry.set_wlan_profile(super::protocol::MIRROR_CAST_FULL_SERVICE_NAME, profile)
}

#[cfg(test)]
mod tests {
    mod macbook;

    use super::*;
    use crate::services::mirror::protocol::{MirrorCastMessage, ProtoCommand};
    use interconnect_core::sdk::{
        protocol::session_registry::PluginRoutes, AuthenticatedTrust, MediumKind, PeerIdentity,
    };

    fn fixture_context(
        routes: &PluginRoutes,
        peer: &PeerIdentity,
    ) -> (
        interconnect_core::sdk::protocol::session_registry::PluginRouteGuard,
        ChannelContext,
    ) {
        let route = routes.register(&peer.short_id.to_string(), "com.xiaomi.mirror:cast");
        let ctx = ChannelContext {
            peer: peer.clone(),
            service_name: "com.xiaomi.mirror:cast".into(),
            channel_id: 1,
            direction: ChannelDirection::Inbound,
            medium: MediumKind::Wlan,
            trust: AuthenticatedTrust::SameAccount,
            sender: route.sender(),
        };
        (route, ctx)
    }

    fn fixture_channel_auth(label: &str) -> Vec<u8> {
        use crate::services::mirror::protocol::{proto_simple_event, ProtoSimpleEvent};
        MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 0, event: 23,
            value: Some(proto_simple_event::Value::VStr(serde_json::json!({"authKey":label,"aesKey":"test-media-value","aesIv":"test-iv-value"}).to_string())),
        }).encode()
    }

    fn fixture_display(session_id: u64, configuration: i32) -> Vec<u8> {
        use crate::services::mirror::protocol::ProtoScreenConfigurationChanged;
        MirrorCastMessage::ScreenConfigurationChanged(Box::new(ProtoScreenConfigurationChanged {
            session_id,
            screen_id: 0,
            configuration,
            port: 7236,
            ..Default::default()
        }))
        .encode()
    }

    #[test]
    fn relay_on_live_lease_uses_new_offer_once_and_preserves_main_screen() {
        use crate::services::mirror::protocol::*;
        use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey, SecretKey};
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: Arc::new(CastSession::new()),
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-multi", None).unwrap();
        let id = peer.short_id.to_string();
        let (route, ctx) = fixture_context(&routes, &peer);
        let offer = || {
            let key = SecretKey::generate_from_rng(&mut rand::rng())
                .public_key()
                .to_public_key_der()
                .unwrap();
            MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                session_id: 0,
                event: 23,
                value: Some(proto_simple_event::Value::VStr(
                    serde_json::json!({"keyBytes":key.as_bytes()}).to_string(),
                )),
            })
            .encode()
        };
        let first = offer();
        handler.on_message(&ctx, &first).unwrap();
        let submit = || {
            let mut deliveries = route.claim_pending();
            assert_eq!(deliveries.len(), 1);
            deliveries
                .pop()
                .unwrap()
                .submit_with(|_| anyhow::Ok(()))
                .unwrap();
        };
        submit();
        handler
            .on_message(&ctx, &fixture_display(101, screen_config::ON_CREATE))
            .unwrap();
        let main = service
            .screen_config(&id, 0)
            .unwrap()
            .miplay_auth_params
            .unwrap();
        let prepare = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 202,
            event: 16,
            value: Some(proto_simple_event::Value::VUint32(1)),
        })
        .encode();
        let replies = handler.on_message(&ctx, &prepare).unwrap();
        assert_eq!(replies.len(), 2);
        for reply in &replies {
            handler.on_send_result(&ctx, reply, true);
        }
        assert!(
            matches!(MirrorCastMessage::decode(&replies[0]).unwrap(),MirrorCastMessage::SimpleEvent(e) if e.event==27 && e.session_id==202)
        );
        assert!(
            matches!(MirrorCastMessage::decode(&replies[1]).unwrap(),MirrorCastMessage::ScreenAction(a) if a.open_mirror_screen_from==create_screen_reason::SEND_APP)
        );
        handler.on_message(&ctx, &first).unwrap();
        assert!(route.claim_pending().is_empty());
        handler.on_message(&ctx, &offer()).unwrap();
        let app = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 303,
                screen_id: 2,
                configuration: screen_config::ON_CREATE,
                on_create_from: create_screen_reason::SEND_APP,
                ..Default::default()
            },
        ))
        .encode();
        handler.on_message(&ctx, &app).unwrap();
        assert!(service
            .screen_config(&id, 2)
            .unwrap()
            .miplay_auth_params
            .is_none());
        submit();
        let cfg = service.screen_config(&id, 2).unwrap();
        assert_ne!(cfg.miplay_auth_params.as_ref().unwrap(), &main);
        assert_eq!(handler.on_message(&ctx, &prepare).unwrap().len(), 1);
        let key = MirrorScreenKey::new(&id, &cfg);
        service.retire_screen(&key, None);
        service.retire_screen(&key, None);
        let mut deliveries = route.claim_pending();
        assert_eq!(deliveries.len(), 1);
        deliveries.pop().unwrap().submit_with(|bytes|->anyhow::Result<()>{
            assert!(matches!(MirrorCastMessage::decode(bytes)?,MirrorCastMessage::ScreenAction(a) if a.action==screen_action::DESTROY_SCREEN && a.screen_id==2 && a.session_id==303));
            Ok(())
        }).unwrap();
        assert_eq!(
            service
                .screen_config(&id, 0)
                .unwrap()
                .miplay_auth_params
                .unwrap(),
            main
        );
        let retry = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 404,
            event: 16,
            value: Some(proto_simple_event::Value::VUint32(1)),
        })
        .encode();
        let replies = handler.on_message(&ctx, &retry).unwrap();
        handler.on_send_result(&ctx, &replies[0], false);
        assert!(!service.poll_relay(&id, ctx.sender.lease_id().key()));
    }

    #[test]
    fn public_offer_needs_authenticated_lease_and_submitted_reply_before_display() {
        use crate::services::mirror::protocol::{
            proto_simple_event, screen_config, ProtoSimpleEvent,
        };
        use p256::{
            elliptic_curve::Generate,
            pkcs8::{DecodePublicKey, EncodePublicKey},
            SecretKey,
        };

        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: Arc::new(CastSession::new()),
            service: service.clone(),
        };
        let phone_secret = SecretKey::generate_from_rng(&mut rand::rng());
        let offer = phone_secret.public_key().to_public_key_der().unwrap();
        let octets: Vec<_> = offer.as_bytes().iter().map(|&byte| byte as i8).collect();
        let event = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 0,
            event: 23,
            value: Some(proto_simple_event::Value::VStr(
                serde_json::json!({"keyBytes": octets}).to_string(),
            )),
        })
        .encode();
        let display = fixture_display(101, screen_config::ON_CREATE);
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "example-cert-exchange", None)
                .unwrap();
        let id = peer.short_id.to_string();

        assert!(service
            .handle_channel_payload(&id, &event)
            .unwrap()
            .is_empty());
        service.handle_channel_payload(&id, &display).unwrap();
        assert!(service
            .screen_config(&id, 0)
            .unwrap()
            .miplay_auth_params
            .is_none());

        let (route, mut ctx) = fixture_context(&routes, &peer);
        ctx.direction = ChannelDirection::Outbound;
        assert!(handler.on_message(&ctx, &event).unwrap().is_empty());
        assert!(handler.on_message(&ctx, &event).unwrap().is_empty());
        handler.on_message(&ctx, &display).unwrap();
        let initial = service.screen_config(&id, 0).unwrap();
        assert!(service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .is_none());

        let mut deliveries = route.claim_pending();
        assert_eq!(deliveries.len(), 1);
        assert!(service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .is_none());
        let mut phone_shared_check = None;
        deliveries
            .pop()
            .unwrap()
            .submit_with(|packet| -> anyhow::Result<()> {
                let MirrorCastMessage::SimpleEvent(reply) = MirrorCastMessage::decode(packet)?
                else {
                    panic!("期望公钥应答")
                };
                assert_eq!(reply.event, 23);
                assert_eq!(reply.session_id, 0);
                let Some(proto_simple_event::Value::VStr(json)) = reply.value else {
                    panic!("期望公开编码")
                };
                let value: serde_json::Value = serde_json::from_str(&json)?;
                let local_der: Vec<_> = value["keyBytes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|byte| byte.as_i64().unwrap() as u8)
                    .collect();
                let desktop_pub = p256::PublicKey::from_public_key_der(&local_der)?;
                assert_ne!(desktop_pub, phone_secret.public_key());
                let shared = p256::ecdh::diffie_hellman(
                    phone_secret.to_nonzero_scalar(),
                    desktop_pub.as_affine(),
                );
                assert!(service
                    .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
                    .is_none());
                phone_shared_check = Some(shared.raw_secret_bytes().to_vec());
                Ok(())
            })
            .unwrap();
        let ready = service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .unwrap();
        let auth = ready.miplay_auth_params.unwrap();
        let shared = phone_shared_check.unwrap();
        assert_eq!(auth.auth_key, shared[..16]);
        assert_eq!(auth.aes_iv, shared[16..]);
        handler
            .on_message(&ctx, &fixture_display(101, screen_config::ON_HIDE))
            .unwrap();
        handler.on_message(&ctx, &event).unwrap();
        assert!(route.claim_pending().is_empty());
        handler
            .on_message(&ctx, &fixture_display(102, screen_config::ON_CREATE))
            .unwrap();
        assert!(service
            .screen_config(&id, 0)
            .unwrap()
            .miplay_auth_params
            .is_none());
    }

    #[test]
    fn authenticated_channel_auth_without_session_binds_one_display_in_both_arrival_orders() {
        use crate::services::mirror::protocol::screen_config;
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: Arc::new(CastSession::new()),
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "example-cert-display-a", None)
                .unwrap();
        let id = peer.short_id.to_string();
        let (route, ctx) = fixture_context(&routes, &peer);
        handler
            .on_message(&ctx, &fixture_channel_auth("test-first"))
            .unwrap();
        handler
            .on_message(&ctx, &fixture_display(101, screen_config::ON_CREATE))
            .unwrap();
        let initial = service.screen_config(&id, 0).unwrap();
        assert_eq!(initial.signaling_lease, Some(ctx.sender.lease_id().key()));
        let ready = service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .unwrap();
        assert_eq!(ready.miplay_auth_params.unwrap().auth_key, b"test-first");
        handler
            .on_message(&ctx, &fixture_display(101, screen_config::ON_HIDE))
            .unwrap();
        handler
            .on_message(&ctx, &fixture_channel_auth("test-first"))
            .unwrap();
        handler
            .on_message(&ctx, &fixture_display(102, screen_config::ON_CREATE))
            .unwrap();
        assert!(service
            .screen_config(&id, 0)
            .unwrap()
            .miplay_auth_params
            .is_none());
        drop(route);
        handler.on_close(&ctx, CloseReason::LocalClosed);
        let (_next, next) = fixture_context(&routes, &peer);
        handler
            .on_message(&next, &fixture_display(103, screen_config::ON_CREATE))
            .unwrap();
        let initial = service.screen_config(&id, 0).unwrap();
        assert!(initial.miplay_auth_params.is_none());
        handler
            .on_message(&next, &fixture_channel_auth("test-next"))
            .unwrap();
        let ready = service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .unwrap();
        assert_eq!(ready.miplay_auth_params.unwrap().auth_key, b"test-next");
    }

    #[test]
    fn unassigned_auth_is_not_shared_across_leases_or_guessed_when_ambiguous() {
        use crate::services::mirror::protocol::screen_config;
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: Arc::new(CastSession::new()),
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "example-cert-display-b", None)
                .unwrap();
        let id = peer.short_id.to_string();
        let (_old, old) = fixture_context(&routes, &peer);
        handler
            .on_message(&old, &fixture_channel_auth("test-obsolete"))
            .unwrap();
        let (_new, new) = fixture_context(&routes, &peer);
        handler
            .on_message(&new, &fixture_display(101, screen_config::ON_CREATE))
            .unwrap();
        handler
            .on_message(&old, &fixture_channel_auth("test-obsolete"))
            .unwrap();
        handler.on_close(&old, CloseReason::Replaced);
        let initial = service.screen_config(&id, 0).unwrap();
        assert_eq!(initial.signaling_lease, Some(new.sender.lease_id().key()));
        assert!(service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .is_none());
        handler
            .on_message(&new, &fixture_channel_auth("test-current"))
            .unwrap();
        assert!(service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .is_some());
        let (_last, last) = fixture_context(&routes, &peer);
        handler
            .on_message(&last, &fixture_channel_auth("test-alpha"))
            .unwrap();
        handler
            .on_message(&last, &fixture_channel_auth("test-beta"))
            .unwrap();
        handler
            .on_message(&last, &fixture_display(101, screen_config::ON_CREATE))
            .unwrap();
        handler
            .on_message(&last, &fixture_channel_auth("test-gamma"))
            .unwrap();
        let current = service.screen_config(&id, 0).unwrap();
        assert!(current.miplay_auth_params.is_none());
        assert!(service
            .wait_authenticated_display(&id, &initial, Duration::ZERO, || false)
            .is_none());
        assert!(service
            .wait_authenticated_display(&id, &current, Duration::ZERO, || false)
            .is_none());
    }

    #[test]
    fn inbound_cast_channel_handles_phone_prepare_without_opening_main_display() {
        use crate::services::mirror::protocol::*;
        let cast = Arc::new(CastSession::new());
        let handler = NativeMirrorChannel {
            cast: cast.clone(),
            service: Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑")),
        };
        let routes = PluginRoutes::default();
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-phone", None).unwrap();
        let (route, mut ctx) = fixture_context(&routes, &peer);
        ctx.direction = ChannelDirection::Inbound;
        let id = peer.short_id.to_string();
        let old = cast.begin_operation(&[&id], &interconnect_core::driver_api::StopToken::default());
        cast.stop_device(&id);
        assert!(route.mark_established());
        let mut poll = handler.worker_poll(&ctx).unwrap();
        assert!(poll().unwrap().is_empty());
        assert!(poll().unwrap().is_empty());
        assert!(route.take_pending().is_empty());
        assert!(old.is_stopped());
        assert!(cast.operation_for(&id).is_none());
        let request = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 42, event: 16, value: Some(proto_simple_event::Value::VUint32(1)),
        }).encode();
        let replies = handler.on_message(&ctx, &request).unwrap();
        assert!(matches!(MirrorCastMessage::decode(&replies[0]).unwrap(),
            MirrorCastMessage::SimpleEvent(e) if e.event == 27 && e.session_id == 42));
        assert!(matches!(MirrorCastMessage::decode(replies.last().unwrap()).unwrap(),
            MirrorCastMessage::ScreenAction(a) if a.action == screen_action::OPEN_MIRROR_SCREEN
                && a.open_mirror_screen_from == create_screen_reason::SEND_APP));
        assert!(ctx.sender.is_open());
    }

    #[test]
    fn outbound_app_window_keeps_channel_open_until_last_screen_closes() {
        use crate::services::mirror::protocol::*;

        let cast = Arc::new(CastSession::new());
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: cast.clone(),
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"),
            "fixture-phone",
            Some("192.0.2.30:52117".parse().unwrap()),
        )
        .unwrap();
        let id = peer.short_id.to_string();
        let (route, mut ctx) = fixture_context(&routes, &peer);
        ctx.direction = ChannelDirection::Outbound;
        assert!(route.mark_established());

        let stop = interconnect_core::driver_api::StopToken::default();
        let (_parent_op, _) = cast.ensure_operation(&[&id, "192.0.2.30"], &stop);
        let mut poll = handler.worker_poll(&ctx).unwrap();
        assert!(poll().unwrap().is_empty());

        // 手机返回应用子屏 ON_CREATE 并进入播放态。
        handler
            .on_message(
                &ctx,
                &MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 1,
                        session_id: 201,
                        port: 7237,
                        width: 1220,
                        height: 2656,
                        configuration: screen_config::ON_CREATE,
                        ..Default::default()
                    },
                ))
                .encode(),
            )
            .unwrap();
        let key = MirrorScreenKey::new(&id, &service.screen_config(&id, 1).unwrap());
        let _ticket = cast.fixture_screen(key, 7237);
        assert!(poll().unwrap().is_empty());
        assert!(ctx.sender.is_open(), "应用子屏活跃期间不得关闭 cast 通道");

        // 关闭最后一个应用窗口后，worker 应先排空关闭指令再在下一轮撤销租约。
        let screen_session_id = cast.screen_sessions()[0].0;
        assert_eq!(
            cast.close_session(screen_session_id, &service).as_deref(),
            Some(id.as_str())
        );
        let _ = poll().unwrap();
        assert!(ctx.sender.is_open());
        let _ = poll().unwrap();
        assert!(!ctx.sender.is_open(), "最后一个应用窗口关闭后应主动释放 cast 通道");
    }

    #[test]
    fn outbound_mirror_poll_queues_trust_after_open_and_drains_control_commands() {
        let cast = Arc::new(CastSession::new());
        let service = Arc::new(MirrorCastChannelService::new("FIXTUREPC", "Fixture PC"));
        let handler = NativeMirrorChannel {
            cast,
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-did", None).unwrap();
        let route = routes.register(&peer.short_id.to_string(), "com.xiaomi.mirror:cast");
        let sender = route.sender();
        // 模拟 `open_native_mirror_cast` 预先入队的 OpenMirrorScreen，与一个运行时反向控制命令。
        sender.send(b"fixture-open-screen".to_vec()).unwrap();
        let ctx = ChannelContext {
            peer: peer.clone(),
            service_name: "com.xiaomi.mirror:cast".into(),
            channel_id: 1,
            direction: ChannelDirection::Outbound,
            medium: MediumKind::Wlan,
            trust: AuthenticatedTrust::SameAccount,
            sender,
        };
        let mut poll = handler.worker_poll(&ctx).unwrap();

        // 首轮 `worker_poll` 在 OpenMirrorScreen 之后先登记 Handshake（含设备名），
        // 再入队 Trust 查询与 SYNC_SCREEN_INFO。
        assert!(poll().unwrap().is_empty());
        let pending = route.take_pending();
        assert_eq!(pending.len(), 4);
        assert_eq!(pending[0], b"fixture-open-screen");
        let handshake_frames = MirrorCastMessage::decode_all(&pending[1]).unwrap();
        match handshake_frames.as_slice() {
            [MirrorCastMessage::Handshake(hs)] => {
                assert_eq!(hs.device_id, "FIXTUREPC");
                assert_eq!(hs.device_name, "Fixture PC");
                assert_eq!(hs.market_name, "Fixture PC");
            }
            other => panic!("期望 Handshake 帧，实际收到: {other:?}"),
        }
        let trust_frames = MirrorCastMessage::decode_all(&pending[2]).unwrap();
        assert!(matches!(trust_frames.as_slice(), [MirrorCastMessage::Trust(_)]));
        let sync_frames = MirrorCastMessage::decode_all(&pending[3]).unwrap();
        assert!(matches!(
            sync_frames.as_slice(),
            [MirrorCastMessage::ScreenAction(action)]
                if action.action == crate::services::mirror::protocol::screen_action::SYNC_SCREEN_INFO
        ));

        // 活跃轮询直接排空定向投屏控制命令，不再等到通道关闭才发送。
        service.queue_message_for(
            &peer.short_id.to_string(),
            &MirrorCastMessage::Command(ProtoCommand {
                screen_id: 0,
                down: true,
                command_type: 4,
            }),
        );
        let active_outbound = poll().unwrap();
        assert_eq!(active_outbound.len(), 1);
        let cmds = MirrorCastMessage::decode_all(&active_outbound[0]).unwrap();
        assert!(matches!(cmds.as_slice(), [MirrorCastMessage::Command(_)]));
    }

    #[test]
    fn stopped_inbound_worker_cannot_revive_but_new_authenticated_lease_can() {
        let cast = Arc::new(CastSession::new());
        let service = Arc::new(MirrorCastChannelService::new("FIXTUREPC", "Fixture PC"));
        let handler = NativeMirrorChannel {
            cast: cast.clone(),
            service,
        };
        let routes = PluginRoutes::default();
        let peer = PeerIdentity::from_authenticated(
            Some("F1F2F3F4"),
            "fixture-did",
            Some("192.0.2.10:52117".parse().unwrap()),
        )
        .unwrap();
        let route = routes.register(&peer.short_id.to_string(), "com.xiaomi.mirror:cast");
        assert!(route.mark_established());
        let sender = route.sender();
        let ctx = ChannelContext {
            peer,
            service_name: "com.xiaomi.mirror:cast".into(),
            channel_id: 2,
            direction: ChannelDirection::Inbound,
            medium: MediumKind::Wlan,
            trust: AuthenticatedTrust::SameAccount,
            sender: sender.clone(),
        };
        let old_operation = cast.begin_operation(
            &[&ctx.peer.short_id.to_string(), "192.0.2.10"],
            &interconnect_core::driver_api::StopToken::default(),
        );
        let mut old_poll = handler.worker_poll(&ctx).unwrap();
        old_poll().unwrap();
        cast.stop_device("192.0.2.10");
        for _ in 0..3 {
            old_poll().unwrap();
        }
        assert!(!sender.is_open(), "旧通道不能复活已停止的操作");
        assert!(old_operation.is_stopped());
        drop(old_poll);
        let route = routes.register(&ctx.peer.short_id.to_string(), "com.xiaomi.mirror:cast");
        assert!(route.mark_established());
        let sender = route.sender();
        let ctx = ChannelContext {
            sender: sender.clone(),
            ..ctx
        };
        let mut poll = handler.worker_poll(&ctx).unwrap();
        let operation = cast
            .admit_display(&ctx.peer.short_id.to_string(), "192.0.2.10")
            .unwrap();
        assert!(!Arc::ptr_eq(&old_operation, &operation));

        assert!(poll().unwrap().is_empty());
        assert!(poll().unwrap().is_empty());
        assert!(poll().unwrap().is_empty());
        assert!(
            sender.is_open(),
            "入站投屏通道不得因历史全局或同 IP 停止标记首轮自关"
        );

        // 新一轮运行期间用户从原生窗口按 IP 停止投屏，应进入关闭并撤销租约。
        cast.stop_device("192.0.2.10");
        let _ = poll().unwrap();
        assert!(sender.is_open());
        let _ = poll().unwrap();
        assert!(!sender.is_open());
        assert!(operation.is_stopped());
    }

    #[test]
    fn clear_stale_session_preserves_live_lease_auth_and_clears_closed_lease() {
        use crate::services::mirror::protocol::*;
        use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey, SecretKey};
        use prost::Message as _;
        use std::collections::HashMap;

        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: Arc::new(CastSession::new()),
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F2F3F4F5"), "fixture-live", None).unwrap();
        let id = peer.short_id.to_string();
        let ip = "192.0.2.55";
        service.set_peer_ip(&id, ip.to_string());
        let (route, ctx) = fixture_context(&routes, &peer);

        // 1. 存活租约上先后收到 CAPABILITIES 与 event=23 (session_id=0) P-256 公钥并提交应答。
        let capabilities = MirrorCastMessage::Raw {
            msg_type: msg_type::CAPABILITIES,
            payload: ProtoHandshake {
                capabilities: HashMap::from([("example.fixture".into(), "app_drag_drop;".into())]),
                ..Default::default()
            }
            .encode_to_vec(),
        }
        .encode();
        handler.on_message(&ctx, &capabilities).unwrap();

        let peer_pub = SecretKey::generate_from_rng(&mut rand::rng())
            .public_key()
            .to_public_key_der()
            .unwrap();
        let auth_offer = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 0,
            event: 23,
            value: Some(proto_simple_event::Value::VStr(
                serde_json::json!({"keyBytes": peer_pub.as_bytes()}).to_string(),
            )),
        })
        .encode();
        handler.on_message(&ctx, &auth_offer).unwrap();
        let mut deliveries = route.claim_pending();
        assert_eq!(deliveries.len(), 1);
        deliveries
            .pop()
            .unwrap()
            .submit_with(|_| anyhow::Ok(()))
            .unwrap();

        // 2. 用户点击投屏触发 clear_stale_session_for（按设备 ID 与 IP 别名均不得清空存活租约）。
        service.clear_stale_session_for(&id);
        service.clear_stale_session_for(ip);
        assert!(service.has_session_for(&id));
        assert!(service.has_live_signaling_lease_for(&id));

        // 3. 同一存活租约随后收到 ON_CREATE (screen_id=0, session_id=12345, rtsp_port=7236)。
        handler
            .on_message(&ctx, &fixture_display(12345, screen_config::ON_CREATE))
            .unwrap();
        let cfg = service
            .screen_config(&id, 0)
            .expect("存活待机租约上的屏幕配置应立即可见");
        assert_eq!(cfg.session_id, 12345);
        assert_eq!(cfg.rtsp_port, 7236);
        let auth_from_cfg = cfg
            .miplay_auth_params
            .as_ref()
            .expect("ON_CREATE 应立即命中已保留的待机 P-256 鉴权材料");
        assert!(!auth_from_cfg.auth_key.is_empty());
        assert!(!auth_from_cfg.aes_key.is_empty());

        let waited = service
            .wait_authenticated_display(&id, &cfg, Duration::ZERO, || false)
            .expect("wait_authenticated_display 应在 Duration::ZERO 立即返回有效 MiPlayCallKey");
        let auth_waited = waited.miplay_auth_params.expect("应携带有效 MiPlayCallKey");
        assert_eq!(auth_waited.auth_key, auth_from_cfg.auth_key);
        assert_eq!(auth_waited.aes_key, auth_from_cfg.aes_key);

        // 4. 关闭租约（或仅复位为无租约条目）后，has_live_signaling_lease_for 必须为 false，
        // 且 clear_stale_session_for 应正确清理过期会话条目。
        service.close_signaling_lease(&id, ctx.sender.lease_id().key());
        assert!(!service.has_live_signaling_lease_for(&id));
        ctx.sender.close();
        service.clear_stale_session_for(&id);
        assert!(!service.has_session_for(&id));
        assert!(!service.has_live_signaling_lease_for(&id));
        assert!(service.screen_config(&id, 0).is_none());
    }

    #[test]
    fn unlock_payload_reuses_active_signaling_lease_without_opening_route() {
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F5F6F7F8"), "fixture-unlock-route", None).unwrap();
        let id = peer.short_id.to_string();
        let (route, ctx) = fixture_context(&routes, &peer);

        assert!(service
            .send_on_active_signaling(&id, vec![1, 2, 3])
            .is_none());
        assert!(service.bind_signaling_lease(&id, &ctx.sender));

        let receipt = service
            .send_on_active_signaling(&id, vec![4, 5, 6])
            .expect("存活信令租约应可复用")
            .expect("载荷应进入当前租约邮箱");
        assert_eq!(route.take_pending(), vec![vec![4, 5, 6]]);
        assert!(receipt.snapshot().state.is_terminal());
        assert!(ctx.sender.is_open());

        ctx.sender.close();
        assert!(service
            .send_on_active_signaling(&id, vec![7])
            .is_none());
    }

    #[test]
    fn stopped_cast_keeps_signaling_worker_alive_for_pending_unlock() {
        let cast = Arc::new(CastSession::new());
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let handler = NativeMirrorChannel {
            cast: cast.clone(),
            service: service.clone(),
        };
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F9FAFBFC"), "fixture-unlock-stop", None).unwrap();
        let id = peer.short_id.to_string();
        let (_route, ctx) = fixture_context(&routes, &peer);
        assert!(service.begin_unlock_request(&id, 42));

        let operation = cast.begin_operation(&[&id], &interconnect_core::driver_api::StopToken::default());
        cast.stop_device(&id);
        assert!(operation.is_stopped());
        assert!(ctx.sender.is_open());

        let mut poll = handler.worker_poll(&ctx).expect("应创建信令工作者");
        assert!(poll().unwrap().is_empty());
        assert!(poll().unwrap().is_empty());
        assert!(ctx.sender.is_open());
    }
}
