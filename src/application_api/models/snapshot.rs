//! 工作台总快照与聚合状态。

use super::*;

use crate::application_api::{events::Domain, DeviceProfileState, NotificationPreferences};
use std::collections::HashMap;
use std::sync::Arc;

/// 窗口可以跨帧保留旧快照。更新某个列表时只复制这个列表，互传进度不会复制历史正文和设备列表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SharedList<T>(Arc<Vec<T>>);

impl<T> SharedList<T> {
    pub(crate) fn shares_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: serde::Serialize> serde::Serialize for SharedList<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.as_ref().serialize(serializer)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for SharedList<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Vec::<T>::deserialize(deserializer).map(Self::from)
    }
}

impl<T> From<Arc<Vec<T>>> for SharedList<T> {
    fn from(items: Arc<Vec<T>>) -> Self {
        Self(items)
    }
}

impl<T> From<Vec<T>> for SharedList<T> {
    fn from(items: Vec<T>) -> Self {
        Self(Arc::new(items))
    }
}

impl<T> std::ops::Deref for SharedList<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Clone> std::ops::DerefMut for SharedList<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

// 每个字段只属于一个业务。沿用工作台的平铺读取方式，局部更新只比较、移动该业务的字段。
// 文档同时保留在两种快照上，序列化属性只用于参与 IPC 的业务状态。
macro_rules! states {
    ($($domain:ident($state:ident) {
        $(
            $(#[doc = $doc:literal])*
            $(#[serde($wire:meta)])?
            $field:ident: $ty:ty,
        )+
    })+) => {
        $(
            #[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
            pub(crate) struct $state {
                $(
                    $(#[doc = $doc])*
                    $(#[serde($wire)])?
                    pub $field: $ty,
                )+
            }
        )+

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct AppSnapshot { $($($(#[doc = $doc])* pub $field: $ty,)+)+ }

        #[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub(crate) enum Update {
            $($domain(Box<$state>),)+
            Tasks(Vec<(String, Option<MiShareTransferView>)>),
        }

        $(impl From<$state> for Update {
            fn from(value: $state) -> Self { Self::$domain(Box::new(value)) }
        })+

        impl Update {
            pub(crate) fn domain(&self) -> Domain {
                match self {
                    $(Self::$domain(_) => Domain::$domain,)+
                    Self::Tasks(_) => Domain::Transfer,
                }
            }

            pub(crate) fn apply(self, snapshot: &mut AppSnapshot) -> bool {
                match self {
                    $(Self::$domain(value) => {
                        if $(snapshot.$field == value.$field)&&+ { return false; }
                        $(snapshot.$field = value.$field;)+
                        true
                    },)+
                    Self::Tasks(tasks) => snapshot.merge_tasks(tasks),
                }
            }
        }
    };
}

states! {
    Account(AccountState) {
        logged_in: bool, account_user_id: String, account_nickname: String, account_avatar_path: Option<PathBuf>,
    }
    Device(DeviceState) {
        service_running: bool, transport_ready: bool, local_monitor_running: bool,
        phase: String, connected_device_count: usize, device_id: String,
        app_version: String, build_id: String, service_start_count: u64, pending_event_count: u64,
        diagnostic: Option<String>, last_error: Option<String>, devices: SharedList<DeviceInfo>,
        ble: BleView, p2p: P2pView, firewall: FirewallView,
    }
    Clipboard(ClipboardState) {
        history: SharedList<ClipboardItemView>, history_more: bool,
        history_clearable_count: usize, history_has_favorites: bool,
    }
    Transfer(TransferState) { transfers: SharedList<MiShareTransferView>, }
    Notification(NotificationState) {
        notifications: SharedList<NotificationHistoryView>, notifications_more: bool,
        notification_sources: SharedList<NotificationSource>,
    }
    Relay(RelayState) { notification_relay: Vec<ClientStatus>, }
    Settings(SettingsState) {
        device_profile: DeviceProfileState,
        device_name: String, tray_flash_enabled: bool,
        #[serde(flatten)]
        notification_preferences: NotificationPreferences,
        cross_device_flow_enabled: bool, notification_relay_enabled: bool, mirror_relay_enabled: bool,
        spoof_as_pad: bool, history_persistence_enabled: bool, history_ttl_seconds: i32,
        autostart_enabled: bool,
        #[serde(default)]
        windows_context_menu_enabled: bool,
        #[serde(default)]
        windows_sendto_enabled: bool,
        clipboard_sync_enabled: bool, mishare_save_dir: String,
        language: crate::i18n::LanguagePreference,
    }
    Ring(RingState) {
        ringfind_active: bool, ringfind_operations: Vec<RingOperation>,
        ringfind_status_event_id: u64, ringfind_status_message: Option<String>,
    }
    Mirror(MirrorSnapshot) {
        mirror_active: bool, mirror_device: Option<String>,
        /// 活跃窗口的设备标识与地址别名，不能作为独立会话的主键。
        mirror_devices: Vec<String>, mirror_sessions: Vec<MirrorSession>,
        mirror_operation_states: HashMap<String, MirrorState>, mirror_video_frames: u64,
        /// 兼容尚未分配屏幕编号的设备级媒体统计。
        mirror_device_frames: HashMap<String, u64>, mirror_audio_enabled: bool,
        mirror_device_audio: HashMap<String, bool>, recent_apps: Vec<RecentAppView>,
    }
    Hotspot(HotspotState) { hotspot_devices: Vec<HotspotDeviceView>, }
    Updater(UpdaterState) { updater: crate::host::updater::UpdaterView, }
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
            devices: Vec::new().into(),
            history: Vec::new().into(),
            history_more: false,
            history_clearable_count: 0,
            history_has_favorites: false,
            transfers: Vec::new().into(),
            notifications: Vec::new().into(),
            notifications_more: false,
            notification_sources: Vec::new().into(),
            notification_relay: Vec::new(),
            notification_preferences: NotificationPreferences::default(),
            tray_flash_enabled: true,
            cross_device_flow_enabled: true,
            notification_relay_enabled: true,
            mirror_relay_enabled: true,
            history_persistence_enabled: true,
            spoof_as_pad: false,
            device_profile: DeviceProfileState::default(),
            history_ttl_seconds: crate::host::config::DEFAULT_TTL_SECONDS as i32,
            autostart_enabled: false,
            windows_context_menu_enabled: false,
            windows_sendto_enabled: false,
            clipboard_sync_enabled: true,
            mishare_save_dir: String::new(),
            language: crate::i18n::LanguagePreference::default(),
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
            mirror_sessions: Vec::new(),
            mirror_operation_states: Default::default(),
            mirror_video_frames: 0,
            mirror_device_frames: std::collections::HashMap::new(),
            mirror_audio_enabled: true,
            mirror_device_audio: std::collections::HashMap::new(),
            hotspot_devices: Vec::new(),
            recent_apps: Vec::new(),
            ble: BleView::default(),
            p2p: P2pView::default(),
            firewall: FirewallView::default(),
            updater: crate::host::updater::UpdaterView::default(),
        }
    }
}

impl AppSnapshot {
    fn merge_tasks(&mut self, tasks: Vec<(String, Option<MiShareTransferView>)>) -> bool {
        let mut changed = false;
        for (id, task) in tasks {
            let index = self.transfers.iter().position(|row| row.transfer_id == id);
            match (index, task) {
                (Some(index), Some(row)) if self.transfers[index] != row => {
                    self.transfers[index] = row
                }
                (None, Some(row)) => self.transfers.push(row),
                (Some(index), None) => {
                    self.transfers.remove(index);
                }
                _ => continue,
            }
            changed = true;
        }
        if changed {
            self.transfers.sort_by(|a, b| {
                (a.is_complete || a.failed)
                    .cmp(&(b.is_complete || b.failed))
                    .then_with(|| b.start_time_ms.cmp(&a.start_time_ms))
                    .then_with(|| a.transfer_id.cmp(&b.transfer_id))
            });
        }
        changed
    }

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
        let active = |state: &MirrorState| {
            matches!(
                state,
                MirrorState::Negotiating | MirrorState::Streaming | MirrorState::Paused
            )
        };
        if let Some((_, state)) = self
            .mirror_operation_states
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(device_id))
        {
            return active(state);
        }
        if self
            .mirror_operation_states
            .iter()
            .any(|(id, state)| matches_candidate(id) && active(state))
        {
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
