//! 手机发送应用的预备阶段由设备信令租约持有。建屏后交给屏幕操作管理鉴权、连接和播放。
use super::*;
use interconnect_core::sdk::ChannelLeaseKey;
use std::time::{Duration, Instant};

/// MirrorOS3 CapabilitiesOuterClass，握手副本不更新窗口能力。
#[derive(Clone, PartialEq, Message)]
pub(super) struct Capabilities {
    #[prost(map = "string,string", tag = "1")]
    pub capabilities: HashMap<String, String>,
    #[prost(bool, tag = "2")]
    pub is_handshake: bool,
}

/// MirrorOS3 的 RequestAppScreenOuterClass。显式窗口请求不携带任务或预备会话编号。
#[derive(Clone, PartialEq, Message)]
pub struct ProtoRequestAppScreen {
    /// 0 为手机全屏，1 为平行窗口，2 为普通窗口。
    #[prost(int32, tag = "1")]
    pub window_type: i32,
    /// 0 横向，1 纵向。
    #[prost(int32, tag = "2")]
    pub orientation: i32,
    /// 0 请求打开，1 请求调整尺寸。
    #[prost(int32, tag = "3")]
    pub request_type: i32,
    #[prost(string, tag = "4")]
    pub package_name: String,
    #[prost(uint32, tag = "5")]
    pub screen_width: u32,
    #[prost(uint32, tag = "6")]
    pub screen_height: u32,
    #[prost(uint32, tag = "7")]
    pub screen_id: u32,
    #[prost(uint32, tag = "8")]
    pub screen_density: u32,
    #[prost(uint32, tag = "9")]
    pub screen_from: u32,
    #[prost(uint32, tag = "10")]
    pub activity_mode: u32,
    #[prost(uint32, tag = "11")]
    pub screen_density_pad: u32,
}

impl ProtoRequestAppScreen {
    /// 构造桌面点击手机「最近应用」后向 `com.xiaomi.mirror:cast` 发送的应用建屏请求（`msg_type = 62`）。
    ///
    /// 对齐已实机验证的应用流转建屏参数：`window_type = 2`（`WINDOW`）、`orientation = 1`（`VERTICAL`）、
    /// `request_type = 0`（`OPEN`），宽高密度及 `screen_id` 为 0 由手机按应用原生竖屏比例分配
    /// （真正横屏应用/游戏仍可由手机通过 `SIZE_CHANGED` 自主切换横屏）；
    /// 对端 `cast` 能力位支持 `screen_from` 时携带 `RECENT_TASK_LIST_QUICK_START (19)`，否则为 0。
    pub fn open_recent_app(package_name: &str, support_screen_from: bool) -> Self {
        Self {
            window_type: 2,
            orientation: 1,
            request_type: 0,
            package_name: package_name.to_string(),
            screen_width: 0,
            screen_height: 0,
            screen_id: 0,
            screen_density: 0,
            screen_from: if support_screen_from {
                create_screen_reason::RECENT_TASK_LIST_QUICK_START as u32
            } else {
                create_screen_reason::NONE as u32
            },
            activity_mode: 0,
            screen_density_pad: 0,
        }
    }
}

/// 同一屏幕换端口保留身份，旧租约或旧会话不能操作新窗口。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MirrorScreenKey {
    pub peer_id: String,
    /// 兼容无认证通道的本地分发时为空。
    pub signaling_lease: Option<ChannelLeaseKey>,
    pub screen_id: u32,
    pub session_id: u64,
}

