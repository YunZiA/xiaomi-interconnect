//! 窗口与投屏会话之间的协议控制适配器：屏幕属性、声音、逆向输入、IDR 和会话结束。

use crate::services::mirror::protocol::{
    proto_keyboard, FingerCoord, KeyboardKeyEvent, MirrorCastMessage, MirrorScreenDisplayConfig,
    MirrorScreenKey, ProtoCommand, ProtoFinger, ProtoKeyboard, ScreenControl,
};

use crate::host::lock_policy::LatchMutex;
use crate::services::mirror::{
    protocol::MirrorCastChannelService,
    session::CastSession,
    signaling::MiPlaySignalingService,
    window_ipc::{CornerRadiiSpec, WindowEvent},
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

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
    active_window_ips: Arc<LatchMutex<HashMap<WindowKey, Arc<AtomicBool>>>>,
    /// 新投屏窗口完成就绪登记时唤醒等待方（如锁屏投屏自动解锁前等待窗口先出现）。
    window_open_signal: Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
    ticket: Option<crate::services::mirror::session::MediaTicket>,
}

/// 远端 `--mirror-window` 子进程本地镜像的显示状态。
#[derive(Clone, Debug)]
pub(crate) struct RemoteDisplayState {
    pub(crate) aspect: Option<f32>,
    pub(crate) audio_enabled: bool,
    pub(crate) corner_radii_cfg: Option<CornerRadiiSpec>,
    /// 手机是否处于锁屏态且当前身份允许投屏窗口展示快捷解锁按钮。
    pub(crate) phone_locked: bool,
    /// 当前是否已有跨端解锁请求正在进行中。
    pub(crate) unlock_in_progress: bool,
    /// 宿主请求恢复投屏窗口前台焦点的单调代次。
    pub(crate) focus_generation: u64,
}

/// 宿主侧投屏显示状态快照，供独立渲染子进程低频增量同步。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MirrorDisplayStateSnapshot {
    pub(crate) aspect: Option<f32>,
    pub(crate) audio_enabled: bool,
    pub(crate) corner_radii_cfg: Option<CornerRadiiSpec>,
    pub(crate) phone_locked: bool,
    pub(crate) unlock_in_progress: bool,
    pub(crate) focus_generation: u64,
}

/// 投屏窗口子进程侧与宿主通信的轻量桥接状态。
pub(crate) struct RemoteMirrorBridge {
    state: LatchMutex<RemoteDisplayState>,
    event_tx: std::sync::mpsc::Sender<WindowEvent>,
}

