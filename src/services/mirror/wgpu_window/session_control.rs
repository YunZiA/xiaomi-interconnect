//! 窗口与投屏会话之间的协议控制适配器：屏幕属性、声音、逆向输入、IDR 和会话结束。

use crate::services::mirror::protocol::{
    FingerCoord, MirrorCastMessage, ProtoCommand, ProtoFinger,
};

use crate::services::mirror::{
    protocol::MirrorCastChannelService, session::CastSession, signaling::MiPlaySignalingService,
};
use std::path::PathBuf;
use std::sync::{Arc, Weak};

/// 投屏窗口与流接收器共享本次装配实例的控制能力，不查询进程单例。
#[derive(Default)]
pub(crate) struct MirrorSessionContext {
    pub(crate) cast: Weak<CastSession>,
    pub(crate) mirror_cast: Weak<MirrorCastChannelService>,
    pub(crate) signaling: Weak<MiPlaySignalingService>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) flush: Option<Arc<dyn Fn() + Send + Sync>>,
}
pub(crate) struct MirrorSessionHandles<'a> {
    pub(crate) cast: Arc<CastSession>,
    pub(crate) mirror_cast: Arc<MirrorCastChannelService>,
    miplay_signaling: Arc<MiPlaySignalingService>,
    context: &'a MirrorSessionContext,
}
impl MirrorSessionContext {
    pub(crate) fn handles(&self) -> Option<MirrorSessionHandles<'_>> {
        Some(MirrorSessionHandles {
            cast: self.cast.upgrade()?,
            mirror_cast: self.mirror_cast.upgrade()?,
            miplay_signaling: self.signaling.upgrade()?,
            context: self,
        })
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
    if let Some(cfg) = host.mirror_cast.screen_config_for_target(source_ip) {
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
        if let Some(cfg) = host.mirror_cast.screen_config_for_target(source_ip) {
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

pub(super) fn close_session(context: &MirrorSessionContext, trimmed: &str) {
    if let Some(host) = context.handles() {
        // 关闭投屏窗口前先将声音切回手机扬声器，确保手机侧立即恢复外放。
        let restore_sound = MirrorCastMessage::SimpleEvent(
            crate::services::mirror::protocol::ProtoSimpleEvent::pad_sound_routing(0, false),
        );
        host.mirror_cast.queue_message_for(trimmed, &restore_sound);
        let destroy = MirrorCastMessage::ScreenAction(
            crate::services::mirror::protocol::ProtoScreenAction::destroy_screen(0),
        );
        host.mirror_cast.queue_message_for(trimmed, &destroy);
        let _ = host.flush_outbound();
        host.cast.stop_device(trimmed);
        host.mirror_cast.clear_session_for(trimmed);
    }
}

pub(super) fn request_idr_keyframe_for(context: &MirrorSessionContext, source_ip: &str) {
    if let Some(host) = context.handles() {
        if let Some(sink) = host.cast.miplay_sink() {
            sink.request_idr_for(source_ip);
        }
    }
}
/// 窗口绑定的投屏控制适配器。原生窗口和交互层不直接持有协议会话或 PluginHost。
pub(super) struct MirrorWindowControl {
    source_ip: String,
    context: Arc<MirrorSessionContext>,
}

impl MirrorWindowControl {
    pub(super) fn new(source_ip: impl Into<String>, context: Arc<MirrorSessionContext>) -> Self {
        Self {
            source_ip: source_ip.into(),
            context,
        }
    }
    fn phone_screen_geometry(&self, video_rect: [f32; 4]) -> (u32, u32, u32) {
        let (mut w, mut h, screen_id) = self
            .context
            .handles()
            .and_then(|host| host.mirror_cast.screen_config_for_target(&self.source_ip))
            .map(|cfg| {
                let (ew, eh) = cfg.effective_dimensions();
                (ew.max(1), eh.max(1), cfg.screen_id)
            })
            .unwrap_or((1080, 2400, 0));
        let vw = video_rect[2];
        let vh = video_rect[3];
        if (vw > vh && w < h) || (vw < vh && w > h) {
            std::mem::swap(&mut w, &mut h);
        }
        (w, h, screen_id)
    }

    pub(super) fn send_android_command(&self, cmd_type: i32) {
        let (_, _, screen_id) = self.phone_screen_geometry([0.0, 0.0, 720.0, 1600.0]);
        if let Some(host) = self.context.handles() {
            host.mirror_cast.queue_message_for(
                &self.source_ip,
                &MirrorCastMessage::Command(ProtoCommand {
                    screen_id,
                    down: true,
                    command_type: cmd_type,
                }),
            );
            host.mirror_cast.queue_message_for(
                &self.source_ip,
                &MirrorCastMessage::Command(ProtoCommand {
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
            if action == 2 {
                host.mirror_cast.queue_coalesced_finger_move_for(
                    &self.source_ip,
                    screen_id,
                    px,
                    py,
                    0,
                );
            } else {
                host.mirror_cast.queue_message_for(
                    &self.source_ip,
                    &MirrorCastMessage::Finger(ProtoFinger {
                        session_id: 0,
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
                host.mirror_cast.queue_message_for(
                    &self.source_ip,
                    &MirrorCastMessage::Finger(ProtoFinger {
                        session_id: 0,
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
