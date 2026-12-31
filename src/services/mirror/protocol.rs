//! 小米妙享投屏控制协议及会话服务入口；线路模型、编解码和方向性分发分别组织。
use crate::host::device_profile::DeviceMode;
use crate::host::lock_policy::{CacheMutex, CriticalMutex, CriticalRwLock, LatchMutex};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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

/// 显式跨端解锁请求的互斥阶段，避免多布尔字段组合出非法状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnlockPhase {
    /// 已创建请求，等待冷启动握手完成后提交显式 `StatusAction`。
    AwaitingStatusSend { status_session_id: u64 },
    /// 已提交显式 `StatusAction`，等待手机回传完整 `StatusEvent`。
    AwaitingStatus { status_session_id: u64 },
    /// 已下发 `BindAction`，等待手机回传 `BindEvent`。
    AwaitingBind { session_id: u64 },
    /// 已下发 `VerifyAction`，等待手机回传 `VerifyEvent`。
    AwaitingVerify { session_id: u64 },
    /// 已下发 `AuthAction`，等待手机回传 `AuthEvent`。
    AwaitingAuth { session_id: u64, method: i32 },
    /// 请求已结束，保存结果码（`0` 成功，正数为手机错误码，负数为本地哨兵错误码）。
    Completed(i32),
}

#[derive(Clone, Copy, Debug)]
struct UnlockRequest {
    phase: UnlockPhase,
    status_refreshes: u8,
    bind_completed: bool,
    verify_completed: bool,
}

/// 等待显式解锁请求的终止原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnlockWaitOutcome {
    Completed(i32),
    Stopped,
    TimedOut,
}

/// 单次投屏触发跨端解锁的独占槽位，按规范化对端键集合去重并记录本机认证是否已触发回焦。
#[derive(Clone, Debug)]
struct MirrorUnlockSlot {
    keys: std::collections::HashSet<String>,
    local_auth_focus_requested: bool,
}

pub(crate) const UNLOCK_CODE_UNSUPPORTED: i32 = -1001;
pub(crate) const UNLOCK_CODE_NOT_READY: i32 = -1002;
pub(crate) const UNLOCK_CODE_ROUTE_FAILED: i32 = -1003;

/// `com.xiaomi.mirror:cast` 业务通道服务处理器（对应 `p194y3/AbstractC1055j.java` 与 `CommonMessageHandler.java`）。
pub struct MirrorCastChannelService {
    local_device_id: LatchMutex<String>,
    local_device_mode: AtomicU32,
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
    /// 仅由桌面端显式解锁入口创建的跨端认证请求。普通投屏状态查询不创建该记录。
    unlock_requests: CriticalMutex<HashMap<String, UnlockRequest>>,
    unlock_revision: (Mutex<u64>, std::sync::Condvar),
    /// 桌面端主动发起投屏后短时武装的一次性锁屏自动解锁窗口（`peer_key -> deadline`）。
    auto_unlock_armed_until: LatchMutex<HashMap<String, std::time::Instant>>,
    /// 当前正由投屏流程（自动锁屏解锁或投屏窗小锁按钮）发起解锁的对端槽位表，
    /// 按单调令牌隔离各次解锁生命周期，供本机验证起止点通知主窗口保序守卫与投屏窗回焦。
    next_mirror_unlock_token: AtomicU64,
    mirror_unlock_peers: LatchMutex<HashMap<u64, MirrorUnlockSlot>>,
    outbound: LatchMutex<VecDeque<Vec<u8>>>,
    /// 按设备标识或对端 IP 隔离的反向控制与投屏信令出站队列，防止多设备并发投屏时控制包串流。
    outbound_by_peer: LatchMutex<HashMap<String, VecDeque<Vec<u8>>>>,
    on_screen_ready: LatchMutex<Option<MirrorScreenReadyCallback>>,
    on_screen_resize: LatchMutex<Option<MirrorScreenResizeCallback>>,
    on_screen_closed: LatchMutex<Option<MirrorScreenClosedCallback>>,
    on_unlock_requested: LatchMutex<Option<MirrorUnlockRequestCallback>>,
}

impl MirrorCastChannelService {
    pub fn new(local_device_id: impl Into<String>, local_device_name: impl Into<String>) -> Self {
        Self {
            local_device_id: LatchMutex::new(local_device_id.into()),
            local_device_mode: AtomicU32::new(DeviceMode::XiaomiPc.device_type()),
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
            unlock_requests: CriticalMutex::new(HashMap::new(), "跨端解锁请求表"),
            unlock_revision: (Mutex::new(0), std::sync::Condvar::new()),
            auto_unlock_armed_until: LatchMutex::new(HashMap::new()),
            next_mirror_unlock_token: AtomicU64::new(1),
            mirror_unlock_peers: LatchMutex::new(HashMap::new()),
            outbound: LatchMutex::new(VecDeque::new()),
            outbound_by_peer: LatchMutex::new(HashMap::new()),
            on_screen_ready: LatchMutex::new(None),
            on_screen_resize: LatchMutex::new(None),
            on_screen_closed: LatchMutex::new(None),
            on_unlock_requested: LatchMutex::new(None),
        }
    }

    /// 读取当前投屏通道绑定的本机设备身份（单一事实源）。
    pub(crate) fn local_device_mode(&self) -> DeviceMode {
        DeviceMode::from_device_type(self.local_device_mode.load(Ordering::Acquire))
            .unwrap_or(DeviceMode::XiaomiPc)
    }

    /// 同步当前投屏通道绑定的本机设备身份。
    pub(crate) fn set_local_device_mode(&self, mode: DeviceMode) {
        self.local_device_mode
            .store(mode.device_type(), Ordering::Release);
    }

    /// 当前投屏通道是否运行在 MacBook 身份下。
    pub(crate) fn is_macbook_sink(&self) -> bool {
        self.local_device_mode() == DeviceMode::MacBook
    }

    /// 仅在小米电脑身份（类型 4）下放行手机端返回的纯 `compatibility == 4`（`remote not tested`），
    /// `MacBook` 与 `XiaomiPad` 保持严格 `compatibility == 0` 校验。
    pub(crate) fn allows_remote_untested_unlock_compatibility(&self) -> bool {
        self.local_device_mode() == DeviceMode::XiaomiPc
    }

    /// 仅在旧代次结束后更换对外标识，投屏协议的接收端角色保持不变。
    pub(crate) fn replace_local_identity(&self, id: &str, mode: DeviceMode) {
        self.clear_sessions();
        self.peer_ips.lock().clear();
        self.recent_apps_peer_services.lock().clear();
        self.recent_apps_aliases.lock().clear();
        self.unlock_requests.teardown(|requests| requests.clear());
        self.auto_unlock_armed_until.with(|armed| armed.clear());
        self.mirror_unlock_peers.with(|peers| peers.clear());
        self.outbound.with(|q| q.clear());
        self.outbound_by_peer.with(|q| q.clear());
        self.local_device_id.with(|local| *local = id.to_owned());
        self.set_local_device_mode(mode);
    }

    /// 热更新本地设备名称（供设置页改名后同步到投屏握手）。
    pub fn set_local_device_name(&self, name: &str) {
        self.local_device_name.with(|guard| {
            guard.clear();
            guard.push_str(name);
        });
    }

    fn current_local_device_name(&self) -> String {
        let fallback = match self.local_device_mode() {
            DeviceMode::MacBook => "MacBook",
            DeviceMode::XiaomiPad => "Xiaomi Pad",
            DeviceMode::XiaomiPc | DeviceMode::OtherPc => "Xiaomi PC",
        };
        let name = self.local_device_name.with(|s| s.trim().to_owned());
        // 手机端会把缺失的可信设备名称直接格式化成 `null`。拒绝同样的占位值，
        // 确保握手至少携带一个可显示的本机名称。
        if name.is_empty()
            || name.eq_ignore_ascii_case("null")
            || name.eq_ignore_ascii_case("undefined")
        {
            fallback.to_owned()
        } else {
            name
        }
    }

