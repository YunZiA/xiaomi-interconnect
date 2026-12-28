//! 窗口与投屏会话之间的协议控制适配器：屏幕属性、声音、逆向输入、IDR 和会话结束。

use crate::services::mirror::protocol::{
    FingerCoord, MirrorCastMessage, MirrorScreenDisplayConfig, MirrorScreenKey, ProtoCommand,
    ProtoFinger, ScreenControl,
};

use crate::services::mirror::{
    protocol::MirrorCastChannelService, session::CastSession, signaling::MiPlaySignalingService,
    window_ipc::{CornerRadiiSpec, WindowEvent},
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
    /// 生产后台开启后优先经独立 `--mirror-window` 子进程渲染与解码，避免后台初始化 GPU/硬解驱动。
    pub(crate) prefer_subprocess: bool,
    // 仅统计本次宿主装配实例中真正打开的原生投屏窗口。
    active_window_ips: Arc<RwLock<HashMap<WindowKey, Arc<AtomicBool>>>>,
    ticket: Option<crate::services::mirror::session::MediaTicket>,
}

/// 远端 `--mirror-window` 子进程本地镜像的显示状态。
#[derive(Clone, Debug)]
pub(crate) struct RemoteDisplayState {
    pub(crate) aspect: Option<f32>,
    pub(crate) audio_enabled: bool,
    pub(crate) corner_radii_cfg: Option<CornerRadiiSpec>,
    pub(crate) is_subscreen: bool,
}

/// 投屏窗口子进程侧与宿主通信的轻量桥接状态。
pub(crate) struct RemoteMirrorBridge {
    state: RwLock<RemoteDisplayState>,
    event_tx: std::sync::mpsc::Sender<WindowEvent>,
}

impl RemoteMirrorBridge {
    pub(crate) fn new(
        initial: RemoteDisplayState,
        event_tx: std::sync::mpsc::Sender<WindowEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(initial),
            event_tx,
        })
    }

    pub(crate) fn update_display_state(
        &self,
        aspect: Option<f32>,
        audio_enabled: bool,
        corner_radii_cfg: Option<CornerRadiiSpec>,
        is_subscreen: bool,
    ) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.aspect = aspect;
        guard.audio_enabled = audio_enabled;
        guard.corner_radii_cfg = corner_radii_cfg;
        guard.is_subscreen = is_subscreen;
    }

    pub(crate) fn send_event(&self, event: WindowEvent) {
        let _ = self.event_tx.send(event);
    }
}

/// 窗口层统一后端接缝：同时支持单测进程内模式与生产 `--mirror-window` 子进程模式。
#[derive(Clone)]
pub(crate) enum MirrorWindowBackend {
    InProcess(Arc<MirrorSessionContext>),
    Remote(Arc<RemoteMirrorBridge>),
}

impl Default for MirrorWindowBackend {
    fn default() -> Self {
        Self::InProcess(Arc::new(MirrorSessionContext::default()))
    }
}

impl From<Arc<MirrorSessionContext>> for MirrorWindowBackend {
    fn from(context: Arc<MirrorSessionContext>) -> Self {
        Self::InProcess(context)
    }
}

impl MirrorWindowBackend {
    pub(super) fn register_window_open(&self, source_ip: &str, stop: Arc<AtomicBool>) {
        if let Self::InProcess(context) = self {
            context.register_window_open(source_ip, stop);
        }
    }

    pub(super) fn unregister_window(&self, source_ip: &str, stop: &Arc<AtomicBool>) -> bool {
        match self {
            Self::InProcess(context) => context.unregister_window(source_ip, stop),
            Self::Remote(_) => false,
        }
    }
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

    pub(crate) fn with_subprocess_window(mut self, enabled: bool) -> Self {
        self.prefer_subprocess = enabled;
        self
    }