impl MirrorScreenKey {
    pub(crate) fn new(peer: &str, cfg: &MirrorScreenDisplayConfig) -> Self {
        Self {
            peer_id: peer.into(),
            signaling_lease: cfg.signaling_lease,
            screen_id: cfg.screen_id,
            session_id: cfg.session_id,
        }
    }
    pub(crate) fn matches(&self, cfg: &MirrorScreenDisplayConfig) -> bool {
        self.screen_id == cfg.screen_id
            && self.session_id == cfg.session_id
            && self.signaling_lease == cfg.signaling_lease
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct RelayBook {
    pub(super) explicit_windows: bool,
    pub(super) window_auth: Option<media_auth::SignaledMediaAuth>,
    pending: HashMap<u64, PendingRelay>,
    pending_app_windows: Vec<PendingAppWindow>,
    completed: VecDeque<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Negotiation {
    Preparing,
    AwaitingOpen,
    CreatingScreen,
}

#[derive(Debug, Clone)]
struct PendingRelay {
    started: Instant,
    phase: Negotiation,
    source: i32,
}

#[derive(Debug, Clone)]
struct PendingAppWindow {
    started: Instant,
    package_name: String,
    source: i32,
}

impl RelayBook {
    fn begin(&mut self, id: u64, source: i32, now: Instant) {
        self.pending.insert(
            id,
            PendingRelay {
                started: now,
                phase: Negotiation::Preparing,
                source,
            },
        );
    }

    pub(super) fn has_pending_prepare(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn waiting(&self) -> bool {
        !self.pending.is_empty() || !self.pending_app_windows.is_empty()
    }

    pub(super) fn unique(&self) -> bool {
        self.pending.len() == 1
    }

    pub(super) fn record_app_window(&mut self, package_name: &str, source: i32, now: Instant) {
        let trimmed = package_name.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(existing) = self
            .pending_app_windows
            .iter_mut()
            .find(|item| item.package_name.eq_ignore_ascii_case(trimmed))
        {
            existing.started = now;
            existing.source = source;
            return;
        }
        if self.pending_app_windows.len() >= 16 {
            self.pending_app_windows.remove(0);
        }
        self.pending_app_windows.push(PendingAppWindow {
            started: now,
            package_name: trimmed.to_owned(),
            source,
        });
    }

    pub(super) fn cancel_app_window(&mut self, package_name: &str) -> bool {
        let trimmed = package_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let before = self.pending_app_windows.len();
        self.pending_app_windows
            .retain(|item| !item.package_name.eq_ignore_ascii_case(trimmed));
        self.pending_app_windows.len() != before
    }

    fn find_pending_app_window_index(&self, source: i32, app_id: &str) -> Option<usize> {
        if !self.explicit_windows {
            return None;
        }
        let trimmed = app_id.trim();
        if !trimmed.is_empty() {
            return self.pending_app_windows.iter().position(|item| {
                item.started.elapsed() < Duration::from_secs(25)
                    && item.package_name.eq_ignore_ascii_case(trimmed)
            });
        }
        if self.pending_app_windows.len() == 1 {
            let item = &self.pending_app_windows[0];
            if item.started.elapsed() < Duration::from_secs(25)
                && (source == item.source
                    || matches!(
                        source,
                        create_screen_reason::NONE
                            | create_screen_reason::OUTBOUND_APP
                            | create_screen_reason::RECENT_TASK_LIST_QUICK_START
                            | create_screen_reason::SUBSCREEN_APP
                            | create_screen_reason::RELAY_APP
                    ))
            {
                return Some(0);
            }
        }
        None
    }

    pub(super) fn matches_pending_app_window(&self, source: i32, app_id: &str) -> bool {
        self.find_pending_app_window_index(source, app_id).is_some()
    }

    pub(super) fn consume_pending_app_window(&mut self, source: i32, app_id: &str) -> bool {
        if let Some(idx) = self.find_pending_app_window_index(source, app_id) {
            self.pending_app_windows.remove(idx);
            true
        } else {
            false
        }
    }

    pub(super) fn awaiting_app_window(&self) -> bool {
        self.explicit_windows && self.unique() && self.pending.values().any(|request| {
            request.phase == Negotiation::CreatingScreen
                && request.source == create_screen_reason::SEND_APP
                && request.started.elapsed() < Duration::from_secs(25)
        })
    }

    pub(super) fn cancel(&mut self, id: u64) -> bool {
        self.pending.remove(&id).is_some()
    }

    fn expire(&mut self, now: Instant) -> bool {
        let count = self.pending.len();
        self.pending.retain(|session_id, request| {
            let keep = now.duration_since(request.started) < Duration::from_secs(25);
            if !keep {
                tracing::warn!(session_id = *session_id,phase=?request.phase,"应用流转等待建屏超时");
            }
            keep
        });
        let app_count = self.pending_app_windows.len();
        self.pending_app_windows.retain(|request| {
            let keep = now.duration_since(request.started) < Duration::from_secs(25);
            if !keep {
                tracing::warn!(
                    package_name = %request.package_name,
                    source = request.source,
                    "桌面主动打开手机应用等待建屏超时"
                );
            }
            keep
        });
        count != self.pending.len() || app_count != self.pending_app_windows.len()
    }

    /// 手机可以另分配显示会话。只有明确的发送应用来源且候选唯一时，才允许跨编号关联。
    pub(super) fn created(&mut self, screen_id: u32, session_id: u64, source: i32) -> bool {
        if screen_id == 0 {
            return false;
        }
        let unique = self.unique();
        let id = if self.pending.contains_key(&session_id) {
            session_id
        } else if self.unique() && self.pending.values().any(|r| r.source == source) {
            *self.pending.keys().next().unwrap()
        } else {
            return false;
        };
        self.pending.remove(&id);
        if id != 0 {
            self.completed.push_back(id);
            if self.completed.len() > 64 {
                self.completed.pop_front();
            }
        }
        info!(
            prepare_session = id,
            screen_id, session_id, "应用流转已关联显示会话"
        );
        unique
    }
}

impl MirrorCastPeerSession {
    pub(super) fn accept_display(
        &self,
        screen_id: u32,
        session_id: u64,
        lease: Option<ChannelLeaseKey>,
        uses_window_auth: bool,
    ) -> bool {
        let reason = if self.signaling_lease_key() != lease || !self.signaling_lease_is_live() {
            "信令租约已失效"
        } else if self.retired_sessions.contains(&session_id) {
            "显示会话已关闭"
        } else if self
            .screens
            .values()
            .any(|s| s.session_id == session_id && s.screen_id != screen_id
                && !(uses_window_auth && s.uses_window_auth))
        {
            "不同屏幕共用会话，无法区分鉴权"
        } else if !self.screens.contains_key(&screen_id) && self.screens.len() >= 32 {
            "并发屏幕达到上限"
        } else {
            return true;
        };
        info!(screen_id, session_id, ?lease, reason, "忽略显示配置");
        false
    }
}

impl MirrorCastChannelService {
    pub(super) fn prepare_relay(
        &self,
        peer: &str,
        lease: Option<ChannelLeaseKey>,
        id: u64,
    ) -> Vec<Vec<u8>> {
        let mut sessions = self.sessions.write().unwrap();
        let entry = sessions
            .entry(peer.into())
            .or_insert_with(|| MirrorCastPeerSession {
                peer_id: peer.into(),
                peer_ip: self.peer_ip(peer),
                ..Default::default()
            });
        if entry.signaling_lease_key() != lease || !entry.signaling_lease_is_live() {
            return vec![];
        }
        if entry.relays.expire(Instant::now()) {
            entry.discard_unassigned_auth();
        }
        let duplicate =
            entry.relays.pending.contains_key(&id) || entry.relays.completed.contains(&id);
        let accepted = duplicate || entry.relays.pending.len() < 16;
        // MirrorOS3 relay.y0.A 根据互联通道选择一种应答。原生认证通道走流转应答，兼容入口走高级连接应答。
        let response = if lease.is_some() {
            ProtoSimpleEvent::prepare_response_relay_app(id, accepted as u32)
        } else {
            ProtoSimpleEvent::prepare_advanced_connection_response(id, accepted as u32)
        };
        let mut frames = vec![MirrorCastMessage::SimpleEvent(response).encode()];
        if duplicate || !accepted {
            return frames;
        }
        if entry.relays.has_pending_prepare()
            || matches!(entry.pending_channel_auth, PendingChannelAuth::Pending(_))
        {
            entry.discard_unassigned_auth();
        }
        entry
            .relays
            .begin(id, create_screen_reason::SEND_APP, Instant::now());
        let explicit = entry.relays.explicit_windows;
        let cold = entry.screens.is_empty() && entry.relays.pending.len() == 1;
        drop(sessions);
        if cold {
            frames.push(MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode());
            frames.push(
                MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(
                    &self.local_device_id.read().unwrap(),
                    &self.current_local_device_name(),
                ))
                .encode(),
            );
            frames.push(
                MirrorCastMessage::ScreenAction(ProtoScreenAction::sync_screen_info(
                    self.default_sink_width,
                    self.default_sink_height,
                    self.default_sink_density,
                ))
                .encode(),
            );
        }
        // MirrorOS3 的 DeviceUtils.b 和 RelayAppLocalHelper.q0/s0 在宽高同时为 0 时走
        // 电脑端原始尺寸分支。应用密度也交给手机选择，避免将桌面横屏缩成窄竖屏。
        // screen_id=1 是窗口请求参数，真正的显示编号仍由 ON_CREATE 决定。
        if explicit {
            frames.push(
                MirrorCastMessage::RequestAppScreen(ProtoRequestAppScreen {
                    window_type: 2,
                    orientation: 1,
                    request_type: 0,
                    screen_id: 1,
                    screen_width: 0,
                    screen_height: 0,
                    screen_density: 0,
                    screen_density_pad: 0,
                    screen_from: create_screen_reason::SEND_APP as u32,
                    ..Default::default()
                })
                .encode(),
            );
            return frames;
        }
        // relay.K 的建屏回调指定 SEND_APP，手机从 SendAppState 取包名和任务号并分配屏幕。
        frames.push(
            MirrorCastMessage::ScreenAction(ProtoScreenAction {
                action: screen_action::OPEN_MIRROR_SCREEN,
                open_mirror_screen_from: create_screen_reason::SEND_APP,
                session_id: id,
                ..Default::default()
            })
            .encode(),
        );
        frames
    }

    /// 仅实际提交后推进协商。手机分配的新显示会话由 ON_CREATE 或端口通知接管。
    pub(crate) fn signal_result(
        &self,
        peer: &str,
        lease: ChannelLeaseKey,
        bytes: &[u8],
        submitted: bool,
    ) {
        trace::packet(
            peer,
            lease,
            "tx",
            if submitted { "submitted" } else { "failed" },
            bytes,
        );
        if bytes.first() == Some(&msg_type::REQUEST_APP_SCREEN) {
            let decoded = MirrorCastMessage::decode(bytes).ok();
            let mut sessions = self.sessions.write().unwrap();
            let Some(entry) = sessions
                .get_mut(peer)
                .filter(|s| s.signaling_lease_key() == Some(lease))
            else {
                return;
            };
            if let Some(MirrorCastMessage::RequestAppScreen(req)) = decoded {
                if !req.package_name.trim().is_empty() && req.request_type == 0 {
                    if submitted {
                        entry.relays.record_app_window(
                            &req.package_name,
                            req.screen_from as i32,
                            Instant::now(),
                        );
                    } else {
                        entry.relays.cancel_app_window(&req.package_name);
                    }
                    return;
                }
            }
            if entry.relays.unique() {
                if submitted {
                    if let Some(request) = entry.relays.pending.values_mut().next() {
                        request.phase = Negotiation::CreatingScreen;
                    }
                } else {
                    entry.relays.pending.clear();
                    entry.discard_unassigned_auth();
                }
            }
            return;
        }
        if !matches!(
            bytes.first(),
            Some(&msg_type::SIMPLE_EVENT) | Some(&msg_type::SCREEN_ACTION)
        ) {
            return;
        }
        let (id, phase, source) = match MirrorCastMessage::decode(bytes) {
            Ok(MirrorCastMessage::SimpleEvent(e)) if e.event == 27 => (
                e.session_id,
                Negotiation::AwaitingOpen,
                create_screen_reason::SEND_APP,
            ),
            Ok(MirrorCastMessage::ScreenAction(a))
                if a.action == screen_action::OPEN_OUTBOUND_APP
                    || (a.action == screen_action::OPEN_MIRROR_SCREEN
                        && a.open_mirror_screen_from == create_screen_reason::SEND_APP) =>
            {
                (
                    a.session_id,
                    Negotiation::CreatingScreen,
                    a.open_mirror_screen_from,
                )
            }
            _ => return,
        };
        let mut sessions = self.sessions.write().unwrap();
        let Some(entry) = sessions
            .get_mut(peer)
            .filter(|s| s.signaling_lease_key() == Some(lease))
        else {
            return;
        };
        if !submitted {
            if entry.relays.cancel(id) {
                entry.discard_unassigned_auth();
            }
            return;
        }
        if source == create_screen_reason::OUTBOUND_APP
            && !entry.relays.pending.contains_key(&id)
            && entry.relays.pending.len() < 16
        {
            if entry.relays.waiting() {
                entry.discard_unassigned_auth();
            }
            entry.relays.begin(id, source, Instant::now());
        }
        if let Some(request) = entry
            .relays
            .pending
            .get_mut(&id)
            .filter(|r| r.source == source && r.phase != Negotiation::CreatingScreen)
        {
            request.phase = phase;
        }
    }

    pub(crate) fn poll_relay(&self, peer: &str, lease: ChannelLeaseKey) -> bool {
        let mut sessions = self.sessions.write().unwrap();
        let Some(entry) = sessions
            .get_mut(peer)
            .filter(|s| s.signaling_lease_key() == Some(lease))
        else {
            return false;
        };
        if entry.relays.expire(Instant::now()) {
            entry.discard_unassigned_auth();
        }
        entry.relays.waiting()
    }

    /// 设备级停止时逐屏发送销毁命令。空目标表示所有设备。
    pub(crate) fn retire_displays(&self, peer: &str) {
        let keys: Vec<_> = self
            .sessions
            .read()
            .unwrap()
            .values()
            .filter(|s| {
                peer.is_empty()
                    || s.peer_id.eq_ignore_ascii_case(peer)
                    || s.peer_ip.as_deref() == Some(peer)
            })
            .flat_map(|s| {
                s.screens
                    .values()
                    .map(|cfg| MirrorScreenKey::new(&s.peer_id, cfg))
            })
            .collect();
        for key in keys {
            self.retire_screen(&key, None);
        }
    }

    /// 只有当前会话可销毁远端窗口。启动失败时额外校验本次尝试使用的端口。
    pub(crate) fn retire_screen(&self, key: &MirrorScreenKey, expected_port: Option<u16>) {
        let mut sessions = self.sessions.write().unwrap();
        let Some(entry) = sessions.get_mut(&key.peer_id) else {
            return;
        };
        if !entry
            .screens
            .get(&key.screen_id)
            .is_some_and(|c| key.matches(c) && expected_port.is_none_or(|port| port == c.rtsp_port))
        {
            return;
        }
        entry.screens.remove(&key.screen_id);
        entry.forget_unused_session_auth(key.session_id);
        if entry.signaling_lease_is_live() {
            let mut frames = vec![];
            if key.screen_id == 0 {
                frames.push(
                    MirrorCastMessage::SimpleEvent(ProtoSimpleEvent::pad_sound_routing(
                        key.session_id,
                        false,
                    ))
                    .encode(),
                );
            }
            let mut action = ProtoScreenAction::destroy_screen(key.screen_id);
            action.session_id = key.session_id;
            frames.push(MirrorCastMessage::ScreenAction(action).encode());
            if let Some(sender) = entry.signaling_sender() {
                for frame in frames {
                    if sender.send_lease_bound(frame).is_err() {
                        tracing::warn!(screen_id = key.screen_id, "关闭指令未进入原租约");
                    }
                }
            } else {
                drop(sessions);
                self.outbound_by_peer
                    .lock()
                    .unwrap()
                    .entry(key.peer_id.clone())
                    .or_default()
                    .extend(frames);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_window_requires_non_handshake_capabilities_and_is_not_sent_twice() {
        let svc = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let peer = "FIXTURE_PHONE";
        let capabilities = |is_handshake| MirrorCastMessage::Raw {
            msg_type: msg_type::CAPABILITIES,
            payload: Capabilities {
                capabilities: HashMap::from([("example.fixture".into(), "app_drag_drop;".into())]),
                is_handshake,
            }
            .encode_to_vec(),
        };
        svc.handle_message(peer, capabilities(true)).unwrap();
        assert!(svc
            .sessions
            .read()
            .unwrap()
            .get(peer)
            .is_none_or(|s| !s.relays.explicit_windows));
        svc.handle_message(peer, capabilities(false)).unwrap();
        let replies = svc.prepare_relay(peer, None, 101);
        let actions: Vec<_> = replies
            .iter()
            .map(|frame| MirrorCastMessage::decode(frame).unwrap())
            .collect();
        let Some(MirrorCastMessage::RequestAppScreen(request)) = actions.last() else {
            panic!("具备窗口能力的手机应收到独立建屏请求");
        };
        assert_eq!(request.screen_from, create_screen_reason::SEND_APP as u32);
        assert_eq!((request.request_type, request.window_type, request.orientation), (0, 2, 1));
        assert!(request.package_name.is_empty());
        assert_eq!((request.screen_width, request.screen_height), (0, 0));
        assert_eq!((request.screen_density, request.screen_density_pad), (0, 0));
        assert!(actions.iter().any(|msg| matches!(msg, MirrorCastMessage::ScreenAction(action)
            if action.action == screen_action::SYNC_SCREEN_INFO && action.width > action.height && action.height > 0)));
        assert!(!actions.iter().any(|msg|matches!(msg,MirrorCastMessage::ScreenAction(a) if a.action==screen_action::OPEN_MIRROR_SCREEN)));
        assert_eq!(svc.prepare_relay(peer, None, 101).len(), 1);
    }

    #[test]
    fn request_app_screen_matches_wire_tags() {
        let frame = MirrorCastMessage::RequestAppScreen(ProtoRequestAppScreen {
            window_type: 2,
            orientation: 1,
            request_type: 1,
            package_name: "demo".into(),
            screen_width: 5,
            screen_height: 6,
            screen_id: 7,
            screen_density: 8,
            screen_from: 9,
            activity_mode: 10,
            screen_density_pad: 11,
        });
        let bytes = [
            62, 26, 0, 0, 0, 8, 2, 16, 1, 24, 1, 34, 4, b'd', b'e', b'm', b'o', 40, 5, 48, 6, 56,
            7, 64, 8, 72, 9, 80, 10, 88, 11,
        ];
        assert_eq!(frame.encode(), bytes);
        assert_eq!(MirrorCastMessage::decode(&bytes).unwrap(), frame);
    }

    #[test]
    fn ambiguous_or_expired_prepare_cannot_capture_another_screen() {
        let mut book = RelayBook::default();
        let now = Instant::now();
        book.begin(11, create_screen_reason::SEND_APP, now);
        book.begin(22, create_screen_reason::SEND_APP, now);
        assert!(!book.created(1, 33, create_screen_reason::SEND_APP));
        assert_eq!(book.pending.len(), 2);
        assert!(book.cancel(22));
        assert!(!book.created(0, 11, create_screen_reason::NONE));
        assert!(!book.created(1, 33, create_screen_reason::OUTBOUND_APP));
        assert!(book.expire(now + Duration::from_secs(25)));
        assert!(!book.waiting());
    }

    #[test]
    fn recent_app_keeps_its_distinct_action() {
        let svc = MirrorCastChannelService::new("FIXTURE_PC", "测试电脑");
        let with_from = svc.queue_open_recent_app("example.fixture", true);
        assert!(matches!(
            MirrorCastMessage::decode(&with_from).unwrap(),
            MirrorCastMessage::RequestAppScreen(req)
                if req.window_type == 2
                    && req.orientation == 1
                    && req.request_type == 0
                    && req.package_name == "example.fixture"
                    && req.screen_width == 0
                    && req.screen_height == 0
                    && req.screen_density == 0
                    && req.screen_id == 0
                    && req.screen_from == create_screen_reason::RECENT_TASK_LIST_QUICK_START as u32
        ));
        let without_from = svc.encode_open_recent_app("example.fixture", false);
        assert!(matches!(
            MirrorCastMessage::decode(&without_from).unwrap(),
            MirrorCastMessage::RequestAppScreen(req)
                if req.window_type == 2
                    && req.orientation == 1
                    && req.request_type == 0
                    && req.package_name == "example.fixture"
                    && req.screen_width == 0
                    && req.screen_height == 0
                    && req.screen_density == 0
                    && req.screen_id == 0
                    && req.screen_from == create_screen_reason::NONE as u32
        ));
    }
}