impl RemoteMirrorBridge {
    pub(crate) fn new(
        initial: RemoteDisplayState,
        event_tx: std::sync::mpsc::Sender<WindowEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: LatchMutex::new(initial),
            event_tx,
        })
    }

    pub(crate) fn update_display_state(
        &self,
        aspect: Option<f32>,
        audio_enabled: bool,
        corner_radii_cfg: Option<CornerRadiiSpec>,
        phone_locked: bool,
        unlock_in_progress: bool,
        focus_generation: u64,
    ) {
        self.state.with(|guard| {
            guard.aspect = aspect;
            guard.audio_enabled = audio_enabled;
            guard.corner_radii_cfg = corner_radii_cfg;
            guard.phone_locked = phone_locked;
            guard.unlock_in_progress = unlock_in_progress;
            guard.focus_generation = focus_generation;
        });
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
            self.active_window_ips.with(|windows| {
                windows.insert((trimmed.to_string(), self.screen().cloned()), stop);
            });
            if let Ok(mut rev) = self.window_open_signal.0.lock() {
                *rev = rev.wrapping_add(1).max(1);
                self.window_open_signal.1.notify_all();
            }
        }
    }

    /// 阻塞等待目标设备对应的投屏窗口完成打开登记，避免锁屏自动解锁抢跑在投屏窗建窗之前。
    pub(crate) fn wait_for_window_open(
        &self,
        candidates: &[String],
        timeout: std::time::Duration,
        should_stop: impl Fn() -> bool,
    ) -> bool {
        let matches_open = || {
            self.active_window_ips.with(|windows| {
                if candidates.is_empty() {
                    return !windows.is_empty();
                }
                windows.keys().any(|(ip, screen)| {
                    candidates.iter().any(|c| {
                        let c = c.trim();
                        !c.is_empty()
                            && (ip.eq_ignore_ascii_case(c)
                                || screen
                                    .as_ref()
                                    .is_some_and(|key| key.peer_id.eq_ignore_ascii_case(c)))
                    })
                })
            })
        };
        if matches_open() {
            return true;
        }
        let deadline = std::time::Instant::now() + timeout;
        let Ok(mut rev) = self.window_open_signal.0.lock() else {
            return matches_open();
        };
        loop {
            if matches_open() {
                return true;
            }
            if should_stop() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return matches_open();
            }
            let step = remaining.min(std::time::Duration::from_millis(80));
            let Ok((next_rev, _)) = self.window_open_signal.1.wait_timeout(rev, step) else {
                return matches_open();
            };
            rev = next_rev;
        }
    }

    pub(super) fn unregister_window(&self, source_ip: &str, stop: &Arc<AtomicBool>) -> bool {
        let key = (source_ip.trim().to_string(), self.screen().cloned());
        self.active_window_ips.with(|windows| {
            if !windows
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, stop))
            {
                return false;
            }
            windows.remove(&key);
            true
        })
    }

    /// 返回所属宿主实例的活跃窗口快照，按地址排序以保证快照顺序稳定。
    pub(crate) fn active_window_ips(&self) -> Vec<String> {
        let mut ips: Vec<_> = self
            .active_window_ips
            .with(|windows| windows.keys().map(|(ip, _)| ip.clone()).collect());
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
        control.send_text_input("桌面输入🙂".into());
        let text = service.drain_outbound_for(peer);
        assert_eq!(text.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&text[0]).unwrap(),
            MirrorCastMessage::Keyboard(ProtoKeyboard {
                session_id: 103,
                screen_id: 3,
                is_android_key: false,
                input_type: Some(proto_keyboard::InputType::Text(ref value)),
            }) if value == "桌面输入🙂"
        ));
        control.send_android_key(67, 0);
        let key = service.drain_outbound_for(peer);
        assert_eq!(key.len(), 2);
        assert!(matches!(
            MirrorCastMessage::decode(&key[0]).unwrap(),
            MirrorCastMessage::Keyboard(ProtoKeyboard {
                session_id: 103,
                screen_id: 3,
                is_android_key: true,
                input_type: Some(proto_keyboard::InputType::KeyEvent(KeyboardKeyEvent {
                    code: 67,
                    meta_info: 0,
                    down: true,
                })),
            })
        ));
        assert!(matches!(
            MirrorCastMessage::decode(&key[1]).unwrap(),
            MirrorCastMessage::Keyboard(ProtoKeyboard {
                session_id: 103,
                screen_id: 3,
                is_android_key: true,
                input_type: Some(proto_keyboard::InputType::KeyEvent(KeyboardKeyEvent {
                    code: 67,
                    meta_info: 0,
                    down: false,
                })),
            })
        ));
        control.send_android_key(66, 0);
        let enter = service.drain_outbound_for(peer);
        assert_eq!(enter.len(), 2);
        assert!(matches!(
            MirrorCastMessage::decode(&enter[0]).unwrap(),
            MirrorCastMessage::Keyboard(ProtoKeyboard {
                screen_id: 3,
                is_android_key: true,
                input_type: Some(proto_keyboard::InputType::KeyEvent(KeyboardKeyEvent {
                    code: 66,
                    down: true,
                    ..
                })),
                ..
            })
        ));
        assert!(matches!(
            MirrorCastMessage::decode(&enter[1]).unwrap(),
            MirrorCastMessage::Keyboard(ProtoKeyboard {
                screen_id: 3,
                is_android_key: true,
                input_type: Some(proto_keyboard::InputType::KeyEvent(KeyboardKeyEvent {
                    code: 66,
                    down: false,
                    ..
                })),
                ..
            })
        ));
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

