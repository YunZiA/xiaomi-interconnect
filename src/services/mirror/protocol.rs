//! 小米妙享投屏控制协议及会话服务入口；线路模型、编解码和方向性分发分别组织。
use crate::host::lock_policy::{CacheMutex, CriticalRwLock, LatchMutex};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use prost::Message;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::services::mirror::signaling::DEFAULT_MIRROR_RTSP_PORT;
use crate::services::{service_mask, InterconnectService};

mod messages;
mod app_relay;
pub use app_relay::{MirrorScreenKey, ProtoRequestAppScreen};
pub use messages::*;
mod media_auth;
mod window_auth;
pub use media_auth::MiPlayCallKey;
mod codec;
pub use codec::*;
mod file_server;
pub use file_server::FileServerAdvertisement;
mod peer_state;
pub use peer_state::*;
mod dispatch;
pub(crate) mod trace;
mod outbound;

/// 已分配屏幕的控制意图。应用窗口的声音开关仅控制该窗口的本地播放。
#[derive(Clone, Copy)]
pub(crate) enum ScreenControl {
    Navigate(i32),
    RequestIdr,
    Audio(bool),
}

/// `com.xiaomi.mirror:cast` 业务通道服务处理器（对应 `p194y3/AbstractC1055j.java` 与 `CommonMessageHandler.java`）。
pub struct MirrorCastChannelService {
    local_device_id: LatchMutex<String>,
    macbook_sink: AtomicBool,
    local_device_name: LatchMutex<String>,
    default_sink_width: u32,
    default_sink_height: u32,
    default_sink_density: u32,
    /// 新建投屏会话默认是否将手机声音流转到电脑端播放。
    default_audio_to_sink: AtomicBool,
    sessions: CriticalRwLock<HashMap<String, MirrorCastPeerSession>>,
    peer_ips: CacheMutex<HashMap<String, String>>,
    display_revision: (Mutex<u64>, std::sync::Condvar),
    recent_apps_revision: (Mutex<u64>, std::sync::Condvar),
    recent_apps_observer: std::sync::OnceLock<Arc<dyn Fn(&str, &[RecentAppEntry]) + Send + Sync>>,
    recent_apps_peer_services: CacheMutex<HashMap<String, String>>,
    recent_apps_aliases: CacheMutex<HashMap<String, String>>,
    outbound: LatchMutex<VecDeque<Vec<u8>>>,
    /// 按设备标识或对端 IP 隔离的反向控制与投屏信令出站队列，防止多设备并发投屏时控制包串流。
    outbound_by_peer: LatchMutex<HashMap<String, VecDeque<Vec<u8>>>>,
    on_screen_ready: LatchMutex<Option<MirrorScreenReadyCallback>>,
    on_screen_resize: LatchMutex<Option<MirrorScreenResizeCallback>>,
    on_screen_closed: LatchMutex<Option<MirrorScreenClosedCallback>>,
}

impl MirrorCastChannelService {
    pub fn new(local_device_id: impl Into<String>, local_device_name: impl Into<String>) -> Self {
        Self {
            local_device_id: LatchMutex::new(local_device_id.into()),
            macbook_sink: AtomicBool::new(false),
            local_device_name: LatchMutex::new(local_device_name.into()),
            default_sink_width: 1920,
            default_sink_height: 1080,
            default_sink_density: 160,
            default_audio_to_sink: AtomicBool::new(true),
            sessions: CriticalRwLock::new(HashMap::new(), "投屏通道会话表"),
            peer_ips: CacheMutex::new_default("投屏对端地址缓存"),
            display_revision: (Mutex::new(0), std::sync::Condvar::new()),
            recent_apps_revision: (Mutex::new(0), std::sync::Condvar::new()),
            recent_apps_observer: std::sync::OnceLock::new(),
            recent_apps_peer_services: CacheMutex::new_default("最近应用服务名缓存"),
            recent_apps_aliases: CacheMutex::new_default("最近应用设备别名缓存"),
            outbound: LatchMutex::new(VecDeque::new()),
            outbound_by_peer: LatchMutex::new(HashMap::new()),
            on_screen_ready: LatchMutex::new(None),
            on_screen_resize: LatchMutex::new(None),
            on_screen_closed: LatchMutex::new(None),
        }
    }

    /// 仅在旧代次结束后更换对外标识，投屏协议的接收端角色保持不变。
    pub(crate) fn replace_local_identity(&self, id: &str, macbook: bool) {
        self.clear_sessions();
        self.peer_ips.lock().clear();
        self.recent_apps_peer_services.lock().clear();
        self.recent_apps_aliases.lock().clear();
        self.outbound.with(|q| q.clear());
        self.outbound_by_peer.with(|q| q.clear());
        self.local_device_id.with(|local| *local = id.to_owned());
        self.macbook_sink.store(macbook, Ordering::Release);
    }

    /// 热更新本地设备名称（供设置页改名后同步到投屏握手）。
    pub fn set_local_device_name(&self, name: &str) {
        self.local_device_name.with(|guard| {
            guard.clear();
            guard.push_str(name);
        });
    }

    fn current_local_device_name(&self) -> String {
        let fallback = if self.macbook_sink.load(Ordering::Acquire) {
            "MacBook"
        } else {
            "Xiaomi PC"
        };
        let name = self.local_device_name.with(|s| s.trim().to_owned());
        if name.is_empty() {
            fallback.to_owned()
        } else {
            name
        }
    }

