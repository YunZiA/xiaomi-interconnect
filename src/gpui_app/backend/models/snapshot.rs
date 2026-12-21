//! 工作台总快照与聚合状态。

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSnapshot {
    pub logged_in: bool,
    pub service_running: bool,
    pub transport_ready: bool,
    pub local_monitor_running: bool,
    pub phase: String,
    pub connected_device_count: usize,
    pub device_name: String,
    pub device_id: String,
    pub app_version: String,
    pub build_id: String,
    pub service_start_count: u64,
    pub pending_event_count: u64,
    pub diagnostic: Option<String>,
    pub last_error: Option<String>,
    pub devices: Vec<SyncDeviceView>,
    pub history: Vec<ClipboardItemView>,
    pub transfers: Vec<MiShareTransferView>,
    pub notifications: Vec<NotificationHistoryView>,
    pub notification_relay: Vec<crate::services::notify_trans::ClientStatus>,
    pub notifications_enabled: bool,
    pub tray_flash_enabled: bool,
    /// 跨设备流转总开关。
    pub cross_device_flow_enabled: bool,
    /// 跨设备通知流转分项开关。
    pub notification_relay_enabled: bool,
    /// 投屏与应用流转分项开关。
    pub mirror_relay_enabled: bool,
    pub spoof_as_pad: bool,
    pub history_persistence_enabled: bool,
    pub history_ttl_seconds: i32,
    pub autostart_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub mishare_save_dir: String,
    pub account_user_id: String,
    pub account_nickname: String,
    pub account_avatar_path: Option<PathBuf>,
    pub ringfind_active: bool,
    pub ringfind_operations: Vec<crate::services::ringfind::remote_state::RemoteRingSnapshot>,
    pub ringfind_status_event_id: u64,
    pub ringfind_status_message: Option<String>,
    pub mirror_active: bool,
    pub mirror_device: Option<String>,
    /// 当前所有处于活跃投屏状态的设备标识（含 `device_id`、IP 及 `ip:port`）。
    pub mirror_devices: Vec<String>,
    pub mirror_operation_states: std::collections::HashMap<String, crate::services::mirror::session::CastSessionState>,
    pub mirror_video_frames: u64,
    /// 按设备标识或 IP 统计的投屏接收帧数。
    pub mirror_device_frames: std::collections::HashMap<String, u64>,
    /// 主投屏流当前是否在电脑端播放音频。
    pub mirror_audio_enabled: bool,
    /// 按设备标识或 IP 记录的电脑端投屏音频播放状态。
    pub mirror_device_audio: std::collections::HashMap<String, bool>,
    pub hotspot_devices: Vec<HotspotDeviceView>,
    pub recent_apps: Vec<RecentAppView>,
    /// BLE 能力与运行时状态（诊断页与复制诊断使用）。
    pub ble: BleView,
    /// Wi-Fi Direct 能力与运行时状态（诊断页与复制诊断使用）。
    pub p2p: P2pView,
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            logged_in: false,
            service_running: false,
            transport_ready: false,
            local_monitor_running: false,
            phase: "initializing".to_owned(),
            connected_device_count: 0,
            device_name: crate::paths::platform_name().to_owned(),
            device_id: String::new(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            build_id: crate::runtime::runtime_build_id().to_owned(),
            service_start_count: 0,
            pending_event_count: 0,
            diagnostic: None,
            last_error: None,
            devices: Vec::new(),
            history: Vec::new(),
            transfers: Vec::new(),
            notifications: Vec::new(),
            notification_relay: Vec::new(),
            notifications_enabled: true,
            tray_flash_enabled: true,
            cross_device_flow_enabled: true,
            notification_relay_enabled: true,
            mirror_relay_enabled: true,
            history_persistence_enabled: true,
            spoof_as_pad: false,
            history_ttl_seconds: crate::host::config::DEFAULT_TTL_SECONDS as i32,
            autostart_enabled: false,
            clipboard_sync_enabled: true,
            mishare_save_dir: String::new(),
            account_user_id: String::new(),
            account_nickname: String::new(),
            account_avatar_path: None,
            ringfind_active: false,
            ringfind_operations: Vec::new(),
            ringfind_status_event_id: 0,
            ringfind_status_message: None,
            mirror_active: false,
            mirror_device: None,
            mirror_devices: Vec::new(),
            mirror_operation_states: Default::default(),
            mirror_video_frames: 0,
            mirror_device_frames: std::collections::HashMap::new(),
            mirror_audio_enabled: true,
            mirror_device_audio: std::collections::HashMap::new(),
            hotspot_devices: Vec::new(),
            recent_apps: Vec::new(),
            ble: BleView::default(),
            p2p: P2pView::default(),
        }
    }
}