/// 解析当前投屏窗口应使用的物理圆角规格：
/// 1. 优先采用当前屏幕自身上报的非零 `rounded_corner_radius`；
/// 2. 否则继承同设备主屏（`screen_id == 0`）上报的非零圆角；
/// 3. 均无有效上报时返回 `None`，由渲染层统一回退至短边 `8.2%` 手机圆角。
fn resolve_corner_radii_spec(
    context: &MirrorSessionContext,
    source_ip: &str,
) -> Option<CornerRadiiSpec> {
    let host = context.handles()?;
    if let Some(cfg) = context.config(&host.mirror_cast, source_ip) {
        if let Some(rc) = cfg.rounded_corner_radius.filter(|r| r.is_non_zero()) {
            let (ew, eh) = cfg.effective_dimensions();
            return Some(CornerRadiiSpec {
                effective_width: ew,
                effective_height: eh,
                top_left: rc.top_left,
                top_right: rc.top_right,
                bottom_left: rc.bottom_left,
                bottom_right: rc.bottom_right,
            });
        }
    }
    let peer_id = context.screen().map(|key| key.peer_id.as_str());
    let (ew, eh, rc) = host.mirror_cast.device_corner_radii(peer_id, source_ip)?;
    Some(CornerRadiiSpec {
        effective_width: ew,
        effective_height: eh,
        top_left: rc.top_left,
        top_right: rc.top_right,
        bottom_left: rc.bottom_left,
        bottom_right: rc.bottom_right,
    })
}

/// 读取宿主侧当前投屏显示状态快照（宽高比、音频开关、屏幕圆角规格、锁屏态、解锁中状态与焦点恢复代次），供子进程同步使用。
pub(crate) fn snapshot_display_state(
    context: &MirrorSessionContext,
    source_ip: &str,
) -> MirrorDisplayStateSnapshot {
    let backend = MirrorWindowBackend::InProcess(Arc::new(context.clone()));
    MirrorDisplayStateSnapshot {
        aspect: query_protocol_video_aspect(&backend, source_ip),
        audio_enabled: query_mirror_audio_enabled(&backend, source_ip),
        corner_radii_cfg: resolve_corner_radii_spec(context, source_ip),
        phone_locked: query_mirror_phone_locked(&backend, source_ip),
        unlock_in_progress: query_mirror_unlock_in_progress(&backend, source_ip),
        focus_generation: query_mirror_focus_generation(&backend, source_ip),
    }
}

pub(super) fn query_protocol_video_aspect(
    backend: &MirrorWindowBackend,
    source_ip: &str,
) -> Option<f32> {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge.state.with(|guard| guard.aspect);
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

/// 根据当前屏幕或同设备主屏上报的 `rounded_corner_radius` 计算视频区域的四角半径；
/// 主屏与独立应用子屏遵循同一策略：均未上报有效圆角时统一回退至按画面短边 `8.2%` 估算的手机屏幕圆角。
pub(super) fn compute_screen_corner_radii(
    backend: &MirrorWindowBackend,
    source_ip: &str,
    video_w: f32,
    video_h: f32,
) -> [f32; 4] {
    let spec = match backend {
        MirrorWindowBackend::InProcess(context) => resolve_corner_radii_spec(context, source_ip),
        MirrorWindowBackend::Remote(bridge) => bridge.state.with(|guard| guard.corner_radii_cfg),
    };
    if let Some(radii) = spec.and_then(|s| s.scaled_corner_radii(video_w, video_h)) {
        return radii;
    }
    let fallback_r = (video_w.min(video_h) * 0.082).clamp(20.0, 74.0);
    [fallback_r; 4]
}

/// 查询当前投屏源是否启用了电脑端播放声音（默认 `true`）。
pub(super) fn query_mirror_audio_enabled(backend: &MirrorWindowBackend, source_ip: &str) -> bool {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge.state.with(|guard| guard.audio_enabled);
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

/// 查询当前投屏窗口是否应显示快捷解锁按钮（手机处于锁屏态且本机身份支持跨端解锁）。
pub(super) fn query_mirror_phone_locked(backend: &MirrorWindowBackend, source_ip: &str) -> bool {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge.state.with(|guard| guard.phone_locked);
        }
    };
    let Some(host) = context.handles() else {
        return false;
    };
    let target = context
        .screen()
        .map(|key| key.peer_id.as_str())
        .unwrap_or(source_ip);
    host.mirror_cast.can_quick_unlock_for(target)
}

