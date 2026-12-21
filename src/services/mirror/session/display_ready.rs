//! 投屏显示配置与同次信令鉴权参数的到达时序协调。

use super::{CastSession, MiPlayCastSink};
use crate::services::mirror::protocol::{MirrorCastChannelService, MirrorScreenDisplayConfig};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

const AUTH_SIGNAL_TIMEOUT: Duration = Duration::from_secs(12);
struct PendingDisplay(Arc<AtomicUsize>);

impl Drop for PendingDisplay {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 显示就绪不等于鉴权参数已到齐；没有实际鉴权材料时不启动 cast RTSP。
fn wait_display_config(
    service: &MirrorCastChannelService,
    peer: &str,
    initial: &MirrorScreenDisplayConfig,
    grace: Duration,
) -> Option<MirrorScreenDisplayConfig> {
    service.wait_authenticated_display(peer, initial, grace, || false)
}

pub(crate) fn register_screen_ready(
    service: &Arc<MirrorCastChannelService>,
    cast: Arc<CastSession>,
    sink: Arc<MiPlayCastSink>,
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
        let sink = sink.clone();
        // 信令工作者须继续接收 mirrorCallKey，不能在回调中阻塞等待它。
        std::thread::Builder::new()
            .name("xiaomi-mirror-display-ready".into())
            .spawn(move || {
                let _request = request;
                let Some(cfg) = service.wait_authenticated_display(
                    &peer,
                    &initial,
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
                let audio_on = service.is_audio_to_sink_for(&peer);
                sink.set_audio_enabled_for(&peer, audio_on);
                sink.set_audio_enabled_for(&ip, audio_on);
                // 尺寸与密钥都随本次操作传递，同端点的其他屏幕不参与选择。
                let endpoint = format!("{ip}:{}", cfg.rtsp_port);
                if let Some(record) = cast.operations.lock().unwrap().by_token(&operation) {
                    *record.aspect_ratio.lock().unwrap() = Some(cfg.aspect_ratio());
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
        let ready = wait_display_config(&service, peer, &initial, Duration::ZERO).unwrap();
        assert_eq!(ready.miplay_auth_params.unwrap().auth_key, b"fixture-auth");
        service
            .handle_message(peer, display_event(1, screen_config::ON_HIDE))
            .unwrap();
        assert!(wait_display_config(&service, peer, &initial, Duration::ZERO).is_none());
        service
            .handle_message(peer, display_event(2, screen_config::ON_CREATE))
            .unwrap();
        assert!(wait_display_config(&service, peer, &initial, Duration::ZERO).is_none());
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
}
