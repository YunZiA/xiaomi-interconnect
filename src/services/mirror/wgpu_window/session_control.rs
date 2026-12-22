//! 窗口与投屏会话之间的协议控制适配器：屏幕属性、声音、逆向输入、IDR 和会话结束。

use crate::services::mirror::protocol::{
    FingerCoord, MirrorCastMessage, MirrorScreenDisplayConfig, MirrorScreenKey, ProtoCommand,
    ProtoFinger, ScreenControl,
};

use crate::services::mirror::{
    protocol::MirrorCastChannelService, session::CastSession, signaling::MiPlaySignalingService,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};

type WindowKey = (String, Option<MirrorScreenKey>);

/// 同一宿主共享窗口登记表，每个窗口只持有本轮媒体凭据。
#[derive(Default, Clone)]
pub(crate) struct MirrorSessionContext {
    pub(crate) cast: Weak<CastSession>,
    pub(crate) mirror_cast: Weak<MirrorCastChannelService>,
    pub(crate) signaling: Weak<MiPlaySignalingService>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) flush: Option<Arc<dyn Fn() + Send + Sync>>,
    // 仅统计本次宿主装配实例中真正打开的原生投屏窗口。
    active_window_ips: Arc<RwLock<HashMap<WindowKey, Arc<AtomicBool>>>>,
    ticket: Option<crate::services::mirror::session::MediaTicket>,
}
pub(crate) struct MirrorSessionHandles<'a> {
    pub(crate) cast: Arc<CastSession>,
    pub(crate) mirror_cast: Arc<MirrorCastChannelService>,
    miplay_signaling: Arc<MiPlaySignalingService>,
    context: &'a MirrorSessionContext,
}
impl MirrorSessionContext {
    pub(crate) fn for_media(
        &self,
        ticket: Option<crate::services::mirror::session::MediaTicket>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ticket,
            ..self.clone()
        })
    }

    fn screen(&self) -> Option<&MirrorScreenKey> {
        self.ticket.as_ref()?.screen()
    }

    fn config(
        &self,
        service: &MirrorCastChannelService,
        ip: &str,
    ) -> Option<MirrorScreenDisplayConfig> {
        if let Some(key) = self.screen() {
            return service
                .screen_config(&key.peer_id, key.screen_id)
                .filter(|cfg| {
                    key.matches(cfg)
                        && self
                            .ticket
                            .as_ref()
                            .and_then(|t| t.port())
                            .is_none_or(|port| cfg.rtsp_port == port)
                });
        }
        service.screen_config_for_target(ip)
    }

    pub(crate) fn for_host(
        cast: Weak<CastSession>,
        mirror_cast: Weak<MirrorCastChannelService>,
        signaling: Weak<MiPlaySignalingService>,
        data_dir: PathBuf,
        flush: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            cast,
            mirror_cast,
            signaling,
            data_dir: Some(data_dir),
            flush: Some(flush),
            ..Default::default()
        }
    }

    pub(super) fn register_window_open(&self, source_ip: &str, stop: Arc<AtomicBool>) {
        let trimmed = source_ip.trim();
        if !trimmed.is_empty()
            && !stop.load(Ordering::Acquire)
            && self.ticket.as_ref().is_none_or(|t| t.is_current())
        {
            self.active_window_ips
                .write()
                .unwrap_or_else(|error| error.into_inner())
                .insert((trimmed.to_string(), self.screen().cloned()), stop);
        }
    }

    pub(super) fn unregister_window(&self, source_ip: &str, stop: &Arc<AtomicBool>) -> bool {
        let mut windows = self
            .active_window_ips
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let key = (source_ip.trim().to_string(), self.screen().cloned());
        if !windows
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, stop))
        {
            return false;
        }
        windows.remove(&key);
        true
    }

    /// 返回所属宿主实例的活跃窗口快照，按地址排序以保证快照顺序稳定。
    pub(crate) fn active_window_ips(&self) -> Vec<String> {
        let mut ips: Vec<_> = self
            .active_window_ips
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .map(|(ip, _)| ip.clone())
            .collect();
        ips.sort_unstable();
        ips.dedup();
        ips
    }

    pub(crate) fn handles(&self) -> Option<MirrorSessionHandles<'_>> {
        if self.ticket.as_ref().is_some_and(|t| !t.is_current()) {
            return None;
        }
        let mirror_cast = self.mirror_cast.upgrade()?;
        if self.screen().is_some() {
            self.config(&mirror_cast, "")?;
        }
        Some(MirrorSessionHandles {
            cast: self.cast.upgrade()?,
            mirror_cast,
            miplay_signaling: self.signaling.upgrade()?,
            context: self,
        })
    }
}
#[cfg(test)]
mod window_registry_tests {
    use super::*;

