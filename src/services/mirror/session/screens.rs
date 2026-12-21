//! 屏幕操作独占媒体。主动请求的令牌归设备信令所有，关闭任一子屏都不能撤销父令牌。
use super::{operation::ScreenOperation, CastOperation, CastSession, OperationBook};
use crate::services::mirror::protocol::MirrorScreenKey;
use interconnect_core::{driver_api::StopToken, sdk::ChannelLeaseKey};
use std::sync::Arc;

impl CastSession {
    pub(super) fn admit_screen(
        &self,
        key: MirrorScreenKey,
        ip: &str,
        port: u16,
    ) -> Option<Arc<StopToken>> {
        let mut book = self.operations.lock().unwrap();
        if book.admission_closed {
            return None;
        }
        if book
            .screens
            .get(&key)
            .is_some_and(|s| s.ip == ip && s.port == port && s.operation.is_active())
        {
            return None;
        }
        let pending = book.get(&key.peer_id);
        if pending.as_ref().is_some_and(|p| !p.is_active()) {
            return None;
        }
        // 端口变化也撤销等待中的旧启动任务，防止慢连接晚于新端点接管。
        self.stop_matching_screens(&mut book, |old, s| {
            !s.operation.is_active()
                || (old.peer_id == key.peer_id && old.screen_id == key.screen_id)
        });
        let operation = pending
            .as_ref()
            .map(|p| CastOperation::new(&p.token))
            .unwrap_or_else(|| CastOperation::new(&StopToken::default()));
        operation
            .screen
            .set(key.clone())
            .expect("投屏操作只能绑定一个屏幕");
        let token = operation.token.clone();
        book.screens.insert(
            key,
            ScreenOperation {
                operation,
                ip: ip.into(),
                port,
                parent: pending,
            },
        );
        Some(token)
    }

    pub(crate) fn stop_screen(&self, key: &MirrorScreenKey) {
        self.stop_matching_screens(&mut self.operations.lock().unwrap(), |old, _| old == key);
    }

    /// 失败回调与换端口共用同一把操作锁，确保旧连接不能撤销新端口。
    pub(super) fn fail_screen(
        &self,
        key: &MirrorScreenKey,
        token: &Arc<StopToken>,
        service: &crate::services::mirror::protocol::MirrorCastChannelService,
    ) {
        let mut book = self.operations.lock().unwrap();
        if !book
            .screens
            .get(key)
            .is_some_and(|s| Arc::ptr_eq(token, &s.operation.token))
        {
            return;
        }
        let screen = book.screens.remove(key).unwrap();
        screen.operation.stop();
        service.retire_screen(key, Some(screen.port));
    }

    pub(crate) fn stop_lease(&self, peer: &str, lease: ChannelLeaseKey) {
        self.stop_matching_screens(&mut self.operations.lock().unwrap(), |key, _| {
            key.peer_id == peer && key.signaling_lease == Some(lease)
        });
    }

    pub(crate) fn lease_active(&self, peer: &str, lease: ChannelLeaseKey) -> bool {
        self.operations
            .lock()
            .unwrap()
            .screens
            .iter()
            .any(|(key, s)| {
                key.peer_id == peer && key.signaling_lease == Some(lease) && s.operation.is_active()
            })
    }

    pub(super) fn stop_matching_screens(
        &self,
        book: &mut OperationBook,
        mut matches: impl FnMut(&MirrorScreenKey, &ScreenOperation) -> bool,
    ) {
        book.screens.retain(|key, s| {
            if !matches(key, s) {
                return true;
            }
            s.operation.stop();
            if let Some(sink) = self.miplay_sink() {
                sink.stop_operation(&s.operation.token);
            }
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::{
        protocol::*,
        session::{CastSessionState, RtspPhase},
    };
    #[test]
    fn app_timeout_port_change_and_delayed_close_never_revoke_other_screens() {
        let cast = CastSession::new();
        let peer = "FIXTURE_PHONE";
        let ip = "192.0.2.50";
        let parent = cast.begin_operation(&[peer, ip], &StopToken::default());
        let service = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let display = |screen_id, session_id, port| {
            service
                .handle_message(
                    peer,
                    MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                        ProtoScreenConfigurationChanged {
                            session_id,
                            screen_id,
                            configuration: screen_config::ON_CREATE,
                            port,
                            ..Default::default()
                        },
                    )),
                )
                .unwrap();
            let cfg = service.screen_config(peer, screen_id).unwrap();
            let key = MirrorScreenKey::new(peer, &cfg);
            let token = cast.admit_screen(key.clone(), ip, cfg.rtsp_port).unwrap();
            (key, token, cfg)
        };
        let (main, primary, _) = display(0, 101, 8000);
        let ticket = cast
            .operations
            .lock()
            .unwrap()
            .by_token(&primary)
            .unwrap()
            .attach_media("192.0.2.50:8000")
            .unwrap();
        ticket.report_rtsp(RtspPhase::Playing);
        let (app, waiting, cfg) = display(1, 102, 8001);
        assert!(service
            .wait_authenticated_display(peer, &cfg, std::time::Duration::ZERO, || false)
            .is_none());
        cast.fail_screen(&app, &waiting, &service);
        assert!(waiting.is_stopped());
        assert!(ticket.is_current());
        assert_eq!(
            cast.state_for_operation(&parent),
            CastSessionState::Streaming
        );
        let (next, old, _) = display(1, 103, 8002);
        let (_, replacement, _) = display(1, 103, 8003);
        assert!(old.is_stopped());
        cast.fail_screen(&next, &old, &service);
        cast.stop_screen(&app);
        assert_eq!(service.screen_config(peer, 1).unwrap().rtsp_port, 8003);
        assert!(!replacement.is_stopped());
        assert!(ticket.is_current());
        cast.stop_screen(&main);
        assert!(!ticket.is_current());
        assert!(!replacement.is_stopped());
        assert!(!parent.is_stopped());
        cast.stop_device(peer);
        assert!(replacement.is_stopped());
        assert!(parent.is_stopped());
    }
}