    /// 构造投屏接收端建链初始化三帧：信任状态查询、`ProtoHandshake`（带非空设备名）与 `SYNC_SCREEN_INFO`。
    ///
    /// 入站握手响应、应用流转冷启动以及 WLAN/P2P 主动出站建连均由此单一事实源生成，
    /// 避免出站漏发握手帧导致手机端记录远端设备名为 `null`。
    pub(crate) fn build_sink_bootstrap_frames(&self) -> Vec<Vec<u8>> {
        let local_id = self.local_device_id.with(|id| id.clone());
        let local_name = self.current_local_device_name();
        vec![
            MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode(),
            MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(&local_id, &local_name))
                .encode(),
            MirrorCastMessage::ScreenAction(ProtoScreenAction::sync_screen_info(
                self.default_sink_width,
                self.default_sink_height,
                self.default_sink_density,
            ))
            .encode(),
        ]
    }

    fn strip_port(target: &str) -> &str {
        let trimmed = target.trim();
        if let Some((host, port)) = trimmed.rsplit_once(':') {
            if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
                return host;
            }
        }
        trimmed
    }

    pub fn set_peer_ip(&self, peer_id: &str, ip: impl Into<String>) {
        let ip_str = Self::strip_port(&ip.into()).to_string();
        if ip_str.is_empty() {
            return;
        }
        self.peer_ips
            .lock()
            .insert(peer_id.to_string(), ip_str.clone());
        if let Ok(mut sessions) = self.sessions.write() {
            if let Some(sess) = sessions.get_mut(peer_id) {
                if sess.peer_ip.as_deref() != Some(ip_str.as_str()) {
                    sess.file_server = FileServerAdvertisement::default();
                }
                sess.peer_ip = Some(ip_str);
            }
        }
    }

    pub fn peer_ip(&self, peer_id: &str) -> Option<String> {
        let peer_ips = self.peer_ips.lock();
        if let Some(ip) = peer_ips.get(peer_id) {
            return Some(ip.clone());
        }
        peer_ips
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(peer_id))
            .map(|(_, v)| v.clone())
    }

    /// 仅在端点对应唯一设备时把 IP 转换为短 ID，避免把网络端点当作身份。
    pub fn canonical_peer_for_target(&self, target: &str) -> Option<String> {
        use crate::continuity::netbus::peer::ShortDeviceId;
        if let Some(id) = ShortDeviceId::from_legacy(target) {
            return Some(id.to_string());
        }
        let target = Self::strip_port(target);
        let peers = self.peer_ips.lock();
        let mut matches = peers
            .iter()
            .filter(|(_, ip)| ip.as_str() == target)
            .filter_map(|(id, _)| ShortDeviceId::from_legacy(id))
            .collect::<Vec<_>>();
        matches.sort_by_key(|id| id.to_string());
        matches.dedup();
        match matches.as_slice() {
            [id] => Some(id.to_string()),
            _ => None,
        }
    }

    /// 根据设备 ID、IP 或 `ip:port` 解析关联的所有候选通道键（含 `peer_id` 与对端 IP）。
    fn candidate_keys_for(&self, target: &str) -> Vec<String> {
        let raw = target.trim();
        if raw.is_empty() {
            return Vec::new();
        }
        let bare = Self::strip_port(raw);
        let mut keys = vec![raw.to_string()];
        let canonical = crate::continuity::netbus::peer::canonical_peer_key(bare);
        if !bare.eq_ignore_ascii_case(raw) {
            keys.push(bare.to_string());
        }
        let push_unique = |list: &mut Vec<String>, val: &str| {
            let v = val.trim();
            if !v.is_empty() && !list.iter().any(|existing| existing.eq_ignore_ascii_case(v)) {
                list.push(v.to_string());
            }
        };
        push_unique(&mut keys, &canonical);
        {
            let peer_ips = self.peer_ips.lock();
            for (pid, ip) in peer_ips.iter() {
                if pid == "xiaomi-peer" {
                    continue;
                }
                if pid.eq_ignore_ascii_case(raw)
                    || pid.eq_ignore_ascii_case(bare)
                    || crate::continuity::netbus::peer::canonical_peer_key(pid) == canonical
                    || ip.eq_ignore_ascii_case(raw)
                    || ip.eq_ignore_ascii_case(bare)
                {
                    push_unique(&mut keys, pid);
                    push_unique(&mut keys, ip);
                }
            }
        }
        if let Ok(sessions) = self.sessions.read() {
            for (pid, sess) in sessions.iter() {
                let ip_match = sess.peer_ip.as_deref().is_some_and(|ip| {
                    ip.eq_ignore_ascii_case(raw) || ip.eq_ignore_ascii_case(bare)
                });
                if pid.eq_ignore_ascii_case(raw)
                    || pid.eq_ignore_ascii_case(bare)
                    || crate::continuity::netbus::peer::canonical_peer_key(pid) == canonical
                    || ip_match
                {
                    push_unique(&mut keys, pid);
                    if let Some(ip) = &sess.peer_ip {
                        push_unique(&mut keys, ip);
                    }
                }
            }
        }
        keys
    }

    pub fn set_screen_ready_callback(&self, cb: MirrorScreenReadyCallback) {
        self.on_screen_ready.with(|slot| *slot = Some(cb));
    }

    pub fn set_screen_resize_callback(&self, cb: MirrorScreenResizeCallback) {
        self.on_screen_resize.with(|slot| *slot = Some(cb));
    }

    pub fn set_screen_closed_callback(&self, cb: MirrorScreenClosedCallback) {
        self.on_screen_closed.with(|slot| *slot = Some(cb));
    }

    /// 装配时注册一次，收到手机 `ProtoRecentApps` 响应并释放内部锁后回调（用于落盘图标与通知 UI）。
    pub(crate) fn observe_recent_apps(
        &self,
        callback: impl Fn(&str, &[RecentAppEntry]) + Send + Sync + 'static,
    ) {
        let _ = self.recent_apps_observer.set(Arc::new(callback));
    }

    /// 记录对端 `business_services` 中宣告的 `RecentApps` 完整服务名。
    pub(crate) fn record_recent_apps_service(&self, peer_id: &str, full_service_name: String) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let trimmed = full_service_name.trim();
        if key.is_empty() || trimmed.is_empty() {
            return;
        }
        self.recent_apps_peer_services
            .lock()
            .insert(key, trimmed.to_owned());
    }

    /// 解析发往对端的 `RecentApps` 服务全名，默认 `com.xiaomi.mirror:RecentApps`。
    pub(crate) fn resolve_recent_apps_service(&self, peer_id: &str, fallback_id: &str) -> String {
        let map = self.recent_apps_peer_services.lock();
        let peer_key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if let Some(found) = map.get(&peer_key) {
            return found.clone();
        }
        let fallback_key = crate::continuity::netbus::peer::canonical_peer_key(fallback_id);
        if let Some(found) = map.get(&fallback_key) {
            return found.clone();
        }
        MIRROR_RECENT_APPS_FULL_SERVICE_NAME.to_owned()
    }

    /// 记录认证对端短 ID 与 UI 目标设备 ID 的映射，确保多设备场景下按 UI 别名精准读取最近应用。
    pub(crate) fn bind_recent_apps_alias(&self, canonical_peer: &str, target_device_id: &str) {
        let peer_key = crate::continuity::netbus::peer::canonical_peer_key(canonical_peer);
        let target_key = crate::continuity::netbus::peer::canonical_peer_key(target_device_id);
        if !peer_key.is_empty() && !target_key.is_empty() {
            self.recent_apps_aliases
                .lock()
                .insert(peer_key, target_key);
        }
    }

    pub(crate) fn recent_apps_revision(&self) -> u64 {
        self.recent_apps_revision.0.lock().map(|g| *g).unwrap_or(0)
    }

    pub(crate) fn wait_recent_apps_updated(
        &self,
        observed: u64,
        timeout: std::time::Duration,
        should_stop: impl Fn() -> bool,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let Ok(mut rev) = self.recent_apps_revision.0.lock() else {
            return false;
        };
        while *rev == observed {
            if should_stop() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let Ok((guard, _)) = self
                .recent_apps_revision
                .1
                .wait_timeout(rev, remaining.min(std::time::Duration::from_millis(80)))
            else {
                return false;
            };
            rev = guard;
        }
        true
    }

    /// 应用一条入站 `ProtoRecentApps` 响应：忽略 `action == 1` 请求，写入缓存、递增版本号并触发回调。
    pub(crate) fn apply_recent_apps_response(
        &self,
        peer_id: &str,
        recent: &ProtoRecentApps,
    ) -> Option<usize> {
        if !recent.is_response() {
            debug!(
                peer = trace::anonymous(peer_id),
                action = recent.action,
                "忽略非响应类型的 ProtoRecentApps 帧"
            );
            return None;
        }
        let parsed = recent.extract_recent_apps();
        let count = parsed.len();
        let peer_key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let storage_key = self
            .recent_apps_aliases
            .lock()
            .get(&peer_key)
            .cloned()
            .unwrap_or_else(|| peer_id.to_string());
        info!(
            peer = trace::anonymous(peer_id),
            action = recent.action,
            count,
            app_info_count = recent.app_info.len(),
            "收到手机 ProtoRecentApps 最近应用响应"
        );
        {
            let mut sessions = self.sessions.write().ok()?;
            let entry = sessions
                .entry(storage_key.clone())
                .or_insert_with(|| MirrorCastPeerSession {
                    peer_id: storage_key.clone(),
                    peer_ip: self.peer_ip(peer_id),
                    ..Default::default()
                });
            entry.recent_apps = parsed.clone();
        }
        if let Ok(mut rev) = self.recent_apps_revision.0.lock() {
            *rev = rev.wrapping_add(1).max(1);
            self.recent_apps_revision.1.notify_all();
        }
        if let Some(observer) = self.recent_apps_observer.get() {
            observer(&storage_key, &parsed);
        }
        Some(count)
    }

    pub fn sessions_snapshot(&self) -> Vec<MirrorCastPeerSession> {
        let Ok(sessions) = self.sessions.read() else {
            return Vec::new();
        };
        sessions
            .values()
            .cloned()
            .map(|mut session| {
                // SDK 撤销通道与工作者回调关闭之间，旧端口已经失效。
                if !session.signaling_lease_is_live() {
                    session.file_server = FileServerAdvertisement::default();
                }
                session
            })
            .collect()
    }

    /// 查询指定设备当前是否已开启电脑端播放镜像声音。
    pub fn is_audio_to_sink_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        let Ok(sessions) = self.sessions.read() else {
            return self.default_audio_to_sink.load(Ordering::Relaxed);
        };
        if keys.is_empty() {
            if sessions.len() == 1 {
                if let Some(sess) = sessions.values().next() {
                    return sess.audio_to_sink;
                }
            }
            return self.default_audio_to_sink.load(Ordering::Relaxed);
        }
        for sess in sessions.values() {
            if keys.iter().any(|k| {
                sess.peer_id.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            }) {
                return sess.audio_to_sink;
            }
        }
        self.default_audio_to_sink.load(Ordering::Relaxed)
    }

    /// 切换指定设备的镜像声音输出位置（`route_to_sink = true` 为电脑发声，`false` 为手机扬声器发声），
    /// 并向 `com.xiaomi.mirror:cast` 入队 `EVENT_PAD_SOUND_ON (32)` 控制包。
    pub fn set_audio_to_sink_for(&self, target: &str, route_to_sink: bool) -> bool {
        let keys = self.candidate_keys_for(target);
        let mut session_id = 0u64;
        if let Ok(mut sessions) = self.sessions.write() {
            if keys.is_empty() {
                self.default_audio_to_sink
                    .store(route_to_sink, Ordering::Relaxed);
                for sess in sessions.values_mut() {
                    sess.audio_to_sink = route_to_sink;
                    if session_id == 0 {
                        session_id = sess.screens.get(&0).map(|s| s.session_id).unwrap_or(0);
                    }
                }
            } else {
                let mut matched_any = false;
                for sess in sessions.values_mut() {
                    if keys.iter().any(|k| {
                        sess.peer_id.eq_ignore_ascii_case(k)
                            || sess
                                .peer_ip
                                .as_deref()
                                .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
                    }) {
                        sess.audio_to_sink = route_to_sink;
                        matched_any = true;
                        if session_id == 0 {
                            session_id = sess.screens.get(&0).map(|s| s.session_id).unwrap_or(0);
                        }
                    }
                }
                if !matched_any || sessions.len() <= 1 {
                    self.default_audio_to_sink
                        .store(route_to_sink, Ordering::Relaxed);
                }
            }
        }
        let msg = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent::pad_sound_routing(
            session_id,
            route_to_sink,
        ));
        self.queue_message_for(target, &msg);
        route_to_sink
    }

    /// 判断指定设备（按 `device_id` 或对端 IP 匹配）是否已建立 `mirror:cast` 会话。
    pub fn has_session_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        let Ok(sessions) = self.sessions.read() else {
            return false;
        };
        if keys.is_empty() {
            return !sessions.is_empty();
        }
        sessions.values().any(|sess| {
            keys.iter().any(|k| {
                sess.peer_id.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            })
        })
    }

    /// 判断指定设备是否已持有存活的 `com.xiaomi.mirror:cast` 认证信令租约。
    pub(crate) fn has_live_signaling_lease_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        if keys.is_empty() {
            return false;
        }
        let Ok(sessions) = self.sessions.read() else {
            return false;
        };
        sessions.iter().any(|(pid, sess)| {
            sess.signaling_sender()
                .is_some_and(|sender| sender.is_open())
                && keys.iter().any(|k| {
                    pid.eq_ignore_ascii_case(k)
                        || sess
                            .peer_ip
                            .as_deref()
                            .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
                })
        })
    }
    fn notify_display_change(&self) {
        if let Ok(mut revision) = self.display_revision.0.lock() {
            *revision = revision.wrapping_add(1);
            self.display_revision.1.notify_all();
        }
    }

    /// 等待同一屏幕实例的真实鉴权材料；超时或撤销不返回不完整的配置。
    pub(crate) fn wait_authenticated_display(&self, peer: &str, initial: &MirrorScreenDisplayConfig,
        timeout: std::time::Duration, cancelled: impl Fn() -> bool) -> Option<MirrorScreenDisplayConfig> {
        let deadline = std::time::Instant::now() + timeout;
        let mut revision = self.display_revision.0.lock().ok()?;
        loop {
            if cancelled() { return None; }
            let config = {
                let sessions = self.sessions.read().ok()?;
                let session = sessions.get(peer)?;
                if !session.signaling_lease_is_live() || session.signaling_lease_key() != initial.signaling_lease { return None; }
                let mut config = session.screens.get(&initial.screen_id)?.clone();
                config.miplay_auth_params = session.auth_for_display(&config);
                config
            };
            if config.session_id != initial.session_id || config.signaling_lease != initial.signaling_lease { return None; }
            if config.miplay_auth_params.is_some() { return Some(config); }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() { return None; }
            let observed = *revision;
            let Ok((next_revision, _)) = self.display_revision.1.wait_timeout_while(
                revision,
                remaining.min(std::time::Duration::from_millis(100)),
                |value| *value == observed,
            ) else {
                return None;
            };
            revision = next_revision;
        }
    }

    /// 判定当前显示实例是否允许按电脑身份（类型 4）走 RTSP 端点 HMAC 鉴权（`authKeyType = 1`）。
    ///
    /// 仅非 MacBook 接收端、绑定存活认证信令租约、非 `uses_window_auth`，
    /// 且为主屏（`screen_id == 0`）或已关联本租约已提交应用请求的子屏（`authorized_app_relay`）时允许。
    pub(crate) fn allows_pc_endpoint_rtsp_auth(&self, initial: &MirrorScreenDisplayConfig) -> bool {
        !self.macbook_sink.load(Ordering::Acquire)
            && (initial.screen_id == 0 || initial.authorized_app_relay)
            && !initial.uses_window_auth
            && initial.signaling_lease.is_some()
    }

    /// 在电脑身份整屏投屏未收到独立 `event = 23` 屏幕密钥且无待提交/歧义协商时，
    /// 返回可用于启动 RTSP 端点鉴权握手的显示配置（若已有就绪信令密钥则优先附带）。
    pub(crate) fn pc_endpoint_auth_display(
        &self,
        peer: &str,
        initial: &MirrorScreenDisplayConfig,
    ) -> Option<MirrorScreenDisplayConfig> {
        if !self.allows_pc_endpoint_rtsp_auth(initial) {
            return None;
        }
        let sessions = self.sessions.read().ok()?;
        let session = sessions.get(peer)?;
        if !session.signaling_lease_is_live()
            || session.signaling_lease_key() != initial.signaling_lease
        {
            return None;
        }
        let mut config = session.screens.get(&initial.screen_id)?.clone();
        if config.session_id != initial.session_id
            || config.signaling_lease != initial.signaling_lease
            || config.uses_window_auth
        {
            return None;
        }
        if let Some(auth) = session.auth_for_display(&config) {
            config.miplay_auth_params = Some(auth);
            return Some(config);
        }
        if matches!(
            session.pending_channel_auth,
            PendingChannelAuth::Pending(_) | PendingChannelAuth::Ambiguous
        ) || session.auth_by_session.contains_key(&initial.session_id)
        {
            return None;
        }
        config.miplay_auth_params = None;
        Some(config)
    }

    pub fn clear_sessions(&self) {
        self.sessions.teardown(|sessions| {
            for session in sessions.values() {
                session.cancel_queued_auth_replies();
            }
            sessions.clear();
        });
        self.notify_display_change();
    }

    /// 旧 RPC 关闭只能撤销它实际拥有的信令材料，不能清除替换租约的新配置。
    pub(crate) fn close_signaling_lease(&self, peer: &str, lease: interconnect_core::sdk::ChannelLeaseKey) {
        let mut closed = false;
        if let Ok(mut sessions) = self.sessions.write() {
            if let Some(entry) = sessions.get_mut(peer).filter(|entry| entry.signaling_lease_key() == Some(lease)) {
                entry.reset_signaling_lease(None);
                closed = true;
            }
        }
        if closed {
            self.notify_display_change();
        }
    }

    pub(crate) fn owns_signaling_lease(&self, peer: &str, lease: interconnect_core::sdk::ChannelLeaseKey) -> bool {
        self.sessions
            .read()
            .ok()
            .and_then(|sessions| {
                sessions.get(peer).map(|entry| {
                    entry.signaling_lease_key() == Some(lease) && entry.signaling_lease_is_live()
                })
            })
            .unwrap_or(false)
    }

    /// 绑定当前已开启的认证信令租约；不抢占其他仍处于开启状态的租约。
    pub(crate) fn bind_signaling_lease(
        &self,
        peer: &str,
        sender: &interconnect_core::sdk::ChannelSender,
    ) -> bool {
        if !sender.is_open() {
            return false;
        }
        let Ok(mut sessions) = self.sessions.write() else {
            return false;
        };
        let entry = sessions
            .entry(peer.to_string())
            .or_insert_with(|| MirrorCastPeerSession {
                peer_id: peer.to_string(),
                peer_ip: self.peer_ip(peer),
                audio_to_sink: self.default_audio_to_sink.load(Ordering::Relaxed),
                ..Default::default()
            });
        entry.bind_signaling_lease(sender)
    }

    /// 仅清理指定设备的会话状态，不影响其他正在投屏的设备。
    pub fn clear_session_for(&self, target: &str) {
        let keys = self.candidate_keys_for(target);
        if keys.is_empty() {
            return;
        }
        let Ok(mut sessions) = self.sessions.write() else {
            return;
        };
        if let Some(key) = sessions.keys().find(|peer| peer.eq_ignore_ascii_case(target)).cloned() {
            if let Some(session) = sessions.remove(&key) { session.cancel_queued_auth_replies(); }
            drop(sessions);
            self.notify_display_change();
            return;
        }
        sessions.retain(|pid, sess| {
            let remove = keys.iter().any(|k| {
                pid.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            });
            if remove { sess.cancel_queued_auth_replies(); }
            !remove
        });
        drop(sessions);
        self.notify_display_change();
    }

    /// 仅清理指定设备已失效（无存活认证信令租约）的会话条目；
    /// 持有存活 `signaling_lease` 的待机/活跃会话由该租约独占其 `pending_channel_auth`、
    /// `relays` 鉴权窗口与能力状态，在发起投屏时必须完整保留以避免清空已完成的 P-256 密钥交换。
    pub fn clear_stale_session_for(&self, target: &str) {
        let keys = self.candidate_keys_for(target);
        if keys.is_empty() {
            return;
        }
        let Ok(mut sessions) = self.sessions.write() else {
            return;
        };
        let mut removed_any = false;
        sessions.retain(|pid, sess| {
            let matched = keys.iter().any(|k| {
                pid.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            });
            if !matched {
                return true;
            }
            let stale = sess.signaling_lease.is_none() || !sess.signaling_lease_is_live();
            if stale {
                sess.cancel_queued_auth_replies();
                removed_any = true;
            }
            !stale
        });
        drop(sessions);
        if removed_any {
            self.notify_display_change();
        }
    }
    pub fn screen_config(
        &self,
        peer_id: &str,
        screen_id: u32,
    ) -> Option<MirrorScreenDisplayConfig> {
        self.sessions
            .read()
            .ok()?
            .get(peer_id)
            .and_then(|s| {
                let mut config = s.screens.get(&screen_id)?.clone();
                config.miplay_auth_params = s.auth_for_display(&config);
                Some(config)
            })
    }

    /// 查询指定设备（`peer_id` 或对端 IP）的投屏画面几何参数；当仅有一台活跃设备时可回退至该设备配置。
    pub fn screen_config_for_target(&self, target: &str) -> Option<MirrorScreenDisplayConfig> {
        let keys = self.candidate_keys_for(target);
        let sessions = self.sessions.read().ok()?;
        for sess in sessions.values() {
            let matched = keys.iter().any(|k| {
                sess.peer_id.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            });
            if matched {
                if let Some(cfg) = sess
                    .screens
                    .get(&0)
                    .or_else(|| sess.screens.values().next())
                {
                    return Some(cfg.clone());
                }
            }
        }
        if keys.is_empty() || sessions.len() == 1 {
            return sessions.values().find_map(|s| {
                s.screens
                    .get(&0)
                    .or_else(|| s.screens.values().next())
                    .cloned()
            });
        }
        None
    }
}