impl AppSnapshot {
    /// 判断指定设备是否有可停止的投屏操作（包括正在协商的操作）。
    pub fn is_device_mirroring(&self, device_id: &str, ip_addresses: &[String]) -> bool {
        fn strip_port(s: &str) -> &str {
            let t = s.trim();
            if let Some((h, p)) = t.rsplit_once(':') {
                if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                    return h;
                }
            }
            t
        }
        let matches_candidate = |cand: &str| -> bool {
            let bare = strip_port(cand);
            if !device_id.is_empty()
                && (cand.eq_ignore_ascii_case(device_id) || bare.eq_ignore_ascii_case(device_id))
            {
                return true;
            }
            ip_addresses.iter().any(|ip| {
                let ip_bare = strip_port(ip);
                !ip_bare.is_empty()
                    && (cand.eq_ignore_ascii_case(ip_bare) || bare.eq_ignore_ascii_case(ip_bare))
            })
        };
        use crate::services::mirror::session::CastSessionState;
        let active = |state: &CastSessionState| matches!(state,
            CastSessionState::Negotiating | CastSessionState::Streaming | CastSessionState::Paused);
        if let Some((_, state)) = self.mirror_operation_states.iter().find(|(id, _)| id.eq_ignore_ascii_case(device_id)) {
            return active(state);
        }
        if self.mirror_operation_states.iter().any(|(id, state)| matches_candidate(id) && active(state)) {
            return true;
        }
        if self.mirror_devices.iter().any(|id| matches_candidate(id)) {
            return true;
        }
        if let Some(dev) = &self.mirror_device {
            if matches_candidate(dev) {
                return true;
            }
        }
        false
    }

    /// 获取指定设备当前的投屏已接收视频帧数。
    pub fn mirror_frames_for_device(&self, device_id: &str, ip_addresses: &[String]) -> u64 {
        for (k, &frames) in &self.mirror_device_frames {
            let bare = k
                .rsplit_once(':')
                .and_then(|(h, p)| {
                    if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                        Some(h)
                    } else {
                        None
                    }
                })
                .unwrap_or(k.as_str());
            if (!device_id.is_empty()
                && (k.eq_ignore_ascii_case(device_id) || bare.eq_ignore_ascii_case(device_id)))
                || ip_addresses.iter().any(|ip| {
                    !ip.is_empty() && (k.eq_ignore_ascii_case(ip) || bare.eq_ignore_ascii_case(ip))
                })
            {
                return frames;
            }
        }
        if self.mirror_devices.len() <= 1 {
            return self.mirror_video_frames;
        }
        0
    }

    /// 获取指定设备当前是否将镜像声音路由到电脑端播放（默认 `true`）。
    pub fn mirror_audio_for_device(&self, device_id: &str, ip_addresses: &[String]) -> bool {
        for (k, &enabled) in &self.mirror_device_audio {
            let bare = k
                .rsplit_once(':')
                .and_then(|(h, p)| {
                    if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                        Some(h)
                    } else {
                        None
                    }
                })
                .unwrap_or(k.as_str());
            if (!device_id.is_empty()
                && (k.eq_ignore_ascii_case(device_id) || bare.eq_ignore_ascii_case(device_id)))
                || ip_addresses.iter().any(|ip| {
                    !ip.is_empty() && (k.eq_ignore_ascii_case(ip) || bare.eq_ignore_ascii_case(ip))
                })
            {
                return enabled;
            }
        }
        self.mirror_audio_enabled
    }

    /// 查找指定设备的个人热点状态；忽略大小写匹配，若未命中且仅有一条热点记录则回退至该记录。
    pub fn hotspot_for_device(&self, device_id: &str) -> Option<&HotspotDeviceView> {
        if let Some(found) = self
            .hotspot_devices
            .iter()
            .find(|h| !device_id.is_empty() && h.device_id.eq_ignore_ascii_case(device_id))
        {
            return Some(found);
        }
        if self.devices.len() <= 1 {
            return self.hotspot_devices.first();
        }
        self.hotspot_devices
            .iter()
            .find(|h| h.device_id == "default")
    }

    /// 查找指定设备的手机最近任务应用列表；忽略大小写匹配，若对端会话未携带设备 ID 则回退返回全部缓存应用。
    pub fn recent_apps_for_device(&self, device_id: &str) -> Vec<RecentAppView> {
        let matched: Vec<RecentAppView> = self
            .recent_apps
            .iter()
            .filter(|a| !device_id.is_empty() && a.device_id.eq_ignore_ascii_case(device_id))
            .cloned()
            .collect();
        if !matched.is_empty() {
            return matched;
        }
        if self.devices.len() <= 1
            || self
                .recent_apps
                .iter()
                .all(|a| a.device_id.is_empty() || a.device_id == "default")
        {
            return self.recent_apps.clone();
        }
        Vec::new()
    }
}