    #[test]
    fn windows_sharing_ip_use_their_own_geometry_and_control_target() {
        use crate::services::mirror::protocol::*;
        let service = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let cast = Arc::new(CastSession::new());
        let signaling = Arc::new(MiPlaySignalingService::new(1, "fixture"));
        let root = MirrorSessionContext {
            cast: Arc::downgrade(&cast),
            mirror_cast: Arc::downgrade(&service),
            signaling: Arc::downgrade(&signaling),
            ..Default::default()
        };
        let peer = "FIXTURE_PHONE";
        let ip = "192.0.2.100";
        let window = |screen_id: u32, width: u32| {
            service
                .handle_message(
                    peer,
                    MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                        ProtoScreenConfigurationChanged {
                            session_id: 100 + u64::from(screen_id),
                            screen_id,
                            configuration: screen_config::ON_CREATE,
                            width,
                            height: 1200,
                            ..Default::default()
                        },
                    )),
                )
                .unwrap();
            let cfg = service.screen_config(peer, screen_id).unwrap();
            let context = root.for_media(Some(
                cast.fixture_screen(MirrorScreenKey::new(peer, &cfg), cfg.rtsp_port),
            ));
            let stop = Arc::new(AtomicBool::new(false));
            context.register_window_open(ip, stop.clone());
            (context, stop)
        };
        let (main, first) = window(0, 700);
        let (app, second) = window(3, 900);
        let control = MirrorWindowControl::new(ip, app.clone());
        assert_eq!(
            control.phone_screen_geometry([0., 0., 90., 120.]),
            (900, 1200, 3)
        );
        control.send_android_command(command_type::HOME);
        let commands = service.drain_outbound_for(peer);
        assert_eq!(commands.len(), 2);
        assert!(commands.iter().all(|b|matches!(MirrorCastMessage::decode(b).unwrap(),MirrorCastMessage::Command(c) if c.screen_id==3)));
        control.toggle_audio_routing();
        assert!(!query_mirror_audio_enabled(&app, ip));
        assert!(query_mirror_audio_enabled(&main, ip));
        assert!(service.drain_outbound_for(peer).is_empty());
        assert!(app.unregister_window(ip, &second));
        assert_eq!(root.active_window_ips(), vec![ip]);
        assert!(main.unregister_window(ip, &first));
        assert!(root.active_window_ips().is_empty());
    }

    #[test]
    fn same_source_address_in_two_host_instances_has_independent_liveness() {
        let first = MirrorSessionContext::default();
        let second = MirrorSessionContext::default();
        let old = Arc::new(AtomicBool::new(false));
        let replacement = Arc::new(AtomicBool::new(false));
        first.register_window_open(" 192.0.2.10 ", old.clone());
        first.register_window_open("192.0.2.10", replacement.clone());
        first.register_window_open(" ", replacement.clone());
        assert_eq!(first.active_window_ips(), vec!["192.0.2.10"]);
        assert!(second.active_window_ips().is_empty());

        second.register_window_open("192.0.2.10", old.clone());
        assert!(!first.unregister_window("192.0.2.10", &old));
        assert!(first.unregister_window("192.0.2.10", &replacement));
        assert!(first.active_window_ips().is_empty());
        assert_eq!(second.active_window_ips(), vec!["192.0.2.10"]);
    }
}

impl MirrorSessionHandles<'_> {
    pub(crate) fn flush_outbound(&self) {
        if let Some(flush) = &self.context.flush {
            flush();
        }
    }
}