impl InterconnectService for MirrorCastChannelService {
    fn service_name(&self) -> &'static str {
        MIRROR_CAST_SERVICE_ID
    }

    fn service_mask(&self) -> u32 {
        service_mask::MIRROR
    }

}

impl crate::services::PeerOutboundService for MirrorCastChannelService {
    fn take_peer_outbound(&self, peer_id: &str) -> Vec<Vec<u8>> {
        self.drain_targeted_outbound_for(peer_id)
    }

    fn restore_peer_outbound(&self, peer_id: &str, packets: Vec<Vec<u8>>) {
        self.requeue_targeted_outbound_for(peer_id, packets);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_convert_roundtrip_handshake_and_screen_config() {
        let hs = MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(
            "DEV_PC_01",
            "Xiaomi Workstation",
        ));
        let bytes = hs.encode();
        assert_eq!(bytes[0], msg_type::HANDSHAKE);
        let payload_len = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
        assert_eq!(payload_len + MESSAGE_CONVERT_HEADER_LEN, bytes.len());

        let decoded = MirrorCastMessage::decode(&bytes).unwrap();
        assert_eq!(decoded, hs);

        let cfg = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 42,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                ack: true,
                port: 7236,
                width: 1080,
                height: 2400,
                support: true,
                full_screen: false,
                on_create_from: create_screen_reason::DOCK_BAR,
                app_id: String::new(),
                support_max: 3,
                phone_screen_type: 0,
                is_landscape: false,
                app_name: String::new(),
                app_icon: Vec::new(),
                screenshot: Vec::new(),
                rounded_corner_radius: Some(ScreenCornerRect {
                    top_left: 100,
                    top_right: 100,
                    bottom_left: 100,
                    bottom_right: 100,
                }),
                volume_value: 8,
                is_support_change_volume: true,
                is_flip_fold: false,
                real_width: 1440,
                real_height: 3200,
                window_type: 0,
                public_key_encrypted: Vec::new(),
                is_support_sub_screen_with_lock: true,
                screen_on_hide_reason: 0,
            },
        ));
        let cfg_bytes = cfg.encode();
        assert_eq!(cfg_bytes[0], msg_type::SCREEN_CONFIGURATION_CHANGED);
        assert_eq!(MirrorCastMessage::decode(&cfg_bytes).unwrap(), cfg);
    }

    #[test]
    fn streaming_deframer_handles_split_and_concatenated_frames() {
        let m1 = MirrorCastMessage::Command(ProtoCommand {
            screen_id: 0,
            down: true,
            command_type: command_type::HOME,
        });
        let m2 = MirrorCastMessage::UpdateMirrorPort(ProtoMirrorPort {
            session_id: 99,
            screen_id: 0,
            port: 7236,
        });
        let mut combined = m1.encode();
        combined.extend_from_slice(&m2.encode());

        let mut deframer = MirrorMessageDeframer::new();
        deframer.push_bytes(&combined[..3]);
        assert!(deframer.next_message().unwrap().is_none());
        deframer.push_bytes(&combined[3..]);

        assert_eq!(deframer.next_message().unwrap(), Some(m1));
        assert_eq!(deframer.next_message().unwrap(), Some(m2));
        assert_eq!(deframer.next_message().unwrap(), None);
    }

    #[test]
    fn recent_apps_and_transparent_share_messages_roundtrip() {
        let req = MirrorCastMessage::RecentApps(ProtoRecentApps::request());
        let encoded = req.encode();
        assert_eq!(encoded, vec![0x48, 0x02, 0x00, 0x00, 0x00, 0x10, 0x01]);
        let decoded = MirrorCastMessage::decode(&encoded).unwrap();
        assert_eq!(decoded, req);

        // 对照官方 HyperConnectSDK：File.name 为包名、Data.content 为应用名、action=2 为响应、
        // AppInfo tag 3 为 phone_type、tag 4 为 fold_screen_state。
        let resp = ProtoRecentApps {
            data: Some(ProtoClipData {
                files: vec![ProtoClipDataFile {
                    url: String::new(),
                    name: "com.example.chat".into(),
                    size: 4,
                    icon_bytes: vec![0x89, b'P', b'N', b'G'],
                }],
                datas: vec![ProtoClipDataItem {
                    format: 0,
                    content: "示例聊天".into(),
                    text_type: String::new(),
                    flags: 0,
                    url: String::new(),
                }],
            }),
            action: RECENT_APPS_ACTION_RESPONSE,
            app_info: vec![ProtoAppInfo {
                package_name: "com.example.chat".into(),
                sub_screen_enabled: true,
                phone_type: 2,
                fold_screen_state: 1,
                support_out_screen: true,
            }],
        };
        let app_info_bytes = resp.app_info[0].encode_to_vec();
        // tag 3 (0x18) = phone_type(2), tag 4 (0x20) = fold_screen_state(1)
        assert!(app_info_bytes.windows(2).any(|w| w == [0x18, 0x02]));
        assert!(app_info_bytes.windows(2).any(|w| w == [0x20, 0x01]));
        assert!(resp.is_response());
        assert!(!ProtoRecentApps::request().is_response());

        let entries = resp.extract_recent_apps();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].package_name, "com.example.chat");
        assert_eq!(entries[0].app_name, "示例聊天");
        assert_eq!(entries[0].icon_bytes, vec![0x89, b'P', b'N', b'G']);
        assert_eq!(entries[0].phone_type, 2);
        assert_eq!(entries[0].fold_screen_state, 1);
        assert!(entries[0].sub_screen_enabled);
        assert!(entries[0].support_out_screen);

        let share_prep = MirrorCastMessage::ShareOpenScreen(ProtoShareOpenScreen::prepare(
            "com.tencent.mm",
            "com.tencent.mm.ui.tools.ShareImgUI",
            "android.intent.action.SEND",
            "image/*",
            1001,
            1080,
            2400,
        ));
        assert_eq!(
            MirrorCastMessage::decode(&share_prep.encode()).unwrap(),
            share_prep
        );

        let cross_share = MirrorCastMessage::CrossFileShare(ProtoCrossFileShare::start(
            1001,
            vec![ProtoClipDataFile {
                url: "/tmp/a.jpg".into(),
                name: "a.jpg".into(),
                size: 1024,
                icon_bytes: Vec::new(),
            }],
        ));
        assert_eq!(
            MirrorCastMessage::decode(&cross_share.encode()).unwrap(),
            cross_share
        );
    }

    #[test]
    fn trust_and_mirror_call_key_on_create_flow() {
        let trust = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status());
        let trust_bytes = trust.encode();
        assert_eq!(trust_bytes[0], msg_type::TRUST);
        assert_eq!(MirrorCastMessage::decode(&trust_bytes).unwrap(), trust);

        let mut key_bytes_vec: Vec<i32> = b"0123456789abcdef".iter().map(|&b| b as i32).collect();
        key_bytes_vec.push(0);
        key_bytes_vec.extend(b"fedcba9876543210".iter().map(|&b| b as i32));
        let json_payload = serde_json::json!({ "keyBytes": key_bytes_vec }).to_string();
        let simple_ev = ProtoSimpleEvent {
            session_id: 777,
            event: 22,
            value: Some(proto_simple_event::Value::VStr(json_payload)),
        };
        let extracted = simple_ev.extract_mirror_call_key().expect("call key");
        assert_eq!(extracted.aes_key, b"0123456789abcdef");
        assert_eq!(extracted.auth_key, b"0123456789abcdef");
        assert_eq!(extracted.aes_iv, b"fedcba9876543210");

        let svc = MirrorCastChannelService::new("PC_01", "MacBook");
        svc.set_peer_ip("192.168.1.88", "192.168.1.88");
        let ev_replies = svc
            .handle_message("192.168.1.88", MirrorCastMessage::SimpleEvent(simple_ev))
            .unwrap();
        assert!(ev_replies.is_empty());

        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 777,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                ack: false,
                port: 7236,
                width: 1080,
                height: 2400,
                support: true,
                full_screen: false,
                on_create_from: 0,
                app_id: String::new(),
                support_max: 1,
                phone_screen_type: 0,
                is_landscape: false,
                app_name: String::new(),
                app_icon: Vec::new(),
                screenshot: Vec::new(),
                rounded_corner_radius: None,
                volume_value: 0,
                is_support_change_volume: true,
                is_flip_fold: false,
                real_width: 1080,
                real_height: 2400,
                window_type: 0,
                public_key_encrypted: Vec::new(),
                is_support_sub_screen_with_lock: true,
                screen_on_hide_reason: 0,
            },
        ));
        let create_replies = svc.handle_message("192.168.1.88", on_create).unwrap();
        assert_eq!(create_replies.len(), 1);
        assert_eq!(
            MirrorCastMessage::decode(&create_replies[0]).unwrap(),
            MirrorCastMessage::SimpleEvent(ProtoSimpleEvent::pad_sound_routing(777, true))
        );
        let screen_cfg = svc.screen_config("192.168.1.88", 0).expect("screen 0");
        assert_eq!(screen_cfg.miplay_auth_params, Some(extracted));
    }

    #[test]
    fn official_trust_frames_use_status_and_verify_field_numbers() {
        let query = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status_with_session(42));
        assert_eq!(
            query.encode(),
            vec![
                0x44, 0x0b, 0x00, 0x00, 0x00, 0x10, 0x2a, 0x1a, 0x07, 0x0a, 0x01, 0x01, 0x22,
                0x02, 0x04, 0x05,
            ]
        );

        let verify = MirrorCastMessage::Trust(ProtoTrust::verify_auth_status_with_session(43, 3));
        assert_eq!(
            verify.encode(),
            vec![
                0x44, 0x0e, 0x00, 0x00, 0x00, 0x08, 0x06, 0x10, 0x2b, 0x4a, 0x08, 0x08, 0x01,
                0x18, 0x01, 0x20, 0x03, 0x28, 0x01,
            ]
        );
    }

    #[test]
    fn locked_status_event_triggers_one_verify_action_while_unlocked_is_skipped() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Test Workstation");
        let make_status = |session_id, local_keyguard_status| {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code: 0,
                    local_keyguard_status,
                    remote_keyguard_status: 0,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility: 6,
                        enable_status: 1,
                        bind_status: 0,
                        local_risk: 3,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod {
                            method: 4,
                            strength: 2,
                        }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: Some(ProtoPasswordStatus {
                        features: Vec::new(),
                        support_version: 2,
                        compatibility: 6,
                        method: 3,
                        length: 6,
                    }),
                }),
                verify_action: None,
                verify_event: None,
            })
        };

        // 1. 手机未锁屏（local_keyguard_status = 0）时不发送 VerifyAction，避免多余身份认证弹窗。
        assert!(svc
            .handle_message("PEER_DEMO_01", make_status(99, 0))
            .unwrap()
            .is_empty());

        // 2. 手机锁屏（local_keyguard_status = 1）时发送 1 条官方 VerifyAction。
        let first = svc
            .handle_message("PEER_DEMO_01", make_status(100, 1))
            .unwrap();
        assert_eq!(first.len(), 1);
        let first_msg = MirrorCastMessage::decode(&first[0]).unwrap();
        match first_msg {
            MirrorCastMessage::Trust(trust) => {
                assert_eq!(trust.message_type, 6);
                assert_ne!(trust.session_id, 100);
                let action = trust.verify_action.expect("verify action");
                assert_eq!(action.feature, 1);
                assert!(action.unlock_ui);
                assert_eq!(action.risk, 3);
                assert!(action.not_check_setting);
            }
            other => panic!("expected VerifyAction, got {other:?}"),
        }

        // 3. 同一锁屏周期内，无论相同会话号或更换新会话号重推锁屏状态，均不再重复发送 VerifyAction。
        assert!(svc
            .handle_message("PEER_DEMO_01", make_status(100, 1))
            .unwrap()
            .is_empty());
        assert!(svc
            .handle_message("PEER_DEMO_01", make_status(101, 1))
            .unwrap()
            .is_empty());

        // VerifyEvent 仅记日志且不复位锁屏待验证状态。
        let verify_event = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 7,
            session_id: 101,
            status_action: None,
            status_event: None,
            verify_action: None,
            verify_event: Some(ProtoVerifyEvent {
                feature: 1,
                code: 0,
            }),
        });
        assert!(svc
            .handle_message("PEER_DEMO_01", verify_event)
            .unwrap()
            .is_empty());

        // 4. 收到已解锁状态复位锁屏周期后，再次锁屏应发送 1 条新的 VerifyAction。
        assert!(svc
            .handle_message("PEER_DEMO_01", make_status(102, 0))
            .unwrap()
            .is_empty());
        let next = svc
            .handle_message("PEER_DEMO_01", make_status(103, 1))
            .unwrap();
        assert_eq!(next.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&next[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 6,
                verify_action: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn scaled_corner_radii_tracks_device_aspect_and_rotation() {
        let mut cfg = MirrorScreenDisplayConfig {
            session_id: 1,
            screen_id: 0,
            uses_window_auth: false,
            authorized_app_relay: false,
            signaling_lease: None,
            rtsp_port: 7236,
            width: 1080,
            height: 2400,
            real_width: 1440,
            real_height: 3200,
            is_landscape: false,
            is_flip_fold: false,
            full_screen: false,
            app_id: String::new(),
            app_name: String::new(),
            rounded_corner_radius: Some(ScreenCornerRect {
                top_left: 108,
                top_right: 120,
                bottom_left: 96,
                bottom_right: 84,
            }),
            miplay_auth_params: None,
        };

        // 竖屏按短边 540 / 1080 = 0.5 等比缩放
        let portrait = cfg.scaled_corner_radii(540.0, 1200.0).expect("radii");
        assert_eq!(portrait, [54.0, 60.0, 48.0, 42.0]);

        // 视频旋转为横屏但配置尚未更新时，按逆时针 90° 映射四角：(tr, br, tl, bl)
        let rotated = cfg
            .scaled_corner_radii(1200.0, 540.0)
            .expect("rotated radii");
        assert_eq!(rotated, [60.0, 42.0, 54.0, 48.0]);

        // 四角全 0 时返回 None 以触发默认圆角回退
        cfg.rounded_corner_radius = Some(ScreenCornerRect {
            top_left: 0,
            top_right: 0,
            bottom_left: 0,
            bottom_right: 0,
        });
        assert_eq!(cfg.scaled_corner_radii(540.0, 1200.0), None);
    }

    #[test]
    fn phone_initiated_prepare_advanced_mirror_replies_and_opens_screen() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Linux Desktop");
        let prepare_req = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 1_794_236_738_456,
            event: 16, // EVENT_PREPARE_ADVANCED_CONNECTION
            value: Some(proto_simple_event::Value::VUint32(2)), // REASON_PREPARE_ADVANCED_FOR_SCREEN_MIRROR
        });
        let replies = svc
            .handle_message("192.168.49.1", prepare_req)
            .expect("handle EVENT_PREPARE_ADVANCED_CONNECTION");
        assert_eq!(replies.len(), 5);

        let r0 = MirrorCastMessage::decode(&replies[0]).expect("reply 0");
        assert_eq!(
            r0,
            MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                session_id: 1_794_236_738_456,
                event: 17, // EVENT_PREPARE_ADVANCED_CONNECTION_RESPONSE
                value: Some(proto_simple_event::Value::VUint32(1)), // RESULT_PREPARE_ADVANCED_SUCCESS
            })
        );
        assert_eq!(replies[1][0], msg_type::TRUST);
        assert_eq!(replies[2][0], msg_type::HANDSHAKE);

        let r3 = MirrorCastMessage::decode(&replies[3]).expect("reply 3");
        match r3 {
            MirrorCastMessage::ScreenAction(sa) => {
                assert_eq!(sa.action, screen_action::SYNC_SCREEN_INFO);
            }
            other => panic!("expected SYNC_SCREEN_INFO, got {other:?}"),
        }

        let r4 = MirrorCastMessage::decode(&replies[4]).expect("reply 4");
        match r4 {
            MirrorCastMessage::ScreenAction(sa) => {
                assert_eq!(sa.action, screen_action::OPEN_MIRROR_SCREEN);
                assert_eq!(sa.session_id, 1_794_236_738_456);
            }
            other => panic!("expected OPEN_MIRROR_SCREEN, got {other:?}"),
        }
    }

    #[test]
    fn coalesced_finger_move_replaces_unsent_move_while_preserving_down_and_up() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Linux Desktop");
        let down = MirrorCastMessage::Finger(ProtoFinger {
            session_id: 0,
            screen_id: 0,
            action: 0,
            coords: vec![FingerCoord {
                x: 100,
                y: 200,
                pointer_id: 0,
            }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        });
        let up = MirrorCastMessage::Finger(ProtoFinger {
            session_id: 0,
            screen_id: 0,
            action: 1,
            coords: vec![FingerCoord {
                x: 180,
                y: 260,
                pointer_id: 0,
            }],
            x_precision: 1.0,
            y_precision: 1.0,
            pointer_count: 1,
        });

        svc.queue_message_for("198.51.100.10", &down);
        svc.queue_coalesced_finger_move_for("198.51.100.10", 0, 120, 220, 0);
        svc.queue_coalesced_finger_move_for("198.51.100.10", 0, 150, 240, 0);
        svc.queue_coalesced_finger_move_for("198.51.100.10", 0, 175, 255, 0);
        svc.queue_message_for("198.51.100.10", &up);

        let drained = svc.drain_outbound_for("198.51.100.10");
        assert_eq!(drained.len(), 3, "expected DOWN + latest MOVE + UP");
        let m1 = MirrorCastMessage::decode(&drained[1]).expect("decode coalesced move");
        match m1 {
            MirrorCastMessage::Finger(f) => {
                assert_eq!(f.action, 2);
                assert_eq!(f.coords[0].x, 175);
                assert_eq!(f.coords[0].y, 255);
            }
            other => panic!("expected Finger MOVE, got {other:?}"),
        }
    }

    #[test]
    fn pad_sound_routing_encodes_explicit_vbool_and_on_create_emits_sound_routing() {
        // `route_to_sink = true` 必须显式编码 `oneof` tag 6 (`0x30, 0x00`)，使手机端收到 `booleanValue = false` 后将声音路由到电脑
        let ev_pc = ProtoSimpleEvent::pad_sound_routing(42, true);
        let raw_pc = ev_pc.encode_to_vec();
        assert!(
            raw_pc.windows(2).any(|w| w == [0x30, 0x00]),
            "expected explicit tag 6 = false (0x30, 0x00) in {raw_pc:02x?}"
        );
        let decoded_pc = ProtoSimpleEvent::decode(raw_pc.as_slice()).unwrap();
        assert_eq!(decoded_pc.event, 32);
        assert_eq!(
            decoded_pc.value,
            Some(proto_simple_event::Value::VBool(false))
        );

        let ev_phone = ProtoSimpleEvent::pad_sound_routing(42, false);
        let decoded_phone = ProtoSimpleEvent::decode(ev_phone.encode_to_vec().as_slice()).unwrap();
        assert_eq!(
            decoded_phone.value,
            Some(proto_simple_event::Value::VBool(true))
        );

        let svc = MirrorCastChannelService::new("DEV_PC_01", "Test Workstation");
        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 99,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                port: 7236,
                width: 1080,
                height: 2400,
                real_width: 1080,
                real_height: 2400,
                ..Default::default()
            },
        ));
        let replies = svc.handle_message("PEER_DEMO_01", on_create).unwrap();
        let has_sound_on = replies.iter().any(|frame| {
            matches!(
                MirrorCastMessage::decode(frame),
                Ok(MirrorCastMessage::SimpleEvent(ref ev))
                    if ev.event == 32
                        && ev.session_id == 99
                        && ev.value == Some(proto_simple_event::Value::VBool(false))
            )
        });
        assert!(
            has_sound_on,
            "ON_CREATE for screen 0 should emit EVENT_PAD_SOUND_ON"
        );
    }

    #[test]
    fn reject_channel_payload_fails_prepare_events_and_skips_screen_ready_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let svc = MirrorCastChannelService::new("DEV_PC_01", "Test Workstation");
        let ready_hits = Arc::new(AtomicUsize::new(0));
        let ready_hits_cb = Arc::clone(&ready_hits);
        svc.set_screen_ready_callback(Arc::new(move |_, _, _| {
            ready_hits_cb.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }));

        // 手机发起应用流转预备事件 (event = 16, reason = 1)
        let prepare_app = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
            session_id: 77,
            event: 16,
            value: Some(proto_simple_event::Value::VUint32(1)),
        })
        .encode();
        let replies = svc
            .reject_channel_payload("PEER_DEMO_01", &prepare_app)
            .unwrap();
        assert_eq!(replies.len(), 2);
        let mut saw_adv_fail = false;
        let mut saw_relay_fail = false;
        for frame in replies {
            if let Ok(MirrorCastMessage::SimpleEvent(ev)) = MirrorCastMessage::decode(&frame) {
                if ev.event == 17
                    && ev.session_id == 77
                    && ev.value == Some(proto_simple_event::Value::VUint32(0))
                {
                    saw_adv_fail = true;
                }
                if ev.event == 27
                    && ev.session_id == 77
                    && ev.value == Some(proto_simple_event::Value::VUint32(0))
                {
                    saw_relay_fail = true;
                }
            }
        }
        assert!(saw_adv_fail && saw_relay_fail);

        // 入站 ON_CREATE 同样被忽略，不会拉起投屏回调
        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 77,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                port: 7236,
                ..Default::default()
            },
        ))
        .encode();
        let ignored = svc
            .reject_channel_payload("PEER_DEMO_01", &on_create)
            .unwrap();
        assert!(ignored.is_empty());
        assert_eq!(ready_hits.load(AtomicOrdering::SeqCst), 0);
    }

    #[test]
    fn clearing_one_peer_does_not_clear_other_screen_sessions() {
        let svc = MirrorCastChannelService::new("DEV_PC_01", "Test Workstation");
        let hs =
            MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink("AABBCCDD", "Test Phone"))
                .encode();
        svc.handle_channel_payload("AABBCCDD", &hs).unwrap();
        assert!(svc.has_session_for("AABBCCDD"));
        svc.clear_session_for("fixture-other");
        assert!(svc.has_session_for("AABBCCDD"));
    }
}