    pub(crate) fn register_window_open(&self, source_ip: &str, stop: Arc<AtomicBool>) {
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
        let control = MirrorWindowControl::new(ip, app.clone().into());
        assert_eq!(
            control.phone_screen_geometry([0., 0., 90., 120.]),
            (900, 1200, 3)
        );
        control.send_android_command(command_type::HOME);
        let commands = service.drain_outbound_for(peer);
        assert_eq!(commands.len(), 2);
        assert!(commands.iter().all(|b|matches!(MirrorCastMessage::decode(b).unwrap(),MirrorCastMessage::Command(c) if c.screen_id==3)));
        control.toggle_audio_routing();
        assert!(!query_mirror_audio_enabled(&app.clone().into(), ip));
        assert!(query_mirror_audio_enabled(&main.clone().into(), ip));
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

/// 判断当前投屏会话上下文是否指向独立应用子屏（`screen_id > 0`）。
fn context_is_subscreen(context: &MirrorSessionContext, source_ip: &str) -> bool {
    if context
        .ticket
        .as_ref()
        .and_then(|ticket| ticket.screen())
        .is_some_and(|key| key.screen_id > 0)
    {
        return true;
    }
    context
        .handles()
        .and_then(|host| context.config(&host.mirror_cast, source_ip))
        .is_some_and(|cfg| cfg.screen_id > 0)
}

/// 读取宿主侧当前投屏显示状态快照（宽高比、音频开关、屏幕圆角规格、是否为应用子屏），供子进程同步使用。
pub(crate) fn snapshot_display_state(
    context: &MirrorSessionContext,
    source_ip: &str,
) -> (Option<f32>, bool, Option<CornerRadiiSpec>, bool) {
    let backend = MirrorWindowBackend::InProcess(Arc::new(context.clone()));
    let aspect = query_protocol_video_aspect(&backend, source_ip);
    let audio_enabled = query_mirror_audio_enabled(&backend, source_ip);
    let corner_radii_cfg = context
        .handles()
        .and_then(|host| context.config(&host.mirror_cast, source_ip))
        .and_then(|cfg| {
            let rc = cfg.rounded_corner_radius?;
            let (ew, eh) = cfg.effective_dimensions();
            Some(CornerRadiiSpec {
                effective_width: ew,
                effective_height: eh,
                top_left: rc.top_left,
                top_right: rc.top_right,
                bottom_left: rc.bottom_left,
                bottom_right: rc.bottom_right,
            })
        });
    let is_subscreen = context_is_subscreen(context, source_ip);
    (aspect, audio_enabled, corner_radii_cfg, is_subscreen)
}

pub(super) fn query_protocol_video_aspect(
    backend: &MirrorWindowBackend,
    source_ip: &str,
) -> Option<f32> {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .aspect;
        }
    };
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
/// 独立应用子屏（`screen_id > 0`）未显式上报圆角时返回 `[0.0; 4]` 避免裁切内容，
/// 主屏（`screen_id == 0`）未上报或尚未建立 `mirror:cast` 会话时回退至按画面短边 `8.2%` 估算的手机屏幕圆角。
pub(super) fn compute_screen_corner_radii(
    backend: &MirrorWindowBackend,
    source_ip: &str,
    video_w: f32,
    video_h: f32,
) -> [f32; 4] {
    match backend {
        MirrorWindowBackend::InProcess(context) => {
            if let Some(host) = context.handles() {
                if let Some(cfg) = context.config(&host.mirror_cast, source_ip) {
                    if let Some(radii) = cfg.scaled_corner_radii(video_w, video_h) {
                        return radii;
                    }
                }
            }
            if context_is_subscreen(context, source_ip) {
                return [0.0; 4];
            }
        }
        MirrorWindowBackend::Remote(bridge) => {
            let (spec, is_subscreen) = {
                let guard = bridge
                    .state
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (guard.corner_radii_cfg, guard.is_subscreen)
            };
            if let Some(radii) = spec.and_then(|s| s.scaled_corner_radii(video_w, video_h)) {
                return radii;
            }
            if is_subscreen {
                return [0.0; 4];
            }
        }
    }
    let fallback_r = (video_w.min(video_h) * 0.082).clamp(20.0, 74.0);
    [fallback_r; 4]
}

/// 查询当前投屏源是否启用了电脑端播放声音（默认 `true`）。
pub(super) fn query_mirror_audio_enabled(backend: &MirrorWindowBackend, source_ip: &str) -> bool {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .audio_enabled;
        }
    };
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
    crate::i18n::tr("镜像投屏", "Screen Mirroring").to_string()
}