pub(super) fn query_protocol_video_aspect(
    context: &MirrorSessionContext,
    source_ip: &str,
) -> Option<f32> {
    let host = context.handles()?;
    if let Some(cfg) = context.config(&host.mirror_cast, source_ip) {
        let r = cfg.aspect_ratio();
        if r.is_finite() && r > 0.1 {
            return Some(r);
        }
    }
    if let Some(sink) = host.cast.miplay_sink() {
        if let Some(r) = sink
            .stats_for(source_ip)
            .and_then(|s| s.screen_aspect_ratio)
        {
            if r.is_finite() && r > 0.1 {
                return Some(r);
            }
        }
    }
    None
}

/// 根据设备通过 `ProtoScreenConfigurationChanged` 上报的 `rounded_corner_radius` 计算当前视频区域的四角半径；
/// 若对端未上报或尚未建立 `mirror:cast` 会话，则回退至按画面短边 `8.2%` 估算的默认圆角。
pub(super) fn compute_screen_corner_radii(
    context: &MirrorSessionContext,
    source_ip: &str,
    video_w: f32,
    video_h: f32,
) -> [f32; 4] {
    if let Some(host) = context.handles() {
        if let Some(cfg) = context.config(&host.mirror_cast, source_ip) {
            if let Some(radii) = cfg.scaled_corner_radii(video_w, video_h) {
                return radii;
            }
        }
    }
    let fallback_r = (video_w.min(video_h) * 0.082).clamp(20.0, 74.0);
    [fallback_r; 4]
}

/// 查询当前投屏源是否启用了电脑端播放声音（默认 `true`）。
pub(super) fn query_mirror_audio_enabled(context: &MirrorSessionContext, source_ip: &str) -> bool {
    if let Some(ticket) = context.ticket.as_ref().filter(|t| t.screen().is_some()) {
        return ticket.screen_audio_enabled().unwrap_or(false);
    }
    let Some(host) = context.handles() else {
        return true;
    };
    if let Some(sink) = host.cast.miplay_sink() {
        return sink.is_audio_enabled_for(source_ip);
    }
    host.mirror_cast.is_audio_to_sink_for(source_ip)
}