    /// 构造投屏接收端建链握手帧（含本机名称），避免手机端认证界面显示 `null`。
    pub(crate) fn build_sink_handshake_frame(&self) -> Vec<u8> {
        let local_id = self.local_device_id.with(|id| id.clone());
        let local_name = self.current_local_device_name();
        MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(&local_id, &local_name))
            .encode()
    }

    /// 构造投屏接收端屏幕参数同步帧。
    pub(crate) fn build_sink_sync_screen_frame(&self) -> Vec<u8> {
        MirrorCastMessage::ScreenAction(ProtoScreenAction::sync_screen_info(
            self.default_sink_width,
            self.default_sink_height,
            self.default_sink_density,
        ))
        .encode()
    }

    /// 构造投屏接收端建链初始化三帧：`ProtoHandshake`、信任状态查询与 `SYNC_SCREEN_INFO`。
    ///
    /// 入站握手响应、应用流转冷启动以及 WLAN/P2P 主动出站建连均由此单一事实源生成，
    /// 先登记带名称的对端信息，再查询信任状态，避免手机端在认证界面显示 `null`。
    pub(crate) fn build_sink_bootstrap_frames(&self) -> Vec<Vec<u8>> {
        vec![
            self.build_sink_handshake_frame(),
            MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode(),
            self.build_sink_sync_screen_frame(),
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

    pub fn set_unlock_request_callback(&self, cb: MirrorUnlockRequestCallback) {
        self.on_unlock_requested.with(|slot| *slot = Some(cb));
    }

    /// 通过已注册的非阻塞回调请求后台发起跨端解锁（自动锁屏投屏或投屏窗口快捷按钮共用）。
    pub fn trigger_unlock(&self, peer_id: &str, source: &'static str) {
        if let Some(cb) = self.on_unlock_requested.with(|slot| slot.clone()) {
            cb(peer_id, source);
        }
    }

    /// 桌面端主动发起投屏后短时武装一次自动解锁（15 秒 TTL）。
    /// 若当前已存在存活信令租约且手机已处于锁屏态，则立即消费本次武装并异步触发解锁。
    pub(crate) fn arm_auto_unlock(&self, peer_id: &str) {
        if !self.local_device_mode().supports_phone_unlock() {
            return;
        }
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if key.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let deadline = now + std::time::Duration::from_secs(15);
        self.auto_unlock_armed_until.with(|armed| {
            armed.retain(|_, until| *until > now);
            armed.insert(key, deadline);
        });
        if self.is_phone_keyguard_locked_for(peer_id) && self.consume_auto_unlock(peer_id) {
            self.trigger_unlock(peer_id, "auto_lockscreen_mirror");
        }
    }

    /// 解除指定设备的锁屏自动解锁武装（例如手机起屏时已解锁、解锁完成或会话关闭）。
    pub(crate) fn disarm_auto_unlock(&self, peer_id: &str) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if key.is_empty() {
            return;
        }
        self.auto_unlock_armed_until.with(|armed| {
            armed.remove(&key);
        });
    }

    /// 原子消费一次仍在有效期内的锁屏自动解锁武装；仅当返回 `true` 时才应自动发起解锁。
    pub(crate) fn consume_auto_unlock(&self, peer_id: &str) -> bool {
        if !self.local_device_mode().supports_phone_unlock() {
            return false;
        }
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if key.is_empty() {
            return false;
        }
        let now = std::time::Instant::now();
        self.auto_unlock_armed_until.with(|armed| {
            armed.retain(|_, until| *until > now);
            armed.remove(&key).is_some_and(|until| until > now)
        })
    }

    /// 查询指定设备在当前存活投屏会话中是否处于锁屏态（`KEYGUARD_LOCK == true`）。
    pub fn is_phone_keyguard_locked_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        let Ok(sessions) = self.sessions.read() else {
            return false;
        };
        if keys.is_empty() {
            if sessions.len() == 1 {
                if let Some(sess) = sessions.values().next() {
                    return sess.signaling_lease_is_live() && sess.keyguard_locked;
                }
            }
            return false;
        }
        sessions.values().any(|sess| {
            sess.signaling_lease_is_live()
                && sess.keyguard_locked
                && keys.iter().any(|k| {
                    sess.peer_id.eq_ignore_ascii_case(k)
                        || sess
                            .peer_ip
                            .as_deref()
                            .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
                })
        })
    }

    /// 当前投屏窗口是否应展示快捷解锁按钮（本机身份支持跨端解锁且手机处于锁屏态）。
    pub fn can_quick_unlock_for(&self, target: &str) -> bool {
        self.local_device_mode().supports_phone_unlock()
            && self.is_phone_keyguard_locked_for(target)
    }

    /// 查询指定设备是否存在进行中的跨端解锁请求（支持设备 ID 或对端 IP 查询）。
    pub fn is_unlock_in_progress_for(&self, target: &str) -> bool {
        let keys = self.candidate_keys_for(target);
        let Ok(requests) = self.unlock_requests.lock() else {
            return false;
        };
        if keys.is_empty() {
            return requests
                .values()
                .any(|request| !matches!(request.phase, UnlockPhase::Completed(_)));
        }
        keys.iter().any(|k| {
            let canonical = crate::continuity::netbus::peer::canonical_peer_key(k);
            requests
                .get(&canonical)
                .is_some_and(|request| !matches!(request.phase, UnlockPhase::Completed(_)))
        })
    }

    /// 递增指定设备投屏窗口的焦点恢复代次，用于 macOS Touch ID 认证结束后收回投屏窗前台焦点。
    pub(crate) fn request_window_focus_for(&self, target: &str) {
        let keys = self.candidate_keys_for(target);
        let mut updated = false;
        if let Ok(mut sessions) = self.sessions.write() {
            if keys.is_empty() {
                if sessions.len() == 1 {
                    if let Some(sess) = sessions.values_mut().next() {
                        sess.focus_generation = sess.focus_generation.wrapping_add(1).max(1);
                        updated = true;
                    }
                }
            } else {
                for sess in sessions.values_mut() {
                    if keys.iter().any(|k| {
                        sess.peer_id.eq_ignore_ascii_case(k)
                            || sess
                                .peer_ip
                                .as_deref()
                                .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
                    }) {
                        sess.focus_generation = sess.focus_generation.wrapping_add(1).max(1);
                        updated = true;
                    }
                }
            }
        }
        if updated {
            self.notify_display_change();
        }
    }

    /// 收集指定目标关联的全部非空规范化对端键（在 `mirror_unlock_peers` 锁外解析）。
    fn mirror_unlock_canonical_keys(&self, target: &str) -> std::collections::HashSet<String> {
        let mut set = std::collections::HashSet::new();
        let canonical = crate::continuity::netbus::peer::canonical_peer_key(target);
        if !canonical.is_empty() {
            set.insert(canonical);
        }
        for k in self.candidate_keys_for(target) {
            let c = crate::continuity::netbus::peer::canonical_peer_key(&k);
            if !c.is_empty() {
                set.insert(c);
            }
        }
        set
    }

    /// 原子预约一次投屏触发的跨端解锁槽位；若该设备已有进行中的解锁或槽位冲突则返回 `None`。
    pub(crate) fn try_begin_mirror_unlock(&self, target: &str) -> Option<u64> {
        if self.is_unlock_in_progress_for(target) {
            return None;
        }
        let keys = self.mirror_unlock_canonical_keys(target);
        if keys.is_empty() {
            return None;
        }
        self.mirror_unlock_peers.with(|slots| {
            if slots.values().any(|slot| !slot.keys.is_disjoint(&keys)) {
                return None;
            }
            let token = self.next_mirror_unlock_token.fetch_add(1, Ordering::Relaxed);
            slots.insert(
                token,
                MirrorUnlockSlot {
                    keys,
                    local_auth_focus_requested: false,
                },
            );
            Some(token)
        })
    }

    /// 释放指定令牌对应的投屏解锁槽位，不影响其他设备或后续新槽位。
    pub(crate) fn end_mirror_unlock(&self, token: u64) {
        self.mirror_unlock_peers.with(|slots| {
            slots.remove(&token);
        });
    }

    /// 判断指定设备当前是否正由投屏流程发起跨端解锁。
    pub(crate) fn is_mirror_unlock_active(&self, target: &str) -> bool {
        let keys = self.mirror_unlock_canonical_keys(target);
        if keys.is_empty() {
            return false;
        }
        self.mirror_unlock_peers
            .with(|slots| slots.values().any(|slot| !slot.keys.is_disjoint(&keys)))
    }

    /// 标记匹配该设备的活跃投屏解锁槽位已在本机验证结束时触发过回焦，避免结果返回后二次递增代次。
    pub(crate) fn mark_mirror_unlock_focus_requested(&self, target: &str) -> bool {
        let keys = self.mirror_unlock_canonical_keys(target);
        if keys.is_empty() {
            return false;
        }
        self.mirror_unlock_peers.with(|slots| {
            let mut matched = false;
            for slot in slots.values_mut() {
                if !slot.keys.is_disjoint(&keys) {
                    slot.local_auth_focus_requested = true;
                    matched = true;
                }
            }
            matched
        })
    }

    /// 查询指定投屏解锁槽位是否已由本机验证回调触发过投屏窗回焦。
    pub(crate) fn was_mirror_unlock_focus_requested(&self, token: u64) -> bool {
        self.mirror_unlock_peers
            .with(|slots| slots.get(&token).is_some_and(|s| s.local_auth_focus_requested))
    }

    /// 查询指定设备当前投屏窗口的焦点恢复代次（`0` 表示尚未触发恢复请求）。
    pub(crate) fn window_focus_generation_for(&self, target: &str) -> u64 {
        let keys = self.candidate_keys_for(target);
        let Ok(sessions) = self.sessions.read() else {
            return 0;
        };
        if keys.is_empty() {
            if sessions.len() == 1 {
                return sessions
                    .values()
                    .next()
                    .map_or(0, |sess| sess.focus_generation);
            }
            return 0;
        }
        sessions
            .values()
            .filter(|sess| {
                keys.iter().any(|k| {
                    sess.peer_id.eq_ignore_ascii_case(k)
                        || sess
                            .peer_ip
                            .as_deref()
                            .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
                })
            })
            .map(|sess| sess.focus_generation)
            .max()
            .unwrap_or(0)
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

    /// 登记一次由桌面端明确发起的手机解锁请求，并返回是否成功占用该设备的请求槽。
    pub(crate) fn begin_unlock_request(&self, peer_id: &str, status_session_id: u64) -> bool {
        self.begin_unlock_request_with_status_sent(peer_id, status_session_id, false)
    }

    /// 登记显式解锁请求，可指定 `status_sent` 初始值以消除局域网快回包竞态。
    pub(crate) fn begin_unlock_request_with_status_sent(
        &self,
        peer_id: &str,
        status_session_id: u64,
        status_sent: bool,
    ) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if key.is_empty() || status_session_id == 0 {
            return false;
        }
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        if requests
            .get(&key)
            .is_some_and(|request| !matches!(request.phase, UnlockPhase::Completed(_)))
        {
            return false;
        }
        let phase = if status_sent {
            UnlockPhase::AwaitingStatus { status_session_id }
        } else {
            UnlockPhase::AwaitingStatusSend { status_session_id }
        };
        requests.insert(
            key,
            UnlockRequest {
                phase,
                status_refreshes: 0,
                bind_completed: false,
                verify_completed: false,
            },
        );
        true
    }

    /// 判断状态事件是否属于当前显式解锁查询，而不是通道建链时的普通查询。
    pub(crate) fn unlock_request_pending_for_status(
        &self,
        peer_id: &str,
        _status_session_id: u64,
    ) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| matches!(request.phase, UnlockPhase::AwaitingStatus { .. }))
    }

    /// 将请求推进到 `BindAction` 阶段，等待手机回传 `BindEvent`。
    pub(crate) fn mark_unlock_bind_sent(&self, peer_id: &str, session_id: u64) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        if session_id == 0 || !matches!(request.phase, UnlockPhase::AwaitingStatus { .. }) {
            return false;
        }
        request.phase = UnlockPhase::AwaitingBind { session_id };
        true
    }

    /// 判断 `BindEvent` 是否属于当前显式解锁绑定阶段。
    pub(crate) fn unlock_request_pending_for_bind(
        &self,
        peer_id: &str,
        _session_id: u64,
    ) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| matches!(request.phase, UnlockPhase::AwaitingBind { .. }))
    }

    /// `BindEvent` 成功后回到状态等待阶段，等待手机回传刷新后的 `StatusEvent`。
    pub(crate) fn complete_unlock_bind(&self, peer_id: &str) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        let UnlockPhase::AwaitingBind { session_id } = request.phase else {
            return false;
        };
        request.bind_completed = true;
        request.phase = UnlockPhase::AwaitingStatus {
            status_session_id: session_id,
        };
        true
    }

    /// 判断是否已经完成过一次绑定，避免手机持续返回未绑定时死循环。
    pub(crate) fn unlock_request_bind_completed(&self, peer_id: &str) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| {
                !matches!(request.phase, UnlockPhase::Completed(_)) && request.bind_completed
            })
    }

    /// 标记显式 StatusAction 已由当前信令租约提交，允许后续 StatusEvent 推进请求。
    pub(crate) fn mark_unlock_status_sent(&self, peer_id: &str) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        match request.phase {
            UnlockPhase::AwaitingStatusSend { status_session_id } => {
                request.phase = UnlockPhase::AwaitingStatus { status_session_id };
                true
            }
            UnlockPhase::AwaitingStatus { .. } => true,
            _ => false,
        }
    }

    /// 活动租约发送失败转冷启动时重置 `status_sent`，避免冷启动建链状态提前消费请求。
    pub(crate) fn reset_unlock_status_sent(&self, peer_id: &str) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if let Ok(mut requests) = self.unlock_requests.lock() {
            if let Some(request) = requests.get_mut(&key) {
                if let UnlockPhase::AwaitingStatus { status_session_id } = request.phase {
                    request.phase = UnlockPhase::AwaitingStatusSend { status_session_id };
                }
            }
        }
    }

    /// 为能力探测、绑定或 VerifyEvent 之后的官方状态重查腾出请求阶段。
    pub(crate) fn refresh_unlock_status(&self, peer_id: &str, session_id: u64) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        if session_id == 0
            || request.status_refreshes >= 3
            || !matches!(request.phase, UnlockPhase::AwaitingStatus { .. })
        {
            return false;
        }
        request.phase = UnlockPhase::AwaitingStatus {
            status_session_id: session_id,
        };
        request.status_refreshes += 1;
        true
    }

    /// 查询某设备是否存在尚未完成的显式解锁请求。
    pub(crate) fn unlock_request_pending(&self, peer_id: &str) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| !matches!(request.phase, UnlockPhase::Completed(_)))
    }

    /// 记录手机返回的认证结果，并唤醒等待该请求的运行时命令。
    pub(crate) fn complete_unlock_request(&self, peer_id: &str, code: i32) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if let Ok(mut requests) = self.unlock_requests.lock() {
            if let Some(request) = requests.get_mut(&key) {
                if !matches!(request.phase, UnlockPhase::Completed(_)) {
                    request.phase = UnlockPhase::Completed(code);
                }
            }
        }
        if let Ok(mut revision) = self.unlock_revision.0.lock() {
            *revision = revision.wrapping_add(1).max(1);
            self.unlock_revision.1.notify_all();
        }
    }

    /// 将请求从状态查询阶段原子推进到 `AuthAction` 阶段，防止手机重发状态事件导致重复弹窗。
    pub(crate) fn mark_unlock_auth_sent(
        &self,
        peer_id: &str,
        session_id: u64,
        method: i32,
    ) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        if session_id == 0 || !matches!(request.phase, UnlockPhase::AwaitingStatus { .. }) {
            return false;
        }
        request.phase = UnlockPhase::AwaitingAuth { session_id, method };
        true
    }

    /// 将请求从状态查询阶段推进到 `VerifyAction` 阶段。
    pub(crate) fn mark_unlock_verify_sent(&self, peer_id: &str, session_id: u64) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        if session_id == 0 || !matches!(request.phase, UnlockPhase::AwaitingStatus { .. }) {
            return false;
        }
        request.phase = UnlockPhase::AwaitingVerify { session_id };
        true
    }

    /// VerifyEvent 成功后等待手机重新上报 StatusEvent，不能直接发送 AuthAction。
    pub(crate) fn complete_unlock_verify(&self, peer_id: &str) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let Ok(mut requests) = self.unlock_requests.lock() else {
            return false;
        };
        let Some(request) = requests.get_mut(&key) else {
            return false;
        };
        let UnlockPhase::AwaitingVerify { session_id } = request.phase else {
            return false;
        };
        request.verify_completed = true;
        request.phase = UnlockPhase::AwaitingStatus {
            status_session_id: session_id,
        };
        true
    }

    /// 判断是否已经完成过一次验证，避免手机仍返回风险态时重复弹出验证界面。
    pub(crate) fn unlock_request_verify_completed(&self, peer_id: &str) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| {
                !matches!(request.phase, UnlockPhase::Completed(_)) && request.verify_completed
            })
    }

    /// 判断 VerifyEvent 是否属于当前显式解锁请求。
    pub(crate) fn unlock_request_pending_for_verify(
        &self,
        peer_id: &str,
        _session_id: u64,
    ) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| matches!(request.phase, UnlockPhase::AwaitingVerify { .. }))
    }

    /// 判断认证事件是否属于当前显式解锁阶段。官方事件会重新分配 session_id，不能硬比会话号。
    pub(crate) fn unlock_request_pending_for_auth(
        &self,
        peer_id: &str,
        _session_id: u64,
    ) -> bool {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        self.unlock_requests
            .lock()
            .ok()
            .and_then(|requests| requests.get(&key).cloned())
            .is_some_and(|request| matches!(request.phase, UnlockPhase::AwaitingAuth { .. }))
    }

    /// 超时或取消时取出并移除未完成的显式解锁请求，按当前阶段生成对应的取消帧。
    pub(crate) fn take_pending_unlock_cancel(&self, peer_id: &str) -> Option<ProtoTrust> {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let request = self.unlock_requests.lock().ok()?.remove(&key)?;
        match request.phase {
            UnlockPhase::AwaitingAuth { session_id, method } => {
                Some(ProtoTrust::cancel_auth_unlock(session_id, method))
            }
            UnlockPhase::AwaitingBind { session_id } => {
                Some(ProtoTrust::cancel_bind_unlock(session_id))
            }
            UnlockPhase::AwaitingVerify { session_id } => {
                Some(ProtoTrust::cancel_verify_unlock(session_id))
            }
            UnlockPhase::AwaitingStatusSend { .. }
            | UnlockPhase::AwaitingStatus { .. }
            | UnlockPhase::Completed(_) => None,
        }
    }

    /// 等待显式解锁请求的最终认证结果。超时或停机时保留取消信息交由调用方清理。
    pub(crate) fn wait_unlock_request(
        &self,
        peer_id: &str,
        timeout: std::time::Duration,
        should_stop: impl Fn() -> bool,
    ) -> UnlockWaitOutcome {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let deadline = std::time::Instant::now() + timeout;
        let Ok(mut revision) = self.unlock_revision.0.lock() else {
            return UnlockWaitOutcome::Stopped;
        };
        loop {
            if should_stop() {
                return UnlockWaitOutcome::Stopped;
            }
            if let Ok(requests) = self.unlock_requests.lock() {
                match requests.get(&key).map(|request| request.phase) {
                    Some(UnlockPhase::Completed(code)) => {
                        return UnlockWaitOutcome::Completed(code);
                    }
                    None => {
                        return UnlockWaitOutcome::Completed(UNLOCK_CODE_ROUTE_FAILED);
                    }
                    Some(_) => {}
                }
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return UnlockWaitOutcome::TimedOut;
            }
            let Ok((next, _)) = self
                .unlock_revision
                .1
                .wait_timeout(revision, remaining.min(std::time::Duration::from_millis(80)))
            else {
                return UnlockWaitOutcome::Stopped;
            };
            revision = next;
        }
    }

    /// 清除指定设备的显式解锁状态，并唤醒可能仍在等待的调用方。
    pub(crate) fn clear_unlock_request(&self, peer_id: &str) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let removed = self
            .unlock_requests
            .lock()
            .ok()
            .and_then(|mut requests| requests.remove(&key))
            .is_some();
        if removed {
            if let Ok(mut revision) = self.unlock_revision.0.lock() {
                *revision = revision.wrapping_add(1).max(1);
                self.unlock_revision.1.notify_all();
            }
        }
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
        !self.is_macbook_sink()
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
        self.auto_unlock_armed_until.with(|armed| armed.clear());
        self.mirror_unlock_peers.with(|peers| peers.clear());
        if let Ok(mut requests) = self.unlock_requests.lock() {
            for request in requests.values_mut() {
                if !matches!(request.phase, UnlockPhase::Completed(_)) {
                    request.phase = UnlockPhase::Completed(UNLOCK_CODE_ROUTE_FAILED);
                }
            }
        }
        if let Ok(mut revision) = self.unlock_revision.0.lock() {
            *revision = revision.wrapping_add(1).max(1);
            self.unlock_revision.1.notify_all();
        }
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
            self.disarm_auto_unlock(peer);
            self.complete_unlock_request(peer, UNLOCK_CODE_ROUTE_FAILED);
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

    /// 在当前存活的投屏信令租约内发送业务帧。
    ///
    /// 手机端同一时间只允许一条 `com.xiaomi.mirror:cast` 逻辑通道。显式解锁
    /// 应优先复用这条已绑定租约，避免在投屏仍存活时再次发起 WLAN 子路由协商。
    /// 返回 `None` 表示没有可复用的存活租约，调用方才可以按需开通新通道。
    pub(crate) fn send_on_active_signaling(
        &self,
        peer: &str,
        payload: Vec<u8>,
    ) -> Option<Result<interconnect_core::sdk::DeliveryReceipt, interconnect_core::sdk::ChannelSendError>> {
        let sender = self
            .sessions
            .read()
            .ok()?
            .get(peer)
            .and_then(MirrorCastPeerSession::signaling_sender)
            .cloned()?;
        if !sender.is_open() {
            return None;
        }
        Some(sender.send_lease_bound(payload))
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
            if let Some(session) = sessions.remove(&key) {
                session.cancel_queued_auth_replies();
            }
            drop(sessions);
            self.disarm_auto_unlock(&key);
            self.disarm_auto_unlock(target);
            self.complete_unlock_request(&key, UNLOCK_CODE_ROUTE_FAILED);
            if !key.eq_ignore_ascii_case(target) {
                self.complete_unlock_request(target, UNLOCK_CODE_ROUTE_FAILED);
            }
            self.notify_display_change();
            return;
        }
        let mut removed_keys = Vec::new();
        sessions.retain(|pid, sess| {
            let remove = keys.iter().any(|k| {
                pid.eq_ignore_ascii_case(k)
                    || sess
                        .peer_ip
                        .as_deref()
                        .is_some_and(|ip| ip.eq_ignore_ascii_case(k))
            });
            if remove {
                sess.cancel_queued_auth_replies();
                removed_keys.push(pid.clone());
            }
            !remove
        });
        drop(sessions);
        for key in &removed_keys {
            self.disarm_auto_unlock(key);
            self.complete_unlock_request(key, UNLOCK_CODE_ROUTE_FAILED);
        }
        self.disarm_auto_unlock(target);
        self.complete_unlock_request(target, UNLOCK_CODE_ROUTE_FAILED);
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

    /// 查询指定设备主屏上报的非零物理圆角及参考尺寸，供同设备未单独上报圆角的子屏继承。
    /// 指定 `peer_id` 时严格按该设备查询，避免多设备场景跨机误继承。
    pub fn device_corner_radii(
        &self,
        peer_id: Option<&str>,
        target: &str,
    ) -> Option<(u32, u32, ScreenCornerRect)> {
        if let Some(pid) = peer_id {
            let sessions = self.sessions.read().ok()?;
            return sessions
                .get(pid)
                .and_then(MirrorCastPeerSession::inherited_corner_radii);
        }
        // 在获取 `sessions` 读锁前先解析候选键，避免同线程重入读锁以及与 `set_peer_ip` 产生锁序反转。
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
                if let Some(radii) = sess.inherited_corner_radii() {
                    return Some(radii);
                }
            }
        }
        if keys.is_empty() || sessions.len() == 1 {
            return sessions
                .values()
                .find_map(MirrorCastPeerSession::inherited_corner_radii);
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
        let ev_pc = ProtoSimpleEvent::pad_sound_routing(777, true);
        let raw_pc = ev_pc.encode_to_vec();
        // `route_to_sink = true` 必须显式编码 `oneof` tag 6 (`0x30, 0x00`)。
        assert!(
            raw_pc.windows(2).any(|w| w == [0x30, 0x00]),
            "expected explicit tag 6 = false (0x30, 0x00) in {raw_pc:02x?}"
        );
        assert_eq!(
            ProtoSimpleEvent::decode(ProtoSimpleEvent::pad_sound_routing(777, false).encode_to_vec().as_slice())
                .unwrap()
                .value,
            Some(proto_simple_event::Value::VBool(true))
        );
        assert_eq!(
            MirrorCastMessage::decode(&create_replies[0]).unwrap(),
            MirrorCastMessage::SimpleEvent(ev_pc)
        );
        let screen_cfg = svc.screen_config("192.168.1.88", 0).expect("screen 0");
        assert_eq!(screen_cfg.miplay_auth_params, Some(extracted));
    }

    #[test]
    fn sink_bootstrap_replaces_missing_device_name_before_trust_query() {
        let service = MirrorCastChannelService::new("FIXTURE_PC", "null");
        let frames = service.build_sink_bootstrap_frames();
        assert_eq!(frames.len(), 3);

        let handshake = MirrorCastMessage::decode(&frames[0]).unwrap();
        match handshake {
            MirrorCastMessage::Handshake(handshake) => {
                assert_eq!(handshake.device_name, "Xiaomi PC");
                assert_eq!(handshake.market_name, "Xiaomi PC");
            }
            other => panic!("期望先发送 Handshake，实际收到: {other:?}"),
        }
        assert!(matches!(
            MirrorCastMessage::decode(&frames[1]).unwrap(),
            MirrorCastMessage::Trust(_)
        ));
    }

    #[test]
    fn official_trust_frames_use_status_and_verify_field_numbers() {
        let query = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status_with_session(42));
        assert_eq!(
            query.encode(),
            vec![
                0x44, 0x07, 0x00, 0x00, 0x00, 0x10, 0x2a, 0x1a, 0x03, 0x0a, 0x01, 0x01,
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
    fn official_auth_and_bind_frames_roundtrip_with_expected_types() {
        let auth = MirrorCastMessage::Trust(ProtoTrust::auth_unlock_with_session(
            44, 4, 0, true, "{}", true,
        ));
        let decoded_auth = MirrorCastMessage::decode(&auth.encode()).unwrap();
        match decoded_auth {
            MirrorCastMessage::Trust(trust) => {
                assert_eq!(trust.message_type, 4);
                assert_eq!(trust.session_id, 44);
                let action = trust.auth_action.expect("auth action");
                assert_eq!(action.feature, 1);
                assert_eq!(action.method, 4);
                assert!(action.unlock_ui);
                assert_eq!(action.extras, "{}");
                assert!(action.not_check_setting);
            }
            other => panic!("期望 AuthAction，实际收到: {other:?}"),
        }

        let bind = MirrorCastMessage::Trust(ProtoTrust::bind_unlock_with_session(
            45, 3, true, false,
        ));
        let decoded_bind = MirrorCastMessage::decode(&bind.encode()).unwrap();
        match decoded_bind {
            MirrorCastMessage::Trust(trust) => {
                assert_eq!(trust.message_type, 2);
                assert_eq!(trust.session_id, 45);
                let action = trust.bind_action.expect("bind action");
                assert_eq!(action.feature, 1);
                assert_eq!(action.reason, 3);
                assert!(action.unlock_ui);
            }
            other => panic!("期望 BindAction，实际收到: {other:?}"),
        }

        let event = MirrorCastMessage::Trust(ProtoTrust::auth_event_with_session(46, 1, 0));
        let decoded_event = MirrorCastMessage::decode(&event.encode()).unwrap();
        match decoded_event {
            MirrorCastMessage::Trust(trust) => {
                assert_eq!(trust.message_type, 5);
                assert_eq!(trust.auth_event.expect("auth event").code, 0);
            }
            other => panic!("期望 AuthEvent，实际收到: {other:?}"),
        }
    }

    #[test]
    fn trust_status_event_does_not_trigger_cross_device_auth_during_mirror() {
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
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            })
        };

        // 无论手机已解锁、已锁屏还是状态未知，普通投屏都不能发出 VerifyAction。
        for (session_id, local_keyguard_status) in [(99, 0), (100, 1), (101, -1)] {
            assert!(svc
                .handle_message("PEER_DEMO_01", make_status(session_id, local_keyguard_status))
                .unwrap()
                .is_empty());
        }

        // 手机主动回传 VerifyEvent 时，普通投屏同样不改变任何认证状态。
        let verify_event = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 7,
            session_id: 101,
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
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
    }

    #[test]
    fn explicit_unlock_status_sends_auth_once_and_completes_from_auth_event() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request("PEER_UNLOCK_01", 200));
        let bootstrap_status = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 1,
            session_id: 199,
            status_action: None,
            status_event: Some(ProtoStatusEvent {
                code: 0,
                    local_keyguard_status: 1,
                remote_keyguard_status: 0,
                auth: Some(ProtoAuthStatus {
                    features: vec![1],
                    support_version: 2,
                    compatibility: 0,
                    enable_status: 1,
                    bind_status: 0,
                    local_risk: 0,
                    remote_risk: 0,
                    methods: vec![ProtoAuthMethod { method: 4, strength: 1 }],
                    support_unbind: 0,
                    remote_finger_locked: false,
                }),
                password: None,
            }),
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        });
        assert!(svc
            .handle_message("PEER_UNLOCK_01", bootstrap_status)
            .unwrap()
            .is_empty());
        assert!(svc.drain_outbound_for("PEER_UNLOCK_01").is_empty());
        assert!(svc.mark_unlock_status_sent("PEER_UNLOCK_01"));
        let status = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 1,
            // 官方事件会重新分配 session_id，不要求回显 StatusAction 会话号。
            session_id: 777,
            status_action: None,
            status_event: Some(ProtoStatusEvent {
                code: 0,
                local_keyguard_status: 0,
                remote_keyguard_status: 0,
                auth: Some(ProtoAuthStatus {
                    features: vec![1],
                    support_version: 2,
                    compatibility: 0,
                    enable_status: 1,
                    bind_status: 0,
                    local_risk: 0,
                    remote_risk: 0,
                    methods: vec![ProtoAuthMethod {
                        method: 4,
                        strength: 1,
                    }],
                    support_unbind: 0,
                    remote_finger_locked: false,
                }),
                password: None,
            }),
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        });
        assert!(svc
            .handle_message("PEER_UNLOCK_01", status.clone())
            .unwrap()
            .is_empty());
        let first = svc.drain_outbound_for("PEER_UNLOCK_01");
        assert_eq!(first.len(), 1);
        let auth_session_id;
        match MirrorCastMessage::decode(&first[0]).unwrap() {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 4,
                session_id,
                auth_action: Some(action),
                ..
            }) => {
                auth_session_id = session_id;
                assert!(!action.extras.is_empty());
                assert!(action.extras.contains("remoteSideTitle"));
            }
            other => panic!("期望 AuthAction，实际收到: {other:?}"),
        }
        assert!(svc
            .handle_message("PEER_UNLOCK_01", status)
            .unwrap()
            .is_empty());
        assert!(svc.drain_outbound_for("PEER_UNLOCK_01").is_empty());

        svc.handle_message(
            "PEER_UNLOCK_01",
            MirrorCastMessage::Trust(ProtoTrust::auth_event_with_session(auth_session_id + 1, 1, 0)),
        )
        .unwrap();
        assert_eq!(
            svc.wait_unlock_request("PEER_UNLOCK_01", std::time::Duration::ZERO, || false),
            UnlockWaitOutcome::Completed(0)
        );
    }

    #[test]
    fn explicit_unlock_missing_auth_status_completes_as_unsupported() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request("PEER_UNLOCK_MISSING_AUTH", 250));
        assert!(svc.mark_unlock_status_sent("PEER_UNLOCK_MISSING_AUTH"));
        let status = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 1,
            session_id: 251,
            status_action: None,
            status_event: Some(ProtoStatusEvent {
                code: 0,
                local_keyguard_status: 0,
                remote_keyguard_status: 0,
                auth: None,
                password: None,
            }),
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        });
        svc.handle_message("PEER_UNLOCK_MISSING_AUTH", status).unwrap();
        assert_eq!(
            svc.wait_unlock_request(
                "PEER_UNLOCK_MISSING_AUTH",
                std::time::Duration::ZERO,
                || false,
            ),
            UnlockWaitOutcome::Completed(UNLOCK_CODE_UNSUPPORTED)
        );
    }

    #[test]
    fn explicit_unlock_rechecks_compatibility_before_authentication() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request("PEER_UNLOCK_02", 300));
        assert!(svc.mark_unlock_status_sent("PEER_UNLOCK_02"));
        let status = |session_id, compatibility| {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code: 0,
                    local_keyguard_status: 0,
                    remote_keyguard_status: 0,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility,
                        enable_status: 1,
                        bind_status: 0,
                        local_risk: 0,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod { method: 4, strength: 1 }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: None,
                }),
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            })
        };

        svc.handle_message("PEER_UNLOCK_02", status(301, 6)).unwrap();
        let refresh = svc.drain_outbound_for("PEER_UNLOCK_02");
        assert_eq!(refresh.len(), 1);
        match MirrorCastMessage::decode(&refresh[0]).unwrap() {
            MirrorCastMessage::Trust(trust) => {
                assert_eq!(trust.message_type, 0);
                assert_eq!(trust.status_action.unwrap().event_mode, 1);
            }
            other => panic!("期望状态重查，实际收到: {other:?}"),
        }

        svc.handle_message("PEER_UNLOCK_02", status(302, 0)).unwrap();
        let auth = svc.drain_outbound_for("PEER_UNLOCK_02");
        assert_eq!(auth.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&auth[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust { message_type: 4, auth_action: Some(_), .. })
        ));
    }

    #[test]
    fn explicit_unlock_compatibility_4_allowed_only_for_xiaomi_pc() {
        let make_status = |session_id, compatibility, bind_status| {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code: 0,
                    local_keyguard_status: 0,
                    remote_keyguard_status: 0,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility,
                        enable_status: 1,
                        bind_status,
                        local_risk: 0,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod { method: 4, strength: 2 }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: None,
                }),
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            })
        };

        // 1. XiaomiPc 下纯 compatibility=4（remote not tested）允许继续绑定与认证。
        let pc_bind = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        pc_bind.set_local_device_mode(DeviceMode::XiaomiPc);
        assert!(pc_bind.begin_unlock_request("PEER_PC_BIND", 310));
        assert!(pc_bind.mark_unlock_status_sent("PEER_PC_BIND"));
        pc_bind
            .handle_message("PEER_PC_BIND", make_status(311, 4, 1))
            .unwrap();
        let bind_out = pc_bind.drain_outbound_for("PEER_PC_BIND");
        assert_eq!(bind_out.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&bind_out[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 2,
                bind_action: Some(_),
                ..
            })
        ));

        let pc_auth = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        pc_auth.set_local_device_mode(DeviceMode::XiaomiPc);
        assert!(pc_auth.begin_unlock_request("PEER_PC_AUTH", 320));
        assert!(pc_auth.mark_unlock_status_sent("PEER_PC_AUTH"));
        pc_auth
            .handle_message("PEER_PC_AUTH", make_status(321, 4, 0))
            .unwrap();
        let auth_out = pc_auth.drain_outbound_for("PEER_PC_AUTH");
        assert_eq!(auth_out.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&auth_out[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 4,
                auth_action: Some(_),
                ..
            })
        ));

        // 2. XiaomiPc 收到含其它错误位的 compatibility（5 = 1|4，8 = not support setting）仍严格拒绝。
        for (peer, compat) in [("PEER_PC_ERR5", 5), ("PEER_PC_ERR8", 8)] {
            let pc_err = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
            pc_err.set_local_device_mode(DeviceMode::XiaomiPc);
            assert!(pc_err.begin_unlock_request(peer, 330));
            assert!(pc_err.mark_unlock_status_sent(peer));
            pc_err
                .handle_message(peer, make_status(331, compat, 0))
                .unwrap();
            assert!(pc_err.drain_outbound_for(peer).is_empty());
            assert_eq!(
                pc_err.wait_unlock_request(peer, std::time::Duration::ZERO, || false),
                UnlockWaitOutcome::Completed(UNLOCK_CODE_UNSUPPORTED)
            );
        }

        // 3. MacBook 与 XiaomiPad 保持严格校验：compatibility=4 直接拒绝，compatibility=0 正常认证。
        for mode in [DeviceMode::MacBook, DeviceMode::XiaomiPad] {
            let strict = MirrorCastChannelService::new("STRICT_DEV", "Fixture Device");
            strict.replace_local_identity("STRICT_DEV", mode);
            assert!(strict.begin_unlock_request("PEER_STRICT_4", 340));
            assert!(strict.mark_unlock_status_sent("PEER_STRICT_4"));
            strict
                .handle_message("PEER_STRICT_4", make_status(341, 4, 0))
                .unwrap();
            assert!(strict.drain_outbound_for("PEER_STRICT_4").is_empty());
            assert_eq!(
                strict.wait_unlock_request("PEER_STRICT_4", std::time::Duration::ZERO, || false),
                UnlockWaitOutcome::Completed(UNLOCK_CODE_UNSUPPORTED)
            );

            assert!(strict.begin_unlock_request("PEER_STRICT_0", 350));
            assert!(strict.mark_unlock_status_sent("PEER_STRICT_0"));
            strict
                .handle_message("PEER_STRICT_0", make_status(351, 0, 0))
                .unwrap();
            let ok_out = strict.drain_outbound_for("PEER_STRICT_0");
            assert_eq!(ok_out.len(), 1);
            assert!(matches!(
                MirrorCastMessage::decode(&ok_out[0]).unwrap(),
                MirrorCastMessage::Trust(ProtoTrust {
                    message_type: 4,
                    auth_action: Some(_),
                    ..
                })
            ));
        }
    }

    #[test]
    fn explicit_unlock_verify_success_rechecks_status_before_authentication() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request("PEER_UNLOCK_03", 400));
        assert!(svc.mark_unlock_status_sent("PEER_UNLOCK_03"));
        let status = |session_id, local_risk| {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code: 0,
                    local_keyguard_status: 0,
                    remote_keyguard_status: 0,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility: 0,
                        enable_status: 1,
                        bind_status: 0,
                        local_risk,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod { method: 4, strength: 1 }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: None,
                }),
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            })
        };

        svc.handle_message("PEER_UNLOCK_03", status(401, 3)).unwrap();
        let verify = svc.drain_outbound_for("PEER_UNLOCK_03");
        assert_eq!(verify.len(), 1);
        let verify_session = match MirrorCastMessage::decode(&verify[0]).unwrap() {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 6,
                session_id,
                verify_action: Some(_),
                ..
            }) => session_id,
            other => panic!("期望 VerifyAction，实际收到: {other:?}"),
        };

        // VerifyEvent 成功后先发起新的状态查询，不能在同一回调中直接发送 AuthAction。
        let verify_event = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 7,
            session_id: verify_session.wrapping_add(1),
            status_action: None,
            status_event: None,
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: Some(ProtoVerifyEvent { feature: 1, code: 0 }),
        });
        svc.handle_message("PEER_UNLOCK_03", verify_event).unwrap();
        let refresh = svc.drain_outbound_for("PEER_UNLOCK_03");
        assert_eq!(refresh.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&refresh[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 0,
                status_action: Some(ProtoStatusAction { event_mode: 1, .. }),
                ..
            })
        ));

        svc.handle_message("PEER_UNLOCK_03", status(402, 0)).unwrap();
        let auth = svc.drain_outbound_for("PEER_UNLOCK_03");
        assert_eq!(auth.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&auth[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust { message_type: 4, auth_action: Some(_), .. })
        ));
    }

    #[test]
    fn explicit_unlock_ignores_auth_setting_only_status_and_waits_for_full_status() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request_with_status_sent("PEER_UNLOCK_04", 500, true));

        // 手机收到 event_mode=1 后先发 code=-2000（空 auth，仅含 enable_status），不得误判为不支持。
        let setting_only = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 1,
            session_id: 501,
            status_action: None,
            status_event: Some(ProtoStatusEvent {
                code: -2000,
                local_keyguard_status: 0,
                remote_keyguard_status: 0,
                auth: Some(ProtoAuthStatus {
                    features: vec![1],
                    support_version: 0,
                    compatibility: 0,
                    enable_status: 1,
                    bind_status: 0,
                    local_risk: 0,
                    remote_risk: 0,
                    methods: Vec::new(),
                    support_unbind: 0,
                    remote_finger_locked: false,
                }),
                password: None,
            }),
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        });
        svc.handle_message("PEER_UNLOCK_04", setting_only).unwrap();
        assert!(svc.drain_outbound_for("PEER_UNLOCK_04").is_empty());
        assert!(svc.unlock_request_pending("PEER_UNLOCK_04"));

        // 随后到达的完整 StatusEvent(code=0) 正常推进到 AuthAction。
        let full_status = MirrorCastMessage::Trust(ProtoTrust {
            message_type: 1,
            session_id: 502,
            status_action: None,
            status_event: Some(ProtoStatusEvent {
                code: 0,
                local_keyguard_status: 0,
                remote_keyguard_status: 0,
                auth: Some(ProtoAuthStatus {
                    features: vec![1],
                    support_version: 2,
                    compatibility: 0,
                    enable_status: 1,
                    bind_status: 0,
                    local_risk: 0,
                    remote_risk: 0,
                    methods: vec![ProtoAuthMethod { method: 4, strength: 2 }],
                    support_unbind: 0,
                    remote_finger_locked: false,
                }),
                password: None,
            }),
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        });
        svc.handle_message("PEER_UNLOCK_04", full_status).unwrap();
        let out = svc.drain_outbound_for("PEER_UNLOCK_04");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&out[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust { message_type: 4, auth_action: Some(_), .. })
        ));
    }

    #[test]
    fn explicit_unlock_rejects_unready_keyguard_status() {
        for (peer, local_kg, remote_kg) in [
            ("PEER_KG_1", 1, 0),
            ("PEER_KG_2", 2, 0),
            ("PEER_KG_3", 0, 1),
        ] {
            let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
            assert!(svc.begin_unlock_request_with_status_sent(peer, 600, true));
            let status = MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id: 601,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code: 0,
                    local_keyguard_status: local_kg,
                    remote_keyguard_status: remote_kg,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility: 0,
                        enable_status: 1,
                        bind_status: 0,
                        local_risk: 0,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod { method: 4, strength: 2 }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: None,
                }),
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            });
            svc.handle_message(peer, status).unwrap();
            assert_eq!(
                svc.wait_unlock_request(peer, std::time::Duration::ZERO, || false),
                UnlockWaitOutcome::Completed(UNLOCK_CODE_NOT_READY)
            );
        }
    }

    #[test]
    fn explicit_unlock_binds_before_authenticating_when_unbound() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request_with_status_sent("PEER_BIND_01", 700, true));

        let status = |session_id, bind_status| {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code: 0,
                    local_keyguard_status: 0,
                    remote_keyguard_status: 0,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility: 0,
                        enable_status: 0,
                        bind_status,
                        local_risk: 0,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod { method: 4, strength: 2 }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: None,
                }),
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            })
        };

        // 1. bind_status=1 -> 下发 BindAction(reason=0, not_check_setting=false)
        svc.handle_message("PEER_BIND_01", status(701, 1)).unwrap();
        let bind_out = svc.drain_outbound_for("PEER_BIND_01");
        assert_eq!(bind_out.len(), 1);
        let bind_sid = match MirrorCastMessage::decode(&bind_out[0]).unwrap() {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 2,
                session_id,
                bind_action: Some(action),
                ..
            }) => {
                assert!(!action.unbind);
                assert!(!action.cancel);
                assert_eq!(action.feature, 1);
                assert_eq!(action.reason, 0);
                assert!(action.unlock_ui);
                assert!(!action.not_check_setting);
                session_id
            }
            other => panic!("期望 BindAction，实际收到: {other:?}"),
        };

        // 2. BindEvent(code=0) -> 下发状态重查并进入等待 StatusEvent
        svc.handle_message(
            "PEER_BIND_01",
            MirrorCastMessage::Trust(ProtoTrust::bind_event_with_session(
                bind_sid + 1,
                1,
                0,
                false,
            )),
        )
        .unwrap();
        let refresh = svc.drain_outbound_for("PEER_BIND_01");
        assert_eq!(refresh.len(), 1);
        assert!(matches!(
            MirrorCastMessage::decode(&refresh[0]).unwrap(),
            MirrorCastMessage::Trust(ProtoTrust { message_type: 0, status_action: Some(_), .. })
        ));

        // 3. 绑定后 StatusEvent(bind_status=0) -> 下发 AuthAction
        svc.handle_message("PEER_BIND_01", status(702, 0)).unwrap();
        let auth_out = svc.drain_outbound_for("PEER_BIND_01");
        assert_eq!(auth_out.len(), 1);
        let auth_sid = match MirrorCastMessage::decode(&auth_out[0]).unwrap() {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 4,
                session_id,
                auth_action: Some(_),
                ..
            }) => session_id,
            other => panic!("期望 AuthAction，实际收到: {other:?}"),
        };

        // 4. AuthEvent(code=0) -> 完成解锁
        svc.handle_message(
            "PEER_BIND_01",
            MirrorCastMessage::Trust(ProtoTrust::auth_event_with_session(auth_sid + 1, 1, 0)),
        )
        .unwrap();
        assert_eq!(
            svc.wait_unlock_request("PEER_BIND_01", std::time::Duration::ZERO, || false),
            UnlockWaitOutcome::Completed(0)
        );
    }

    #[test]
    fn explicit_unlock_wakes_immediately_when_signaling_lease_closes() {
        use interconnect_core::sdk::protocol::session_registry::PluginRoutes;
        let svc = Arc::new(MirrorCastChannelService::new("PC_DEV_01", "Fixture PC"));
        let routes = PluginRoutes::default();
        let route = routes.register("PEER_CLOSE_01", MIRROR_CAST_FULL_SERVICE_NAME);
        let sender = route.sender();
        let lease = sender.lease_id().key();
        assert!(svc.bind_signaling_lease("PEER_CLOSE_01", &sender));
        assert!(svc.begin_unlock_request_with_status_sent("PEER_CLOSE_01", 800, true));

        let svc_bg = Arc::clone(&svc);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            svc_bg.close_signaling_lease("PEER_CLOSE_01", lease);
        });
        let start = std::time::Instant::now();
        let result = svc.wait_unlock_request(
            "PEER_CLOSE_01",
            std::time::Duration::from_secs(5),
            || false,
        );
        handle.join().unwrap();
        assert_eq!(result, UnlockWaitOutcome::Completed(UNLOCK_CODE_ROUTE_FAILED));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn explicit_unlock_cancel_produces_active_stage_cancel_frame() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request_with_status_sent("PEER_CANCEL_01", 900, true));
        assert!(svc.mark_unlock_auth_sent("PEER_CANCEL_01", 901, 5));
        let cancel = svc.take_pending_unlock_cancel("PEER_CANCEL_01").unwrap();
        assert_eq!(cancel.message_type, 4);
        assert_eq!(cancel.session_id, 901);
        let action = cancel.auth_action.unwrap();
        assert!(action.cancel);
        assert_eq!(action.method, 5);

        assert!(svc.begin_unlock_request_with_status_sent("PEER_CANCEL_02", 910, true));
        assert!(svc.mark_unlock_bind_sent("PEER_CANCEL_02", 911));
        let bind_cancel = svc.take_pending_unlock_cancel("PEER_CANCEL_02").unwrap();
        assert_eq!(bind_cancel.message_type, 2);
        assert_eq!(bind_cancel.session_id, 911);
        assert!(bind_cancel.bind_action.unwrap().cancel);
    }

    #[test]
    fn explicit_unlock_wakes_immediately_when_session_cleared_by_ip_or_peer_id() {
        use interconnect_core::sdk::protocol::session_registry::PluginRoutes;
        let svc = Arc::new(MirrorCastChannelService::new("PC_DEV_01", "Fixture PC"));
        svc.set_peer_ip("PEER_CLEAR_01", "192.0.2.42");
        let routes = PluginRoutes::default();
        let route = routes.register("PEER_CLEAR_01", MIRROR_CAST_FULL_SERVICE_NAME);
        assert!(svc.bind_signaling_lease("PEER_CLEAR_01", &route.sender()));
        assert!(svc.begin_unlock_request_with_status_sent("PEER_CLEAR_01", 920, true));

        let svc_bg = Arc::clone(&svc);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            // 传入对端 IP 清理会话时，也必须唤醒按 peer_id 登记的等待方。
            svc_bg.clear_session_for("192.0.2.42");
        });
        let start = std::time::Instant::now();
        let outcome = svc.wait_unlock_request(
            "PEER_CLEAR_01",
            std::time::Duration::from_secs(5),
            || false,
        );
        handle.join().unwrap();
        assert_eq!(outcome, UnlockWaitOutcome::Completed(UNLOCK_CODE_ROUTE_FAILED));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn explicit_unlock_fails_fast_when_status_refresh_budget_exhausted_after_bind_or_verify() {
        let make_status = |session_id, code, bind_status, local_risk| {
            MirrorCastMessage::Trust(ProtoTrust {
                message_type: 1,
                session_id,
                status_action: None,
                status_event: Some(ProtoStatusEvent {
                    code,
                    local_keyguard_status: 0,
                    remote_keyguard_status: 0,
                    auth: Some(ProtoAuthStatus {
                        features: vec![1],
                        support_version: 2,
                        compatibility: 0,
                        enable_status: 1,
                        bind_status,
                        local_risk,
                        remote_risk: 0,
                        methods: vec![ProtoAuthMethod { method: 4, strength: 2 }],
                        support_unbind: 0,
                        remote_finger_locked: false,
                    }),
                    password: None,
                }),
                bind_action: None,
                bind_event: None,
                auth_action: None,
                auth_event: None,
                verify_action: None,
                verify_event: None,
            })
        };

        // 1. 耗尽 3 次刷新配额后，BindEvent(code=0) 无法再重查状态时应立即失败，不得挂起等待超时。
        let svc_bind = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc_bind.begin_unlock_request_with_status_sent("PEER_EXHAUST_BIND", 930, true));
        for sid in 931..=933 {
            svc_bind
                .handle_message("PEER_EXHAUST_BIND", make_status(sid, 256, 0, 0))
                .unwrap();
        }
        let _ = svc_bind.drain_outbound_for("PEER_EXHAUST_BIND");
        svc_bind
            .handle_message("PEER_EXHAUST_BIND", make_status(934, 0, 1, 0))
            .unwrap();
        assert_eq!(svc_bind.drain_outbound_for("PEER_EXHAUST_BIND").len(), 1);
        svc_bind
            .handle_message(
                "PEER_EXHAUST_BIND",
                MirrorCastMessage::Trust(ProtoTrust::bind_event_with_session(935, 1, 0, false)),
            )
            .unwrap();
        assert_eq!(
            svc_bind.wait_unlock_request("PEER_EXHAUST_BIND", std::time::Duration::ZERO, || false),
            UnlockWaitOutcome::Completed(UNLOCK_CODE_NOT_READY)
        );

        // 2. 耗尽 3 次刷新配额后，VerifyEvent(code=0) 同样立即失败而不挂起。
        let svc_verify = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc_verify.begin_unlock_request_with_status_sent("PEER_EXHAUST_VERIFY", 940, true));
        for sid in 941..=943 {
            svc_verify
                .handle_message("PEER_EXHAUST_VERIFY", make_status(sid, 256, 0, 0))
                .unwrap();
        }
        let _ = svc_verify.drain_outbound_for("PEER_EXHAUST_VERIFY");
        svc_verify
            .handle_message("PEER_EXHAUST_VERIFY", make_status(944, 0, 0, 3))
            .unwrap();
        assert_eq!(svc_verify.drain_outbound_for("PEER_EXHAUST_VERIFY").len(), 1);
        svc_verify
            .handle_message(
                "PEER_EXHAUST_VERIFY",
                MirrorCastMessage::Trust(ProtoTrust {
                    message_type: 7,
                    session_id: 945,
                    status_action: None,
                    status_event: None,
                    bind_action: None,
                    bind_event: None,
                    auth_action: None,
                    auth_event: None,
                    verify_action: None,
                    verify_event: Some(ProtoVerifyEvent { feature: 1, code: 0 }),
                }),
            )
            .unwrap();
        assert_eq!(
            svc_verify.wait_unlock_request(
                "PEER_EXHAUST_VERIFY",
                std::time::Duration::ZERO,
                || false,
            ),
            UnlockWaitOutcome::Completed(UNLOCK_CODE_NOT_READY)
        );
    }

    #[test]
    fn explicit_unlock_wait_distinguishes_stopped_from_timeout() {
        let svc = MirrorCastChannelService::new("PC_DEV_01", "Fixture PC");
        assert!(svc.begin_unlock_request_with_status_sent("PEER_WAIT_01", 950, true));
        assert_eq!(
            svc.wait_unlock_request("PEER_WAIT_01", std::time::Duration::from_secs(5), || true),
            UnlockWaitOutcome::Stopped
        );
        assert_eq!(
            svc.wait_unlock_request("PEER_WAIT_01", std::time::Duration::ZERO, || false),
            UnlockWaitOutcome::TimedOut
        );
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
        assert_eq!(replies[1][0], msg_type::HANDSHAKE);
        assert_eq!(replies[2][0], msg_type::TRUST);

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
    fn keyguard_lock_triggers_auto_unlock_once_when_armed_and_clears_on_unlock() {
        let svc = MirrorCastChannelService::new("DEV_PC_LOCK", "Test Workstation");
        let peer = "PEER_LOCK_01";
        let events = Arc::new(Mutex::new(Vec::<(String, &'static str)>::new()));
        let capture = Arc::clone(&events);
        svc.set_unlock_request_callback(Arc::new(move |peer_id, source| {
            capture.lock().unwrap().push((peer_id.to_owned(), source));
        }));

        let send_keyguard = |locked: bool| {
            svc.handle_message(
                peer,
                MirrorCastMessage::ValueChanged(ProtoValueChanged {
                    value_type: ProtoValueChanged::VALUE_TYPE_KEYGUARD_LOCK,
                    screen_id: 0,
                    value: Some(proto_simple_event::Value::VBool(locked)),
                    ack: false,
                    is_sub_screen: false,
                }),
            )
            .unwrap();
        };

        // 1. 未武装时（例如手机主动发起投屏或会话中途锁屏），不自动触发解锁，但会记录锁屏态供窗口按钮显示。
        send_keyguard(true);
        assert!(svc.is_phone_keyguard_locked_for(peer));
        assert!(svc.can_quick_unlock_for(peer));
        assert!(events.lock().unwrap().is_empty());

        // 2. 手机已处于锁屏态且桌面端再次主动武装时，立即消费一次自动解锁。
        svc.arm_auto_unlock(peer);
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[(peer.to_string(), "auto_lockscreen_mirror")]
        );
        // 武装已消费，重复收到锁屏态不会二次弹窗。
        send_keyguard(true);
        assert_eq!(events.lock().unwrap().len(), 1);

        // 3. 手机解锁上报 KEYGUARD_LOCK = false 后，锁屏态清零。
        send_keyguard(false);
        assert!(!svc.is_phone_keyguard_locked_for(peer));
        assert!(!svc.can_quick_unlock_for(peer));

        // 4. 解锁状态下发起投屏武装，收到初始 KEYGUARD_LOCK = false 会解除武装，
        // 后续中途重新锁屏不会自动弹窗。
        svc.arm_auto_unlock(peer);
        send_keyguard(false);
        send_keyguard(true);
        assert!(svc.is_phone_keyguard_locked_for(peer));
        assert_eq!(events.lock().unwrap().len(), 1);

        // 5. AuthEvent(code = 0) 成功后立即清除锁屏态，窗口按钮立即消失。
        assert!(svc.begin_unlock_request_with_status_sent(peer, 10, true));
        assert!(svc.mark_unlock_auth_sent(peer, 11, 2));
        svc.handle_message(
            peer,
            MirrorCastMessage::Trust(ProtoTrust::auth_event_with_session(11, 1, 0)),
        )
        .unwrap();
        assert!(!svc.is_phone_keyguard_locked_for(peer));
        assert!(!svc.can_quick_unlock_for(peer));
    }

    #[test]
    fn keyguard_lock_other_pc_identity_disables_auto_and_quick_unlock() {
        let svc = MirrorCastChannelService::new("DEV_OTHER_PC", "Other PC");
        svc.set_local_device_mode(DeviceMode::OtherPc);
        let peer = "PEER_LOCK_02";
        let events = Arc::new(Mutex::new(Vec::<(String, &'static str)>::new()));
        let capture = Arc::clone(&events);
        svc.set_unlock_request_callback(Arc::new(move |peer_id, source| {
            capture.lock().unwrap().push((peer_id.to_owned(), source));
        }));

        svc.arm_auto_unlock(peer);
        svc.handle_message(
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

        assert!(svc.is_phone_keyguard_locked_for(peer));
        assert!(!svc.can_quick_unlock_for(peer));
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn focus_generation_increments_for_matching_peer_and_ip() {
        let svc = MirrorCastChannelService::new("DEV_PC_FOCUS", "Test Workstation");
        let peer = "PEER_FOCUS_01";
        svc.set_peer_ip(peer, "192.0.2.88");
        svc.handle_message(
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

        assert_eq!(svc.window_focus_generation_for(peer), 0);
        svc.request_window_focus_for(peer);
        assert_eq!(svc.window_focus_generation_for(peer), 1);
        assert_eq!(svc.window_focus_generation_for("192.0.2.88"), 1);
        svc.request_window_focus_for("192.0.2.88");
        assert_eq!(svc.window_focus_generation_for(peer), 2);
    }

    #[test]
    fn device_corner_radii_concurrent_reads_and_writes_do_not_deadlock() {
        let svc = Arc::new(MirrorCastChannelService::new("DEV_PC_CORNER", "Fixture PC"));
        let peer = "PEER_CORNER_01";
        let ip = "192.0.2.50";
        let expected_rect = ScreenCornerRect {
            top_left: 100,
            top_right: 100,
            bottom_left: 100,
            bottom_right: 100,
        };
        svc.set_peer_ip(peer, ip);
        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 501,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                ack: false,
                port: 7236,
                width: 1080,
                height: 2400,
                support: true,
                real_width: 1080,
                real_height: 2400,
                rounded_corner_radius: Some(expected_rect),
                ..Default::default()
            },
        ));
        svc.handle_message(peer, on_create).unwrap();
        let expected = Some((1080, 2400, expected_rect));
        assert_eq!(svc.device_corner_radii(Some(peer), ip), expected);
        assert_eq!(svc.device_corner_radii(None, ip), expected);

        let writer_svc = Arc::clone(&svc);
        let writer = std::thread::spawn(move || {
            for idx in 0..400u32 {
                writer_svc.set_peer_ip(peer, ip);
                writer_svc.set_peer_ip(
                    "PEER_CORNER_02",
                    if idx % 2 == 0 { "192.0.2.51" } else { "192.0.2.52" },
                );
                let _guard = writer_svc.sessions.write().unwrap();
            }
        });

        let reader_svc = Arc::clone(&svc);
        let reader = std::thread::spawn(move || {
            for _ in 0..400u32 {
                assert_eq!(reader_svc.device_corner_radii(None, ip), expected);
                assert_eq!(reader_svc.device_corner_radii(Some(peer), ip), expected);
            }
        });

        writer.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn mirror_unlock_slot_reserves_atomically_across_peer_id_and_ip() {
        let svc = MirrorCastChannelService::new("DEV_PC_SLOT", "Fixture PC");
        let peer = "PEER_SLOT_01";
        let ip = "192.0.2.61";
        svc.set_peer_ip(peer, ip);

        let token1 = svc
            .try_begin_mirror_unlock(peer)
            .expect("首次预约应成功返回令牌");
        assert!(svc.is_mirror_unlock_active(peer));
        assert!(svc.is_mirror_unlock_active(ip));
        assert_eq!(svc.try_begin_mirror_unlock(peer), None);
        assert_eq!(svc.try_begin_mirror_unlock(ip), None);

        let token2 = svc
            .try_begin_mirror_unlock("PEER_SLOT_02")
            .expect("不同设备可并发预约独立槽位");
        assert_ne!(token1, token2);

        // 释放其他令牌或未知令牌不得影响有效槽位。
        svc.end_mirror_unlock(token2);
        svc.end_mirror_unlock(token1.wrapping_add(999));
        assert!(svc.is_mirror_unlock_active(peer));
        assert!(svc.is_mirror_unlock_active(ip));
        assert!(!svc.is_mirror_unlock_active("PEER_SLOT_02"));

        // 释放原令牌后可再次预约。
        svc.end_mirror_unlock(token1);
        assert!(!svc.is_mirror_unlock_active(peer));
        assert!(!svc.is_mirror_unlock_active(ip));
        let token3 = svc
            .try_begin_mirror_unlock(ip)
            .expect("释放后按 IP 应可重新预约");
        assert!(svc.is_mirror_unlock_active(peer));
        svc.end_mirror_unlock(token3);
    }

    #[test]
    fn mirror_unlock_focus_requested_tracks_peer_id_and_ip() {
        let svc = MirrorCastChannelService::new("DEV_PC_FOCUS_SLOT", "Fixture PC");
        let peer = "PEER_FOCUS_SLOT_01";
        let ip = "192.0.2.62";
        svc.set_peer_ip(peer, ip);

        let token = svc.try_begin_mirror_unlock(peer).unwrap();
        assert!(!svc.was_mirror_unlock_focus_requested(token));
        assert!(!svc.mark_mirror_unlock_focus_requested("PEER_UNRELATED"));
        assert!(!svc.was_mirror_unlock_focus_requested(token));
        assert!(svc.mark_mirror_unlock_focus_requested(ip));
        assert!(svc.was_mirror_unlock_focus_requested(token));
        svc.end_mirror_unlock(token);
        assert!(!svc.was_mirror_unlock_focus_requested(token));

        let token_by_ip = svc.try_begin_mirror_unlock(ip).unwrap();
        assert!(!svc.was_mirror_unlock_focus_requested(token_by_ip));
        assert!(svc.mark_mirror_unlock_focus_requested(peer));
        assert!(svc.was_mirror_unlock_focus_requested(token_by_ip));
        svc.end_mirror_unlock(token_by_ip);
    }
}