pub(super) fn close_session(backend: &MirrorWindowBackend, trimmed: &str, stop: &Arc<AtomicBool>) {
    match backend {
        MirrorWindowBackend::InProcess(context) => {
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
        MirrorWindowBackend::Remote(bridge) => {
            bridge.send_event(WindowEvent::Closed);
        }
    }
}

pub(crate) fn request_idr_keyframe_for(backend: &MirrorWindowBackend, source_ip: &str) {
    match backend {
        MirrorWindowBackend::InProcess(context) => {
            if let Some(host) = context.handles() {
                if let Some(ticket) = context.ticket.as_ref().filter(|t| t.screen().is_some()) {
                    host.cast
                        .control_window(ticket, &host.mirror_cast, ScreenControl::RequestIdr);
                } else if let Some(sink) = host.cast.miplay_sink() {
                    sink.request_idr_for(source_ip);
                }
            }
        }
        MirrorWindowBackend::Remote(bridge) => {
            bridge.send_event(WindowEvent::RequestIdr);
        }
    }
}

/// 窗口绑定的投屏控制适配器。原生窗口和交互层不直接持有协议会话或 PluginHost。
pub(crate) struct MirrorWindowControl {
    pending_move: std::sync::Mutex<Option<interconnect_core::sdk::DeliveryReceipt>>,
    source_ip: String,
    backend: MirrorWindowBackend,
}

impl MirrorWindowControl {
    pub(crate) fn new(source_ip: impl Into<String>, backend: MirrorWindowBackend) -> Self {
        let resolved_source = match &backend {
            MirrorWindowBackend::InProcess(context) => context
                .screen()
                .map(|key| key.peer_id.clone())
                .unwrap_or_else(|| source_ip.into()),
            MirrorWindowBackend::Remote(_) => source_ip.into(),
        };
        Self {
            pending_move: Default::default(),
            source_ip: resolved_source,
            backend,
        }
    }

    fn in_process_context(&self) -> Option<&Arc<MirrorSessionContext>> {
        match &self.backend {
            MirrorWindowBackend::InProcess(ctx) => Some(ctx),
            MirrorWindowBackend::Remote(_) => None,
        }
    }

    fn phone_screen_geometry(&self, video_rect: [f32; 4]) -> (u32, u32, u32) {
        let Some(context) = self.in_process_context() else {
            return (1080, 2400, 0);
        };
        let (mut w, mut h, screen_id) = context
            .handles()
            .and_then(|host| context.config(&host.mirror_cast, &self.source_ip))
            .map(|cfg| {
                let (ew, eh) = cfg.effective_dimensions();
                (ew.max(1), eh.max(1), cfg.screen_id)
            })
            .unwrap_or((
                1080,
                2400,
                context.screen().map_or(0, |key| key.screen_id),
            ));
        let vw = video_rect[2];
        let vh = video_rect[3];
        if (vw > vh && w < h) || (vw < vh && w > h) {
            std::mem::swap(&mut w, &mut h);
        }
        (w, h, screen_id)
    }

    fn send_input(&self, service: &MirrorCastChannelService, message: MirrorCastMessage) {
        if let Some(context) = self.in_process_context() {
            if let Some(key) = context.screen() {
                if key.signaling_lease.is_some() {
                    // 只合并本窗口连续且尚未被领取的拖动，按下和抬起保留顺序。
                    let moving = matches!(&message, MirrorCastMessage::Finger(f) if f.action == 2);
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
        }
        service.queue_message_for(&self.source_ip, &message);
    }

    pub(crate) fn send_android_command(&self, cmd_type: i32) {
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::AndroidCommand { cmd_type });
            }
            MirrorWindowBackend::InProcess(context) => {
                if let Some(host) = context.handles() {
                    if let Some(ticket) = context.ticket.as_ref().filter(|t| t.screen().is_some()) {
                        if host
                            .cast
                            .control_window(
                                ticket,
                                &host.mirror_cast,
                                ScreenControl::Navigate(cmd_type),
                            )
                            .is_some()
                        {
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
        }
    }

    pub(crate) fn request_idr_keyframe(&self) {
        request_idr_keyframe_for(&self.backend, &self.source_ip);
    }

    pub(crate) fn toggle_audio_routing(&self) {
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::ToggleAudio);
            }
            MirrorWindowBackend::InProcess(context) => {
                if let Some(host) = context.handles() {
                    let current = query_mirror_audio_enabled(&self.backend, &self.source_ip);
                    let next = !current;
                    if let Some(ticket) = context.ticket.as_ref().filter(|t| t.screen().is_some()) {
                        if host
                            .cast
                            .control_window(ticket, &host.mirror_cast, ScreenControl::Audio(next))
                            .is_some()
                        {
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

    pub(crate) fn send_finger_event(&self, action: i32, x: f32, y: f32, video_rect: [f32; 4]) {
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::Finger {
                    action,
                    x,
                    y,
                    video_rect,
                });
            }
            MirrorWindowBackend::InProcess(context) => {
                let (px, py, screen_id) = self.map_to_phone_coords(x, y, video_rect);

                if let Some(host) = context.handles() {
                    if action == 2
                        && context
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
                                session_id: context.screen().map_or(0, |k| k.session_id),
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
        }
    }

    pub(crate) fn send_scroll_swipe(&self, x: f32, y: f32, scroll_up: bool, video_rect: [f32; 4]) {
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::ScrollSwipe {
                    x,
                    y,
                    scroll_up,
                    video_rect,
                });
            }
            MirrorWindowBackend::InProcess(context) => {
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

                if let Some(host) = context.handles() {
                    for (step, act) in [(0, 0), (1, 2), (2, 2), (3, 1)] {
                        let sy = (py + (dy * step) / 3).clamp(0, (phone_h as i32) - 1);
                        self.send_input(
                            &host.mirror_cast,
                            MirrorCastMessage::Finger(ProtoFinger {
                                session_id: context.screen().map_or(0, |k| k.session_id),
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
    }
}

/// 宿主侧将子进程传回的反控事件统一委托给 [`MirrorWindowControl`] 执行。
pub(crate) fn dispatch_remote_window_event(control: &MirrorWindowControl, event: WindowEvent) {
    match event {
        WindowEvent::Finger {
            action,
            x,
            y,
            video_rect,
        } => control.send_finger_event(action, x, y, video_rect),
        WindowEvent::ScrollSwipe {
            x,
            y,
            scroll_up,
            video_rect,
        } => control.send_scroll_swipe(x, y, scroll_up, video_rect),
        WindowEvent::AndroidCommand { cmd_type } => control.send_android_command(cmd_type),
        WindowEvent::RequestIdr => control.request_idr_keyframe(),
        WindowEvent::ToggleAudio => control.toggle_audio_routing(),
        WindowEvent::Hello { .. }
        | WindowEvent::Ready
        | WindowEvent::Failed { .. }
        | WindowEvent::Closed => {}
    }
}

#[cfg(test)]
mod corner_radii_tests {
    use super::*;
    use crate::services::mirror::protocol::{
        ProtoScreenConfigurationChanged, screen_config,
    };

    #[test]
    fn remote_subscreen_without_explicit_radius_uses_square_corners() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let subscreen = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: Some(1.5),
                audio_enabled: false,
                corner_radii_cfg: None,
                is_subscreen: true,
            },
            tx.clone(),
        ));
        assert_eq!(
            compute_screen_corner_radii(&subscreen, "192.0.2.10", 1200.0, 800.0),
            [0.0; 4]
        );

        let main_screen = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: Some(9.0 / 20.0),
                audio_enabled: true,
                corner_radii_cfg: None,
                is_subscreen: false,
            },
            tx.clone(),
        ));
        let main_radii = compute_screen_corner_radii(&main_screen, "192.0.2.10", 600.0, 1300.0);
        assert!(main_radii.iter().all(|&r| r >= 20.0 && r <= 74.0));

        let explicit_subscreen = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: Some(9.0 / 20.0),
                audio_enabled: false,
                corner_radii_cfg: Some(CornerRadiiSpec {
                    effective_width: 1200,
                    effective_height: 2400,
                    top_left: 40,
                    top_right: 40,
                    bottom_left: 40,
                    bottom_right: 40,
                }),
                is_subscreen: true,
            },
            tx,
        ));
        assert_eq!(
            compute_screen_corner_radii(&explicit_subscreen, "192.0.2.10", 600.0, 1200.0),
            [20.0; 4]
        );
    }

    #[test]
    fn in_process_subscreen_without_explicit_radius_uses_square_corners() {
        let cast = Arc::new(CastSession::new());
        let mirror_cast = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let signaling = Arc::new(MiPlaySignalingService::new(0x1234, "AABBCCDDEEFF"));
        let peer = "FIXTURE_PHONE";
        mirror_cast.set_peer_ip(peer, "192.0.2.20");

        mirror_cast
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 0,
                        session_id: 100,
                        port: 7236,
                        width: 1220,
                        height: 2656,
                        configuration: screen_config::ON_CREATE,
                        ..Default::default()
                    },
                )),
            )
            .unwrap();
        mirror_cast
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 1,
                        session_id: 101,
                        port: 7237,
                        width: 1220,
                        height: 2656,
                        configuration: screen_config::ON_CREATE,
                        ..Default::default()
                    },
                )),
            )
            .unwrap();

        let base_ctx = MirrorSessionContext {
            cast: Arc::downgrade(&cast),
            mirror_cast: Arc::downgrade(&mirror_cast),
            signaling: Arc::downgrade(&signaling),
            ..Default::default()
        };

        let main_key = MirrorScreenKey::new(peer, &mirror_cast.screen_config(peer, 0).unwrap());
        let main_ticket = cast.fixture_screen(main_key, 7236);
        let main_ctx = base_ctx.for_media(Some(main_ticket));
        let main_radii = compute_screen_corner_radii(
            &MirrorWindowBackend::InProcess(main_ctx),
            "192.0.2.20",
            600.0,
            1300.0,
        );
        assert!(main_radii.iter().all(|&r| r >= 20.0 && r <= 74.0));

        let sub_key = MirrorScreenKey::new(peer, &mirror_cast.screen_config(peer, 1).unwrap());
        let sub_ticket = cast.fixture_screen(sub_key, 7237);
        let sub_ctx = base_ctx.for_media(Some(sub_ticket));
        assert_eq!(
            compute_screen_corner_radii(
                &MirrorWindowBackend::InProcess(sub_ctx),
                "192.0.2.20",
                600.0,
                1300.0,
            ),
            [0.0; 4]
        );
    }
}