/// 查询当前投屏设备是否已有进行中的跨端解锁请求。
pub(super) fn query_mirror_unlock_in_progress(
    backend: &MirrorWindowBackend,
    source_ip: &str,
) -> bool {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge.state.with(|guard| guard.unlock_in_progress);
        }
    };
    let Some(host) = context.handles() else {
        return false;
    };
    let target = context
        .screen()
        .map(|key| key.peer_id.as_str())
        .unwrap_or(source_ip);
    host.mirror_cast.is_unlock_in_progress_for(target)
}

/// 查询宿主下发给当前投屏窗口的焦点恢复代次（`0` 表示尚未请求恢复）。
pub(super) fn query_mirror_focus_generation(backend: &MirrorWindowBackend, source_ip: &str) -> u64 {
    let context = match backend {
        MirrorWindowBackend::InProcess(ctx) => ctx,
        MirrorWindowBackend::Remote(bridge) => {
            return bridge.state.with(|guard| guard.focus_generation);
        }
    };
    let Some(host) = context.handles() else {
        return 0;
    };
    let target = context
        .screen()
        .map(|key| key.peer_id.as_str())
        .unwrap_or(source_ip);
    host.mirror_cast.window_focus_generation_for(target)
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
    tr!(common::screen_mirroring).to_string()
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
    pending_move: LatchMutex<Option<interconnect_core::sdk::DeliveryReceipt>>,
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
            .unwrap_or((1080, 2400, context.screen().map_or(0, |key| key.screen_id)));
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
                    if let Some(previous) = self.pending_move.with(|slot| slot.take()) {
                        if moving {
                            previous.cancel_queued();
                        }
                    }
                    let receipt = service.send_screen_input(key, message);
                    if moving {
                        self.pending_move.with(|slot| *slot = receipt);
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

    pub(crate) fn send_text_input(&self, text: String) {
        if text.is_empty() {
            return;
        }
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::TextInput { text });
            }
            MirrorWindowBackend::InProcess(context) => {
                if let Some(host) = context.handles() {
                    let screen = context.screen();
                    let screen_id = screen.map_or_else(
                        || self.phone_screen_geometry([0.0, 0.0, 720.0, 1600.0]).2,
                        |key| key.screen_id,
                    );
                    self.send_input(
                        &host.mirror_cast,
                        MirrorCastMessage::Keyboard(ProtoKeyboard {
                            session_id: screen.map_or(0, |key| key.session_id),
                            screen_id,
                            is_android_key: false,
                            input_type: Some(proto_keyboard::InputType::Text(text)),
                        }),
                    );
                    let _ = host.flush_outbound();
                }
            }
        }
    }

    pub(crate) fn send_android_key(&self, code: u32, meta_info: u32) {
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::AndroidKey { code, meta_info });
            }
            MirrorWindowBackend::InProcess(context) => {
                if let Some(host) = context.handles() {
                    let screen = context.screen();
                    let screen_id = screen.map_or_else(
                        || self.phone_screen_geometry([0.0, 0.0, 720.0, 1600.0]).2,
                        |key| key.screen_id,
                    );
                    for down in [true, false] {
                        self.send_input(
                            &host.mirror_cast,
                            MirrorCastMessage::Keyboard(ProtoKeyboard {
                                session_id: screen.map_or(0, |key| key.session_id),
                                screen_id,
                                is_android_key: true,
                                input_type: Some(proto_keyboard::InputType::KeyEvent(
                                    KeyboardKeyEvent {
                                        code,
                                        meta_info,
                                        down,
                                    },
                                )),
                            }),
                        );
                    }
                    let _ = host.flush_outbound();
                }
            }
        }
    }

    pub(crate) fn request_idr_keyframe(&self) {
        request_idr_keyframe_for(&self.backend, &self.source_ip);
    }

    /// 当前投屏窗口是否应展示快捷解锁按钮（手机处于锁屏态且本机身份支持解锁）。
    pub(crate) fn phone_locked(&self) -> bool {
        query_mirror_phone_locked(&self.backend, &self.source_ip)
    }

    /// 从投屏窗口快捷解锁按钮发起跨端解锁请求（非阻塞，宿主派发至后台线程）。
    pub(crate) fn request_phone_unlock(&self) {
        match &self.backend {
            MirrorWindowBackend::Remote(bridge) => {
                bridge.send_event(WindowEvent::UnlockPhone);
            }
            MirrorWindowBackend::InProcess(context) => {
                if let Some(host) = context.handles() {
                    let target = context
                        .screen()
                        .map(|key| key.peer_id.as_str())
                        .unwrap_or(&self.source_ip);
                    host.mirror_cast
                        .trigger_unlock(target, "mirror_window_button");
                }
            }
        }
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
                    if action == 2 && context.screen().is_none_or(|k| k.signaling_lease.is_none()) {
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
        WindowEvent::TextInput { text } => control.send_text_input(text),
        WindowEvent::AndroidKey { code, meta_info } => control.send_android_key(code, meta_info),
        WindowEvent::RequestIdr => control.request_idr_keyframe(),
        WindowEvent::ToggleAudio => control.toggle_audio_routing(),
        WindowEvent::UnlockPhone => control.request_phone_unlock(),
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
        screen_config, ProtoScreenConfigurationChanged, ScreenCornerRect,
    };

    #[test]
    fn remote_screen_uses_explicit_radii_or_falls_back_to_phone_corners() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let unspec = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: Some(9.0 / 20.0),
                audio_enabled: false,
                corner_radii_cfg: None,
                phone_locked: false,
                unlock_in_progress: false,
                focus_generation: 0,
            },
            tx.clone(),
        ));
        let expected_fallback = (600.0_f32.min(1300.0) * 0.082).clamp(20.0, 74.0);
        assert_eq!(
            compute_screen_corner_radii(&unspec, "192.0.2.10", 600.0, 1300.0),
            [expected_fallback; 4]
        );

        let all_zero = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: Some(9.0 / 20.0),
                audio_enabled: true,
                corner_radii_cfg: Some(CornerRadiiSpec {
                    effective_width: 1200,
                    effective_height: 2400,
                    top_left: 0,
                    top_right: 0,
                    bottom_left: 0,
                    bottom_right: 0,
                }),
                phone_locked: false,
                unlock_in_progress: false,
                focus_generation: 0,
            },
            tx.clone(),
        ));
        assert_eq!(
            compute_screen_corner_radii(&all_zero, "192.0.2.10", 600.0, 1300.0),
            [expected_fallback; 4]
        );

        let explicit = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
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
                phone_locked: false,
                unlock_in_progress: false,
                focus_generation: 0,
            },
            tx,
        ));
        assert_eq!(
            compute_screen_corner_radii(&explicit, "192.0.2.10", 600.0, 1200.0),
            [20.0; 4]
        );
    }

    #[test]
    fn subscreen_inherits_same_device_main_screen_corner_radii_even_after_main_closes() {
        let cast = Arc::new(CastSession::new());
        let mirror_cast = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let signaling = Arc::new(MiPlaySignalingService::new(0x1234, "AABBCCDDEEFF"));
        let peer = "FIXTURE_PHONE_A";
        mirror_cast.set_peer_ip(peer, "192.0.2.20");

        let main_rc = ScreenCornerRect {
            top_left: 120,
            top_right: 120,
            bottom_left: 120,
            bottom_right: 120,
        };
        mirror_cast
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 0,
                        session_id: 100,
                        port: 7236,
                        width: 1200,
                        height: 2400,
                        configuration: screen_config::ON_CREATE,
                        rounded_corner_radius: Some(main_rc),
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
                        width: 1200,
                        height: 2400,
                        configuration: screen_config::ON_CREATE,
                        rounded_corner_radius: None,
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
                        screen_id: 2,
                        session_id: 102,
                        port: 7238,
                        width: 1200,
                        height: 2400,
                        configuration: screen_config::ON_CREATE,
                        rounded_corner_radius: Some(ScreenCornerRect {
                            top_left: 0,
                            top_right: 0,
                            bottom_left: 0,
                            bottom_right: 0,
                        }),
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
                        screen_id: 3,
                        session_id: 103,
                        port: 7239,
                        width: 1200,
                        height: 2400,
                        configuration: screen_config::ON_CREATE,
                        rounded_corner_radius: Some(ScreenCornerRect {
                            top_left: 40,
                            top_right: 40,
                            bottom_left: 40,
                            bottom_right: 40,
                        }),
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

        let make_ctx = |screen_id: u32, port: u16| {
            let key =
                MirrorScreenKey::new(peer, &mirror_cast.screen_config(peer, screen_id).unwrap());
            let ticket = cast.fixture_screen(key, port);
            base_ctx.for_media(Some(ticket))
        };

        let sub1_ctx = make_ctx(1, 7237);
        let sub2_ctx = make_ctx(2, 7238);
        let sub3_ctx = make_ctx(3, 7239);

        // 未上报圆角与全 0 圆角的子屏均应继承主屏 120px 圆角，在 600x1200 显示区等比缩放为 60px。
        for ctx in [&sub1_ctx, &sub2_ctx] {
            assert_eq!(
                compute_screen_corner_radii(
                    &MirrorWindowBackend::InProcess(Arc::clone(ctx)),
                    "192.0.2.20",
                    600.0,
                    1200.0,
                ),
                [60.0; 4]
            );
            let snap = snapshot_display_state(ctx, "192.0.2.20");
            let (tx, _rx) = std::sync::mpsc::channel();
            let remote = MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
                RemoteDisplayState {
                    aspect: snap.aspect,
                    audio_enabled: snap.audio_enabled,
                    corner_radii_cfg: snap.corner_radii_cfg,
                    phone_locked: snap.phone_locked,
                    unlock_in_progress: snap.unlock_in_progress,
                    focus_generation: snap.focus_generation,
                },
                tx,
            ));
            assert_eq!(
                compute_screen_corner_radii(&remote, "192.0.2.20", 600.0, 1200.0),
                [60.0; 4]
            );
        }

        // 自身上报了非零圆角的子屏优先使用自身配置（40px -> 20px）。
        assert_eq!(
            compute_screen_corner_radii(
                &MirrorWindowBackend::InProcess(Arc::clone(&sub3_ctx)),
                "192.0.2.20",
                600.0,
                1200.0,
            ),
            [20.0; 4]
        );

        // 关闭主屏（ON_HIDE）后，同设备子屏仍继续继承缓存的设备主屏圆角。
        mirror_cast
            .handle_message(
                peer,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 0,
                        session_id: 100,
                        configuration: screen_config::ON_HIDE,
                        ..Default::default()
                    },
                )),
            )
            .unwrap();
        assert!(mirror_cast.screen_config(peer, 0).is_none());
        assert_eq!(
            compute_screen_corner_radii(
                &MirrorWindowBackend::InProcess(sub1_ctx),
                "192.0.2.20",
                600.0,
                1200.0,
            ),
            [60.0; 4]
        );
    }

    #[test]
    fn subscreen_without_device_corner_radii_falls_back_to_main_screen_ratio_and_isolates_peers() {
        let cast = Arc::new(CastSession::new());
        let mirror_cast = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let signaling = Arc::new(MiPlaySignalingService::new(0x1234, "AABBCCDDEEFF"));

        let peer_a = "FIXTURE_PHONE_A";
        let peer_b = "FIXTURE_PHONE_B";
        mirror_cast.set_peer_ip(peer_a, "192.0.2.21");
        mirror_cast.set_peer_ip(peer_b, "192.0.2.22");

        mirror_cast
            .handle_message(
                peer_a,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 0,
                        session_id: 200,
                        port: 7236,
                        width: 1200,
                        height: 2400,
                        configuration: screen_config::ON_CREATE,
                        rounded_corner_radius: Some(ScreenCornerRect {
                            top_left: 120,
                            top_right: 120,
                            bottom_left: 120,
                            bottom_right: 120,
                        }),
                        ..Default::default()
                    },
                )),
            )
            .unwrap();
        mirror_cast
            .handle_message(
                peer_b,
                MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        screen_id: 1,
                        session_id: 201,
                        port: 7237,
                        width: 1220,
                        height: 2656,
                        configuration: screen_config::ON_CREATE,
                        rounded_corner_radius: None,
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
        let sub_b_key =
            MirrorScreenKey::new(peer_b, &mirror_cast.screen_config(peer_b, 1).unwrap());
        let sub_b_ctx = base_ctx.for_media(Some(cast.fixture_screen(sub_b_key, 7237)));

        let expected_fallback = (600.0_f32.min(1300.0) * 0.082).clamp(20.0, 74.0);
        assert_eq!(
            compute_screen_corner_radii(
                &MirrorWindowBackend::InProcess(Arc::clone(&sub_b_ctx)),
                "192.0.2.22",
                600.0,
                1300.0,
            ),
            [expected_fallback; 4]
        );
        let snap = snapshot_display_state(&sub_b_ctx, "192.0.2.22");
        assert_eq!(snap.corner_radii_cfg, None);
    }

    #[test]
    fn phone_locked_state_syncs_in_snapshot_and_unlock_event_dispatches_callback() {
        use crate::services::mirror::protocol::{
            proto_simple_event, MirrorCastMessage, ProtoValueChanged,
        };
        let cast = Arc::new(CastSession::new());
        let mirror_cast = Arc::new(MirrorCastChannelService::new("FIXTURE_PC", "测试电脑"));
        let signaling = Arc::new(MiPlaySignalingService::new(0x1234, "AABBCCDDEEFF"));
        let peer = "FIXTURE_PHONE_LOCK";
        mirror_cast.set_peer_ip(peer, "192.0.2.30");

        let triggered = Arc::new(std::sync::Mutex::new(Vec::<(String, &'static str)>::new()));
        let capture = Arc::clone(&triggered);
        mirror_cast.set_unlock_request_callback(Arc::new(move |peer_id, source| {
            capture.lock().unwrap().push((peer_id.to_owned(), source));
        }));

        mirror_cast
            .handle_message(
                peer,
                MirrorCastMessage::ValueChanged(ProtoValueChanged {
                    value_type: ProtoValueChanged::VALUE_TYPE_KEYGUARD_LOCK,
                    screen_id: 0,
                    value: Some(proto_simple_event::Value::VBool(true)),
                    ack: false,
                    is_sub_screen: false,
                }),
            )
            .unwrap();

        let ctx = Arc::new(MirrorSessionContext {
            cast: Arc::downgrade(&cast),
            mirror_cast: Arc::downgrade(&mirror_cast),
            signaling: Arc::downgrade(&signaling),
            ..Default::default()
        });
        let snap = snapshot_display_state(&ctx, "192.0.2.30");
        assert!(snap.phone_locked);
        assert!(!snap.unlock_in_progress);
        assert_eq!(snap.focus_generation, 0);

        mirror_cast.request_window_focus_for(peer);
        let snap_after = snapshot_display_state(&ctx, "192.0.2.30");
        assert_eq!(snap_after.focus_generation, 1);

        let control = MirrorWindowControl::new("192.0.2.30", MirrorWindowBackend::from(ctx));
        assert!(control.phone_locked());
        dispatch_remote_window_event(&control, WindowEvent::UnlockPhone);
        assert_eq!(
            triggered.lock().unwrap().as_slice(),
            &[("192.0.2.30".to_string(), "mirror_window_button")]
        );
    }

    #[test]
    fn wait_for_window_open_wakes_immediately_on_registration() {
        let ctx = Arc::new(MirrorSessionContext::default());
        let ctx_bg = Arc::clone(&ctx);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            ctx_bg.register_window_open("192.0.2.44", stop_bg);
        });

        let start = std::time::Instant::now();
        let opened = ctx.wait_for_window_open(
            &["192.0.2.44".to_string()],
            std::time::Duration::from_millis(500),
            || false,
        );
        handle.join().unwrap();
        assert!(opened);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(300),
            "窗口登记后应立即唤醒等待方"
        );
    }
}