/// 解析可读的投屏设备名称（如 `"Xiaomi 15"`），不在窗口标题栏暴露原始 IP 地址。
pub fn resolve_mirror_device_title(context: &MirrorSessionContext, source_ip: &str) -> String {
    if let Some(host) = context.handles() {
        let cast_sessions = host.mirror_cast.sessions_snapshot();
        let matched_cast = cast_sessions
            .iter()
            .find(|s| {
                s.peer_ip.as_deref() == Some(source_ip) || s.peer_id.eq_ignore_ascii_case(source_ip)
            })
            .or_else(|| {
                if cast_sessions.len() == 1 {
                    cast_sessions.first()
                } else {
                    None
                }
            });
        if let Some(sess) = matched_cast {
            for candidate in [&sess.device_name, &sess.market_name, &sess.product_name] {
                let trimmed = candidate.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        let sig_sessions = host.miplay_signaling.sessions_snapshot();
        let matched_sig = sig_sessions
            .iter()
            .find(|sig| {
                sig.peer_id.eq_ignore_ascii_case(source_ip)
                    || sig
                        .display_ready
                        .as_ref()
                        .is_some_and(|d| d.ip_address.trim() == source_ip)
            })
            .or_else(|| {
                if sig_sessions.len() == 1 {
                    sig_sessions.first()
                } else {
                    None
                }
            });
        if let Some(sig) = matched_sig {
            if let Some(info) = &sig.client_info {
                let trimmed = info.device_name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    if let Some(data_dir) = &context.data_dir {
        let uid = crate::continuity::discovery::endpoint_cache::account_cache_owner(data_dir);
        if let Some(name) =
            crate::continuity::discovery::endpoint_cache::resolve_cached_device_name_by_ip(
                data_dir,
                uid.as_deref(),
                source_ip,
            )
        {
            return name;
        }
    }
    "镜像投屏".to_string()
}

pub(super) fn close_session(context: &MirrorSessionContext, trimmed: &str, stop: &Arc<AtomicBool>) {
    if let Some(host) = context.handles() {
        let Some((peer, ticket)) = host
            .cast
            .miplay_sink()
            .and_then(|sink| sink.operation_for_stream(trimmed, stop))
        else {
            return;
        };
        host.cast.finish_current_operation(&peer, &ticket, || {
            if let Some(key) = ticket.screen() {
                host.mirror_cast.retire_screen(key, ticket.port());
                host.flush_outbound();
            }
        });
    }
}

pub(super) fn request_idr_keyframe_for(context: &MirrorSessionContext, source_ip: &str) {
    if let Some(host) = context.handles() {
        if let Some(ticket) = context.ticket.as_ref().filter(|t| t.screen().is_some()) {
            host.cast.control_window(ticket, &host.mirror_cast, ScreenControl::RequestIdr);
        } else if let Some(sink) = host.cast.miplay_sink() {
            sink.request_idr_for(source_ip);
        }
    }
}
/// 窗口绑定的投屏控制适配器。原生窗口和交互层不直接持有协议会话或 PluginHost。
pub(super) struct MirrorWindowControl {
    pending_move: std::sync::Mutex<Option<interconnect_core::sdk::DeliveryReceipt>>,
    source_ip: String,
    context: Arc<MirrorSessionContext>,
}

impl MirrorWindowControl {
    pub(super) fn new(source_ip: impl Into<String>, context: Arc<MirrorSessionContext>) -> Self {
        Self {
            pending_move: Default::default(),
            source_ip: context
                .screen()
                .map(|key| key.peer_id.clone())
                .unwrap_or_else(|| source_ip.into()),
            context,
        }
    }
    fn phone_screen_geometry(&self, video_rect: [f32; 4]) -> (u32, u32, u32) {
        let (mut w, mut h, screen_id) = self
            .context
            .handles()
            .and_then(|host| self.context.config(&host.mirror_cast, &self.source_ip))
            .map(|cfg| {
                let (ew, eh) = cfg.effective_dimensions();
                (ew.max(1), eh.max(1), cfg.screen_id)
            })
            .unwrap_or((
                1080,
                2400,
                self.context.screen().map_or(0, |key| key.screen_id),
            ));
        let vw = video_rect[2];
        let vh = video_rect[3];
        if (vw > vh && w < h) || (vw < vh && w > h) {
            std::mem::swap(&mut w, &mut h);
        }
        (w, h, screen_id)
    }

    fn send_input(&self, service: &MirrorCastChannelService, message: MirrorCastMessage) {
        if let Some(key) = self.context.screen() {
            if key.signaling_lease.is_some() {
                // 只合并本窗口连续且尚未被领取的拖动，按下和抬起保留顺序。
                let moving = matches!(&message,MirrorCastMessage::Finger(f) if f.action==2);
                let mut pending = self.pending_move.lock().unwrap();
                if let Some(previous) = pending.take() {
                    if moving {
                        previous.cancel_queued();
                    }
                }
                let receipt = service.send_screen_input(key, message);
                if moving {
                    *pending = receipt;
                }
                return;
            }
        }
        service.queue_message_for(&self.source_ip, &message);
    }

    pub(super) fn send_android_command(&self, cmd_type: i32) {
        if let Some(host) = self.context.handles() {
            if let Some(ticket) = self.context.ticket.as_ref().filter(|t| t.screen().is_some()) {
                if host.cast.control_window(ticket, &host.mirror_cast, ScreenControl::Navigate(cmd_type)).is_some() {
                    host.flush_outbound();
                }
                return;
            }
            let (_, _, screen_id) = self.phone_screen_geometry([0.0, 0.0, 720.0, 1600.0]);
            self.send_input(
                &host.mirror_cast,
                MirrorCastMessage::Command(ProtoCommand {
                    screen_id,
                    down: true,
                    command_type: cmd_type,
                }),
            );
            self.send_input(
                &host.mirror_cast,
                MirrorCastMessage::Command(ProtoCommand {
                    screen_id,
                    down: false,
                    command_type: cmd_type,
                }),
            );
            let _ = host.flush_outbound();
        }
    }

    pub(super) fn request_idr_keyframe(&self) {
        request_idr_keyframe_for(&self.context, &self.source_ip);
    }

    pub(super) fn toggle_audio_routing(&self) {
        if let Some(host) = self.context.handles() {
            let current = query_mirror_audio_enabled(&self.context, &self.source_ip);
            let next = !current;
            if let Some(ticket) = self.context.ticket.as_ref().filter(|t| t.screen().is_some()) {
                if host.cast.control_window(ticket, &host.mirror_cast, ScreenControl::Audio(next)).is_some() {
                    host.flush_outbound();
                }
                return;
            }
            host.mirror_cast
                .set_audio_to_sink_for(&self.source_ip, next);
            if let Some(sink) = host.cast.miplay_sink() {
                sink.set_audio_enabled_for(&self.source_ip, next);
            }
            let _ = host.flush_outbound();
        }
    }

    fn map_to_phone_coords(&self, x: f32, y: f32, video_rect: [f32; 4]) -> (i32, i32, u32) {
        let (phone_w, phone_h, screen_id) = self.phone_screen_geometry(video_rect);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);

        let px = (((x - vx0) / vw) * (phone_w as f32))
            .round()
            .clamp(0.0, (phone_w - 1) as f32) as i32;
        let py = (((y - vy0) / vh) * (phone_h as f32))
            .round()
            .clamp(0.0, (phone_h - 1) as f32) as i32;
        (px, py, screen_id)
    }

    pub(super) fn send_finger_event(&self, action: i32, x: f32, y: f32, video_rect: [f32; 4]) {
        let (px, py, screen_id) = self.map_to_phone_coords(x, y, video_rect);

        if let Some(host) = self.context.handles() {
            if action == 2
                && self
                    .context
                    .screen()
                    .is_none_or(|k| k.signaling_lease.is_none())
            {
                host.mirror_cast.queue_coalesced_finger_move_for(
                    &self.source_ip,
                    screen_id,
                    px,
                    py,
                    0,
                );
            } else {
                self.send_input(
                    &host.mirror_cast,
                    MirrorCastMessage::Finger(ProtoFinger {
                        session_id: self.context.screen().map_or(0, |k| k.session_id),
                        screen_id,
                        action,
                        coords: vec![FingerCoord {
                            x: px,
                            y: py,
                            pointer_id: 0,
                        }],
                        x_precision: 1.0,
                        y_precision: 1.0,
                        pointer_count: 1,
                    }),
                );
            }
            let _ = host.flush_outbound();
        }
    }

    pub(super) fn send_scroll_swipe(&self, x: f32, y: f32, scroll_up: bool, video_rect: [f32; 4]) {
        let (phone_w, phone_h, screen_id) = self.phone_screen_geometry(video_rect);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let px = (((x - vx0) / vw) * (phone_w as f32))
            .round()
            .clamp(0.0, (phone_w - 1) as f32) as i32;
        let py = (((y - vy0) / vh) * (phone_h as f32))
            .round()
            .clamp(0.0, (phone_h - 1) as f32) as i32;
        let dy: i32 = if scroll_up { 280 } else { -280 };

        if let Some(host) = self.context.handles() {
            for (step, act) in [(0, 0), (1, 2), (2, 2), (3, 1)] {
                let sy = (py + (dy * step) / 3).clamp(0, (phone_h as i32) - 1);
                self.send_input(
                    &host.mirror_cast,
                    MirrorCastMessage::Finger(ProtoFinger {
                        session_id: self.context.screen().map_or(0, |k| k.session_id),
                        screen_id,
                        action: act,
                        coords: vec![FingerCoord {
                            x: px,
                            y: sy,
                            pointer_id: 0,
                        }],
                        x_precision: 1.0,
                        y_precision: 1.0,
                        pointer_count: 1,
                    }),
                );
            }
            let _ = host.flush_outbound();
        }
    }
}
