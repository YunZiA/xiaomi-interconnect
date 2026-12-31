//! 投屏显示配置与同次信令鉴权参数的到达时序协调。

use super::CastSession;
use crate::services::mirror::protocol::{MirrorCastChannelService, MirrorScreenDisplayConfig};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

const AUTH_SIGNAL_TIMEOUT: Duration = Duration::from_secs(12);
const PC_ENDPOINT_AUTH_GRACE: Duration = Duration::from_millis(500);
struct PendingDisplay(Arc<AtomicUsize>);

impl Drop for PendingDisplay {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 协调投屏显示就绪后的鉴权参数解析：
/// - 优先等待独立 `event = 23` 鉴权信令就绪；
/// - 仅在电脑身份主屏或已关联本租约已提交应用请求的子屏（`allows_pc_endpoint_rtsp_auth`）
///   超过短宽限期仍无独立密钥、且确认不存在待提交/歧义密钥协商时，才放行进入 RTSP 端点鉴权握手；
/// - MacBook、未经请求的陌生子窗口及存在待提交/歧义协商的场景始终死守完整 `wait_authenticated_display` 门禁。
fn resolve_ready_display_config(
    service: &MirrorCastChannelService,
    peer: &str,
    initial: &MirrorScreenDisplayConfig,
    pc_grace: Duration,
    total_timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Option<MirrorScreenDisplayConfig> {
    if service.allows_pc_endpoint_rtsp_auth(initial) {
        let first_wait = pc_grace.min(total_timeout);
        if let Some(cfg) = service.wait_authenticated_display(peer, initial, first_wait, &cancelled)
        {
            return Some(cfg);
        }
        if cancelled() {
            return None;
        }
        if let Some(cfg) = service.pc_endpoint_auth_display(peer, initial) {
            return Some(cfg);
        }
        service.wait_authenticated_display(
            peer,
            initial,
            total_timeout.saturating_sub(first_wait),
            &cancelled,
        )
    } else {
        service.wait_authenticated_display(peer, initial, total_timeout, cancelled)
    }
}

pub(crate) fn register_screen_ready(
    service: &Arc<MirrorCastChannelService>,
    cast: Arc<CastSession>,
) {
    let weak_service = Arc::downgrade(service);
    let pending = Arc::new(AtomicUsize::new(0));
    service.set_screen_ready_callback(Arc::new(move |peer, cfg, peer_ip| {
        let Some(service) = weak_service.upgrade() else {
            return Ok(());
        };
        let ip = peer_ip.unwrap_or(peer).to_string();
        let screen = crate::services::mirror::protocol::MirrorScreenKey::new(peer, cfg);
        let Some(operation) = cast.admit_screen(screen.clone(), &ip, cfg.rtsp_port) else {
            return Ok(());
        };
        let request = PendingDisplay(pending.clone());
        if pending.fetch_add(1, Ordering::Relaxed) >= 32 {
            cast.fail_screen(&screen, &operation, &service);
            tracing::warn!(screen_id = cfg.screen_id, "等待鉴权的屏幕过多");
            return Ok(());
        }
        let cleanup = (
            cast.clone(),
            screen.clone(),
            operation.clone(),
            service.clone(),
        );
        let peer = peer.to_string();
        let initial = cfg.clone();
        let cast = cast.clone();
        // 信令工作者须继续接收 mirrorCallKey，不能在回调中阻塞等待它。
        std::thread::Builder::new()
            .name("xiaomi-mirror-display-ready".into())
            .spawn(move || {
                let _request = request;
                let Some(cfg) = resolve_ready_display_config(
                    &service,
                    &peer,
                    &initial,
                    PC_ENDPOINT_AUTH_GRACE,
                    AUTH_SIGNAL_TIMEOUT,
                    || operation.is_stopped(),
                ) else {
                    if !operation.is_stopped() {
                        cast.fail_screen(&screen, &operation, &service);
                        tracing::warn!(
                            screen_id = initial.screen_id,
                            session_id = initial.session_id,
                            "投屏鉴权信令未就绪，取消本次显示启动"
                        );
                    }
                    return;
                };
                if operation.is_stopped() || cfg.rtsp_port != initial.rtsp_port {
                    return;
                }
                if cfg.miplay_auth_params.is_none() {
                    tracing::info!(
                        screen_id = cfg.screen_id,
                        session_id = cfg.session_id,
                        "未收到独立投屏密钥信令，按电脑身份 RTSP 端点鉴权启动媒体握手"
                    );
                }
                // 尺寸与密钥都随本次操作传递，同端点的其他屏幕不参与选择。
                let endpoint = format!("{ip}:{}", cfg.rtsp_port);
                if let Ok(book) = cast.operations.lock() {
                    if let Some(record) = book.by_token(&operation) {
                        record.aspect_ratio.with(|slot| *slot = Some(cfg.aspect_ratio()));
                        if screen.screen_id == 0 {
                            record.audio_enabled.store(service.is_audio_to_sink_for(&peer), Ordering::Release);
                        }
                    }
                }
                if let Err(error) = cast.start_cast_for_operation_with_auth(
                    Some(&peer),
                    &endpoint,
                    &operation,
                    Some(cfg.miplay_auth_params.clone()),
                ) {
                    cast.fail_screen(&screen, &operation, &service);
                    tracing::warn!(%error, "投屏显示接收器启动失败");
                }
            })
            .inspect_err(|_| {
                let (cast, screen, token, service) = cleanup;
                cast.fail_screen(&screen, &token, &service);
            })?;
        Ok(())
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::protocol::{
        proto_simple_event, screen_config, MirrorCastMessage, ProtoScreenConfigurationChanged,
        ProtoSimpleEvent,
    };

    fn display_event(session_id: u64, configuration: i32) -> MirrorCastMessage {
        MirrorCastMessage::ScreenConfigurationChanged(Box::new(ProtoScreenConfigurationChanged {
            session_id,
            screen_id: 0,
            configuration,
            port: 7236,
            ..Default::default()
        }))
    }

    #[test]
    fn display_uses_late_auth_and_discards_closed_or_replaced_sessions() {
        let service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let peer = "FIXTURE_PHONE";
        service
            .handle_message(peer, display_event(1, screen_config::ON_CREATE))
            .unwrap();
        let initial = service.screen_config(peer, 0).unwrap();
        assert!(initial.miplay_auth_params.is_none());
        service
            .handle_message(
                peer,
                MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                    session_id: 1,
                    event: 23,
                    value: Some(proto_simple_event::Value::VStr(
                        r#"{"aesKey":"fixture-key","aesIv":"fixture-iv","authKey":"fixture-auth"}"#
                            .into(),
                    )),
                }),
            )
            .unwrap();
        let ready = resolve_ready_display_config(
            &service,
            peer,
            &initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .unwrap();
        assert_eq!(ready.miplay_auth_params.unwrap().auth_key, b"fixture-auth");
        service
            .handle_message(peer, display_event(1, screen_config::ON_HIDE))
            .unwrap();
        assert!(resolve_ready_display_config(
            &service,
            peer,
            &initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());
        service
            .handle_message(peer, display_event(2, screen_config::ON_CREATE))
            .unwrap();
        assert!(resolve_ready_display_config(
            &service,
            peer,
            &initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());
        assert!(service
            .screen_config(peer, 0)
            .unwrap()
            .miplay_auth_params
            .is_none());
    }

    #[test]
    fn interleaved_screen_sessions_never_reuse_other_session_credentials_or_hide_new_screen() {
        let service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let peer = "FIXTURE_PHONE";
        let call_key = |session_id, key: &str| {
            MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id,
            event: 23,
            value: Some(proto_simple_event::Value::VStr(serde_json::json!({"authKey":key,"aesKey":"fixture-media","aesIv":"fixture-iv"}).to_string())),
        })
        };
        service
            .handle_message(peer, call_key(11, "fixture-new"))
            .unwrap();
        service
            .handle_message(peer, display_event(10, screen_config::ON_CREATE))
            .unwrap();
        assert!(service
            .screen_config(peer, 0)
            .unwrap()
            .miplay_auth_params
            .is_none());
        service
            .handle_message(peer, display_event(11, screen_config::ON_CREATE))
            .unwrap();
        let cfg = service.screen_config(peer, 0).unwrap();
        assert_eq!(cfg.miplay_auth_params.unwrap().auth_key, b"fixture-new");
        service
            .handle_message(peer, call_key(10, "fixture-old"))
            .unwrap();
        service
            .handle_message(peer, display_event(10, screen_config::ON_HIDE))
            .unwrap();
        service
            .handle_message(peer, display_event(10, screen_config::ON_CREATE))
            .unwrap();
        let cfg = service.screen_config(peer, 0).unwrap();
        assert_eq!(cfg.session_id, 11);
        assert_eq!(cfg.miplay_auth_params.unwrap().auth_key, b"fixture-new");
        service
            .handle_message(peer, display_event(11, screen_config::ON_HIDE))
            .unwrap();
        assert!(service.screen_config(peer, 0).is_none());
        service
            .handle_message(peer, display_event(12, screen_config::ON_CREATE))
            .unwrap();
        assert!(service
            .screen_config(peer, 0)
            .unwrap()
            .miplay_auth_params
            .is_none());
    }

    #[test]
    fn xiaomi_pc_main_display_proceeds_to_rtsp_endpoint_auth_when_only_call_endpoint_is_sent() {
        use crate::services::mirror::rtsp_sink::{
            RtpTransportMode, RtspStreamDeframer, RtspStreamFrame, WfdRtspSession,
        };
        use interconnect_core::sdk::{
            protocol::{peer::PeerIdentity, session_registry::PluginRoutes},
            AuthenticatedTrust, ChannelContext, ChannelDirection, MediumKind,
        };
        use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey, SecretKey};

        let service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-phone-pc", None).unwrap();
        let peer_id = peer.short_id.to_string();
        let route = routes.register(&peer_id, "com.xiaomi.mirror:cast");
        let ctx = ChannelContext {
            peer,
            service_name: "com.xiaomi.mirror:cast".into(),
            channel_id: 1,
            medium: MediumKind::Wlan,
            direction: ChannelDirection::Inbound,
            trust: AuthenticatedTrust::SameAccount,
            sender: route.sender(),
        };

        // 仅下发 MirrorCallService 通话端点 event=23（携带 p2pIp + port + 91B P-256 DER），
        // 电脑端过滤该通话端点后不应回发公钥应答。
        let phone_der = SecretKey::generate_from_rng(&mut rand::rng())
            .public_key()
            .to_public_key_der()
            .unwrap();
        let call_endpoint_event = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 0,
            event: 23,
            value: Some(proto_simple_event::Value::VStr(
                serde_json::json!({
                    "p2pIp": "192.0.2.10",
                    "port": 12345,
                    "keyBytes": phone_der.as_bytes(),
                })
                .to_string(),
            )),
        })
        .encode();
        service.handle_cast_rpc(&ctx, &call_endpoint_event).unwrap();
        assert!(route.claim_pending().is_empty());

        service
            .handle_cast_rpc(&ctx, &display_event(101, screen_config::ON_CREATE).encode())
            .unwrap();
        let initial = service.screen_config(&peer_id, 0).unwrap();
        assert!(initial.miplay_auth_params.is_none());

        let ready = resolve_ready_display_config(
            &service,
            &peer_id,
            &initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .expect("电脑整屏投屏应进入 RTSP 端点鉴权握手");
        assert!(ready.miplay_auth_params.is_none());

        // 结合 WfdRtspSession 验证手机 M1 OPTIONS 声明 authKeyType=1 时可独立完成端点 HMAC 鉴权。
        let mut rtsp = WfdRtspSession::new("192.0.2.10", RtpTransportMode::TcpInterleaved);
        rtsp.set_socket_endpoints("192.0.2.20", 54321, ready.rtsp_port);
        rtsp.set_auth_params(ready.miplay_auth_params);
        let mut deframer = RtspStreamDeframer::new();
        deframer.push_bytes(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nauthMsg:fixture-challenge\r\nauthKeyType:1\r\nauthAlgorithmTypes:4\r\n\r\n",
        );
        let Some(RtspStreamFrame::Message(options)) = deframer.next_frame().unwrap() else {
            panic!("缺少 RTSP M1 OPTIONS");
        };
        let replies = rtsp.handle_message(&options).unwrap();
        assert!(!replies.is_empty());
        deframer.push_bytes(&replies[0]);
        let Some(RtspStreamFrame::Message(ack)) = deframer.next_frame().unwrap() else {
            panic!("缺少 RTSP M1 应答");
        };
        assert_eq!(ack.header("authKeyType"), Some("1"));
        assert!(ack
            .header("authMsgAck")
            .is_some_and(|value| !value.is_empty()));
    }

    #[test]
    fn pc_endpoint_auth_never_bypasses_macbook_subwindow_ambiguous_or_unsubmitted_p256() {
        use interconnect_core::sdk::{
            protocol::{peer::PeerIdentity, session_registry::PluginRoutes},
            AuthenticatedTrust, ChannelContext, ChannelDirection, MediumKind,
        };
        use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey, SecretKey};

        let make_ctx = |routes: &PluginRoutes, peer: &PeerIdentity| {
            let route = routes.register(&peer.short_id.to_string(), "com.xiaomi.mirror:cast");
            let ctx = ChannelContext {
                peer: peer.clone(),
                service_name: "com.xiaomi.mirror:cast".into(),
                channel_id: 1,
                medium: MediumKind::Wlan,
                direction: ChannelDirection::Inbound,
                trust: AuthenticatedTrust::SameAccount,
                sender: route.sender(),
            };
            (route, ctx)
        };
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-phone-gate", None).unwrap();
        let peer_id = peer.short_id.to_string();

        // 1. MacBook 身份即使收到 port=0 的主屏 ON_CREATE 也绝不能走电脑端点鉴权回落。
        let mac_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        mac_service.replace_local_identity(
            "FIXTURE_MAC",
            crate::host::device_profile::DeviceMode::MacBook,
        );
        let routes = PluginRoutes::default();
        let (_mac_route, mac_ctx) = make_ctx(&routes, &peer);
        let mac_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 11,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                port: 0,
                ..Default::default()
            },
        ))
        .encode();
        mac_service.handle_cast_rpc(&mac_ctx, &mac_create).unwrap();
        let mac_initial = mac_service.screen_config(&peer_id, 0).unwrap();
        assert!(resolve_ready_display_config(
            &mac_service,
            &peer_id,
            &mac_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());

        // 2. XiaomiPc 下未经请求的陌生 screen_id = 1 子窗口不得绕过独立鉴权门禁；
        //    但已在本存活认证租约上提交 RequestAppScreen 的合法应用副屏可进入 RTSP 端点鉴权，
        //    而 MacBook 身份即使提交了 RequestAppScreen 仍必须死守独立密钥门禁。
        let sub_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let routes = PluginRoutes::default();
        let (_sub_route, sub_ctx) = make_ctx(&routes, &peer);
        let sub_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 22,
                screen_id: 1,
                configuration: screen_config::ON_CREATE,
                port: 7237,
                ..Default::default()
            },
        ))
        .encode();
        sub_service.handle_cast_rpc(&sub_ctx, &sub_create).unwrap();
        let sub_initial = sub_service.screen_config(&peer_id, 1).unwrap();
        assert!(!sub_initial.authorized_app_relay);
        assert!(resolve_ready_display_config(
            &sub_service,
            &peer_id,
            &sub_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());

        #[derive(prost::Message)]
        struct FixtureCapabilities {
            #[prost(map = "string,string", tag = "1")]
            capabilities: std::collections::HashMap<String, String>,
            #[prost(bool, tag = "2")]
            is_handshake: bool,
        }
        let app_caps = MirrorCastMessage::Raw {
            msg_type: crate::services::mirror::protocol::msg_type::CAPABILITIES,
            payload: prost::Message::encode_to_vec(&FixtureCapabilities {
                capabilities: std::collections::HashMap::from([(
                    "example.fixture".into(),
                    "app_drag_drop;".into(),
                )]),
                is_handshake: false,
            }),
        }
        .encode();
        let app_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let routes = PluginRoutes::default();
        let (_app_route, app_ctx) = make_ctx(&routes, &peer);
        assert!(app_service.bind_signaling_lease(&peer_id, &app_ctx.sender));
        app_service.handle_cast_rpc(&app_ctx, &app_caps).unwrap();
        let open_app_req = app_service.encode_open_recent_app("com.example.fixture", true);
        app_service.signal_result(
            &peer_id,
            app_ctx.sender.lease_id().key(),
            &open_app_req,
            true,
        );
        let app_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 23,
                screen_id: 1,
                configuration: screen_config::ON_CREATE,
                port: 7237,
                app_id: "com.example.fixture".into(),
                ..Default::default()
            },
        ))
        .encode();
        app_service.handle_cast_rpc(&app_ctx, &app_create).unwrap();
        let app_initial = app_service.screen_config(&peer_id, 1).unwrap();
        assert!(app_initial.authorized_app_relay);
        let app_ready = resolve_ready_display_config(
            &app_service,
            &peer_id,
            &app_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .expect("电脑身份下已提交 RequestAppScreen 的应用副屏应允许进入 RTSP 端点鉴权");
        assert!(app_ready.miplay_auth_params.is_none());

        let mac_app_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        mac_app_service.replace_local_identity(
            "FIXTURE_MAC",
            crate::host::device_profile::DeviceMode::MacBook,
        );
        let routes = PluginRoutes::default();
        let (_mac_app_route, mac_app_ctx) = make_ctx(&routes, &peer);
        assert!(mac_app_service.bind_signaling_lease(&peer_id, &mac_app_ctx.sender));
        mac_app_service
            .handle_cast_rpc(&mac_app_ctx, &app_caps)
            .unwrap();
        mac_app_service.signal_result(
            &peer_id,
            mac_app_ctx.sender.lease_id().key(),
            &open_app_req,
            true,
        );
        mac_app_service.handle_cast_rpc(&mac_app_ctx, &app_create).unwrap();
        let mac_app_initial = mac_app_service.screen_config(&peer_id, 1).unwrap();
        assert!(resolve_ready_display_config(
            &mac_app_service,
            &peer_id,
            &mac_app_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());

        // 3. XiaomiPc 下无认证租约的 handle_message 不得放行。
        let unauth_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        unauth_service
            .handle_message(&peer_id, display_event(33, screen_config::ON_CREATE))
            .unwrap();
        let unauth_initial = unauth_service.screen_config(&peer_id, 0).unwrap();
        assert!(unauth_initial.signaling_lease.is_none());
        assert!(resolve_ready_display_config(
            &unauth_service,
            &peer_id,
            &unauth_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());

        // 4. XiaomiPc 下收到两份冲突无会话密钥（Ambiguous）不得放行。
        let ambig_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let routes = PluginRoutes::default();
        let (_ambig_route, ambig_ctx) = make_ctx(&routes, &peer);
        for key in ["fixture-alpha", "fixture-beta"] {
            let auth_ev = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                session_id: 0,
                event: 23,
                value: Some(proto_simple_event::Value::VStr(
                    serde_json::json!({
                        "authKey": key,
                        "aesKey": "fixture-media-key",
                        "aesIv": "fixture-media-iv",
                    })
                    .to_string(),
                )),
            })
            .encode();
            ambig_service.handle_cast_rpc(&ambig_ctx, &auth_ev).unwrap();
        }
        ambig_service
            .handle_cast_rpc(&ambig_ctx, &display_event(44, screen_config::ON_CREATE).encode())
            .unwrap();
        let ambig_initial = ambig_service.screen_config(&peer_id, 0).unwrap();
        assert!(resolve_ready_display_config(
            &ambig_service,
            &peer_id,
            &ambig_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());

        // 5. XiaomiPc 下已收到 P-256 公钥要约但 DeliveryReceipt 尚未 Submitted 时不得绕过；
        //    一旦 submit_with 提交成功则立即返回携带 ECDH MiPlayCallKey 的配置。
        let p256_service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let routes = PluginRoutes::default();
        let (p256_route, p256_ctx) = make_ctx(&routes, &peer);
        let offer_der = SecretKey::generate_from_rng(&mut rand::rng())
            .public_key()
            .to_public_key_der()
            .unwrap();
        let offer_ev = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 0,
            event: 23,
            value: Some(proto_simple_event::Value::VStr(
                serde_json::json!({ "keyBytes": offer_der.as_bytes() }).to_string(),
            )),
        })
        .encode();
        p256_service.handle_cast_rpc(&p256_ctx, &offer_ev).unwrap();
        p256_service
            .handle_cast_rpc(&p256_ctx, &display_event(55, screen_config::ON_CREATE).encode())
            .unwrap();
        let p256_initial = p256_service.screen_config(&peer_id, 0).unwrap();
        assert!(resolve_ready_display_config(
            &p256_service,
            &peer_id,
            &p256_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .is_none());

        let mut deliveries = p256_route.claim_pending();
        assert_eq!(deliveries.len(), 1);
        deliveries
            .pop()
            .unwrap()
            .submit_with(|_| anyhow::Ok(()))
            .unwrap();
        let ready = resolve_ready_display_config(
            &p256_service,
            &peer_id,
            &p256_initial,
            Duration::ZERO,
            Duration::ZERO,
            || false,
        )
        .expect("公钥应答提交后应返回携带 ECDH 密钥的配置");
        assert!(ready.miplay_auth_params.is_some());
    }
}
