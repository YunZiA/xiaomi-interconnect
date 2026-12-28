//! 屏幕操作独占媒体。主动请求的令牌归设备信令所有，关闭任一子屏都不能撤销父令牌。
use super::{operation::ScreenOperation, CastOperation, CastSession, OperationBook};
use crate::services::mirror::protocol::{MirrorCastChannelService, MirrorScreenKey, ScreenControl};
use interconnect_core::{driver_api::StopToken, sdk::ChannelLeaseKey};
use std::sync::{atomic::Ordering, Arc};

impl CastSession {
    #[cfg(test)]
    pub(crate) fn fixture_screen(
        &self,
        key: MirrorScreenKey,
        port: u16,
    ) -> super::MediaTicket {
        let token = self.admit_screen(key, "fixture-host", port).unwrap();
        let operation = self
            .operations
            .lock()
            .expect("fixture operations lock")
            .by_token(&token)
            .expect("fixture operation");
        let ticket = operation.attach_media("fixture").unwrap();
        ticket.report_rtsp(super::RtspPhase::Playing);
        ticket
    }

    /// 装配阶段注入。状态通知可能发生在操作簿锁内，回调只能发信号，不能同步查询会话。
    pub(crate) fn observe_state(&self, callback: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut book) = self.operations.lock() {
            book.observer = Some(Arc::new(callback));
        }
    }

    pub(super) fn admit_screen(
        &self,
        key: MirrorScreenKey,
        ip: &str,
        port: u16,
    ) -> Option<Arc<StopToken>> {
        let mut book = self.operations.lock().ok()?;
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
            .map(|p| CastOperation::new(&p.token, book.observer.clone()))
            .unwrap_or_else(|| CastOperation::new(&StopToken::default(), book.observer.clone()));
        operation
            .screen
            .set(key.clone())
            .expect("投屏操作只能绑定一个屏幕");
        let token = operation.token.clone();
        book.screens.insert(
            key,
            ScreenOperation {
                id: uuid::Uuid::new_v4(),
                operation,
                ip: ip.into(),
                port,
                parent: pending,
            },
        );
        let observer = book.observer.clone();
        drop(book);
        if let Some(observer) = observer {
            observer();
        }
        Some(token)
    }

    pub(crate) fn stop_screen(&self, key: &MirrorScreenKey) {
        if let Ok(mut book) = self.operations.lock() {
            self.stop_matching_screens(&mut book, |old, _| old == key);
        }
    }

    /// 仅暴露实际分配的屏幕操作，父级连接和地址别名不产生额外窗口。
    pub(crate) fn screen_sessions(&self) -> Vec<(uuid::Uuid, String, u32, super::CastSessionState, bool)> {
        let Ok(book) = self.operations.lock() else {
            return Vec::new();
        };
        book.screens.iter().filter_map(|(key, screen)| {
            let phase = screen.operation.phase();
            (phase != super::CastSessionState::Terminated).then(||
                (screen.id, key.peer_id.clone(), key.screen_id, phase, screen.operation.audio_enabled.load(Ordering::Acquire)))
        }).collect()
    }

    /// 窗口重连后即使复用对端会话号和端口，也不能把旧控制请求转交给新操作。
    pub(crate) fn control_session(
        &self,
        id: uuid::Uuid,
        service: &MirrorCastChannelService,
        control: ScreenControl,
    ) -> Option<String> {
        let book = self.operations.lock().ok()?;
        let (key, screen) = book.screens.iter().find(|(_, screen)| screen.id == id)?;
        screen.control(key, service, control)?;
        Some(key.peer_id.clone())
    }

    /// 原生窗口还须验证媒体代次，防止旧窗口控制同一操作重新接入的媒体。
    pub(crate) fn control_window(
        &self,
        ticket: &super::MediaTicket,
        service: &MirrorCastChannelService,
        control: ScreenControl,
    ) -> Option<()> {
        let book = self.operations.lock().ok()?;
        let key = ticket.screen()?;
        let screen = book.screens.get(key)?;
        if !ticket.belongs_to(&screen.operation) || !ticket.is_current() {
            return None;
        }
        screen.control(key, service, control)
    }

    /// 在同一把锁下验证身份并撤销该屏幕。过期操作不能退化为按设备关闭。
    pub(crate) fn close_session(
        &self,
        id: uuid::Uuid,
        service: &crate::services::mirror::protocol::MirrorCastChannelService,
    ) -> Option<String> {
        let mut book = self.operations.lock().ok()?;
        let (key, port) = book.screens.iter().find(|(_, screen)| screen.id == id)
            .map(|(key, screen)| (key.clone(), screen.port))?;
        self.stop_matching_screens(&mut book, |_, screen| screen.id == id);
        service.retire_screen(&key, Some(port));
        Some(key.peer_id)
    }

    /// 失败回调与换端口共用同一把操作锁，确保旧连接不能撤销新端口。
    pub(super) fn fail_screen(
        &self,
        key: &MirrorScreenKey,
        token: &Arc<StopToken>,
        service: &crate::services::mirror::protocol::MirrorCastChannelService,
    ) {
        let Ok(mut book) = self.operations.lock() else {
            return;
        };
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
        if let Ok(mut book) = self.operations.lock() {
            self.stop_matching_screens(&mut book, |key, _| {
                key.peer_id == peer && key.signaling_lease == Some(lease)
            });
        }
    }

    pub(crate) fn lease_active(&self, peer: &str, lease: ChannelLeaseKey) -> bool {
        self.operations
            .lock()
            .map(|book| {
                book.screens.iter().any(|(key, s)| {
                    key.peer_id == peer
                        && key.signaling_lease == Some(lease)
                        && s.operation.is_active()
                })
            })
            .unwrap_or(false)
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

impl ScreenOperation {
    fn control(
        &self,
        key: &MirrorScreenKey,
        service: &MirrorCastChannelService,
        control: ScreenControl,
    ) -> Option<()> {
        if !self.operation.is_active() {
            return None;
        }
        service.control_screen(key, self.port, control)?;
        match control {
            ScreenControl::RequestIdr => {
                if self.operation.phase() != super::CastSessionState::Streaming {
                    return None;
                }
                self.operation.idr_requested.store(true, Ordering::Release);
            }
            ScreenControl::Audio(enabled) => {
                self.operation.audio_enabled.store(enabled, Ordering::Release);
                self.operation.changed();
            }
            ScreenControl::Navigate(_) => {}
        }
        Some(())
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
    fn controls_target_one_window_and_reject_stale_ports_and_media() {
        let cast = CastSession::new();
        let peer = "FIXTURE_PHONE";
        let service = MirrorCastChannelService::new("FIXTURE_PC", "示例电脑");
        let configure = |screen_id, session_id, port| {
            service.handle_message(peer, MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                ProtoScreenConfigurationChanged {
                    screen_id, session_id, port, configuration: screen_config::ON_CREATE,
                    ..Default::default()
                }
            ))).unwrap();
            MirrorScreenKey::new(peer, &service.screen_config(peer, screen_id).unwrap())
        };
        let main = configure(0, 100, 8100);
        let app = configure(2, 102, 8102);
        let primary = cast.fixture_screen(main.clone(), 8100);
        let child = cast.fixture_screen(app.clone(), 8102);
        let sessions = cast.screen_sessions();
        let main_id = sessions.iter().find(|s| s.2 == 0).unwrap().0;
        let app_id = sessions.iter().find(|s| s.2 == 2).unwrap().0;
        let nav = ScreenControl::Navigate(command_type::BACK);
        let control = |id, command| cast.control_session(id, &service, command);
        assert_eq!(control(app_id, nav).as_deref(), Some(peer));
        let frames = service.drain_outbound_for(peer);
        assert_eq!(frames.len(), 2);
        for (frame, pressed) in frames.iter().zip([true, false]) {
            assert!(matches!(MirrorCastMessage::decode(frame).unwrap(),
                MirrorCastMessage::Command(c) if c.screen_id == 2 && c.down == pressed
                    && c.command_type == command_type::BACK));
        }
        control(app_id, ScreenControl::RequestIdr).unwrap();
        control(app_id, ScreenControl::Audio(false)).unwrap();
        assert_eq!(child.screen_audio_enabled(), Some(false));
        assert_eq!(primary.screen_audio_enabled(), Some(true));
        assert!(service.drain_outbound_for(peer).is_empty());
        {
            let book = cast.operations.lock().unwrap();
            assert!(book.screens[&app].operation.idr_requested.load(Ordering::Acquire));
            assert!(!book.screens[&main].operation.idr_requested.load(Ordering::Acquire));
        }
        control(main_id, ScreenControl::Audio(false)).unwrap();
        let frames = service.drain_outbound_for(peer);
        assert_eq!(frames.len(), 1);
        assert!(matches!(MirrorCastMessage::decode(&frames[0]).unwrap(),
            MirrorCastMessage::SimpleEvent(e) if e.session_id == 100 && e.event == 32));
        assert_eq!(primary.screen_audio_enabled(), Some(false));

        // 新端口已到达，媒体操作尚未替换的间隙也不能使用旧控制句柄。
        let replacement = configure(2, 102, 8202);
        assert!(control(app_id, nav).is_none());
        let next = cast.fixture_screen(replacement, 8202);
        for action in [nav, ScreenControl::RequestIdr, ScreenControl::Audio(false)] {
            assert!(control(app_id, action).is_none());
            assert!(cast.control_window(&child, &service, action).is_none());
        }
        assert_eq!(next.screen_audio_enabled(), Some(true));
        assert!(service.drain_outbound_for(peer).is_empty());
    }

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
        let expired = cast.screen_sessions().into_iter().find(|s| s.2 == 1).unwrap().0;
        let (_, replacement, _) = display(1, 103, 8003);
        assert!(cast.close_session(expired, &service).is_none());
        let sessions = cast.screen_sessions();
        assert_eq!(sessions.len(), 2);
        let primary_id = sessions.iter().find(|s| s.2 == 0).unwrap().0;
        assert_ne!(primary_id, expired);
        assert!(old.is_stopped());
        cast.fail_screen(&next, &old, &service);
        cast.stop_screen(&app);
        assert_eq!(service.screen_config(peer, 1).unwrap().rtsp_port, 8003);
        assert!(!replacement.is_stopped());
        assert!(ticket.is_current());
        assert_eq!(cast.close_session(primary_id, &service).as_deref(), Some(peer));
        assert!(cast.close_session(primary_id, &service).is_none());
        assert!(service.screen_config(peer, main.screen_id).is_none());
        assert!(!ticket.is_current());
        assert!(!replacement.is_stopped());
        assert!(!parent.is_stopped());
        cast.stop_device(peer);
        assert!(replacement.is_stopped());
        assert!(parent.is_stopped());
    }

    #[test]
    fn ensure_operation_reuses_active_parent_and_revives_stopped_device() {
        let cast = CastSession::new();
        let peer = "FIXTURE_PHONE";
        let ip = "192.0.2.55";
        let root = StopToken::default();

        let (op1, created1) = cast.ensure_operation(&[peer, ip], &root);
        assert!(created1);
        let main_key = MirrorScreenKey {
            peer_id: peer.into(),
            signaling_lease: None,
            screen_id: 0,
            session_id: 1,
        };
        let main_token = cast.admit_screen(main_key.clone(), ip, 7236).unwrap();

        // 已有活跃主屏时调用 ensure_operation 必须复用父操作，不得打断主屏。
        let (op2, created2) = cast.ensure_operation(&[peer, ip], &root);
        assert!(!created2);
        assert!(Arc::ptr_eq(&op1, &op2));
        assert!(!main_token.is_stopped());

        // 停止设备后再调用 ensure_operation 应创建新操作并恢复准入，使新屏幕可被 admit_screen 接纳。
        cast.stop_device(peer);
        assert!(main_token.is_stopped());
        let app_key = MirrorScreenKey {
            peer_id: peer.into(),
            signaling_lease: None,
            screen_id: 1,
            session_id: 0,
        };
        assert!(cast.admit_screen(app_key.clone(), ip, 7237).is_none());

        let (op3, created3) = cast.ensure_operation(&[peer, ip], &root);
        assert!(created3);
        assert!(!Arc::ptr_eq(&op1, &op3));
        assert!(cast.admit_screen(app_key, ip, 7237).is_some());
    }
}
