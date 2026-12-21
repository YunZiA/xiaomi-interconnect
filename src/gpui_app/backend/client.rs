use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::bail;
use reqwest::header::USER_AGENT;
use serde_json::{Value, json};

use super::models::{
    AppSnapshot, BleView, ClipboardItemView, HotspotDeviceView, MiShareTransferView,
    NotificationHistoryView, P2pView, RecentAppView, SyncDeviceView,
};
use super::passport::{PASSPORT_UA, XiaomiLoginCredential};

static PROFILE_MEM_CACHE: std::sync::Mutex<BTreeMap<String, (String, Option<PathBuf>)>> =
    std::sync::Mutex::new(BTreeMap::new());

fn fetch_and_cache_xiaomi_profile(user_id: &str) -> (String, Option<PathBuf>) {
    if user_id.is_empty() || user_id == "未登录" {
        return (String::new(), None);
    }
    if let Ok(guard) = PROFILE_MEM_CACHE.lock() {
        if let Some(cached) = guard.get(user_id) {
            return cached.clone();
        }
    }

    let cache_dir = crate::paths::default_data_directory().join("xiaomi");
    let _ = fs::create_dir_all(&cache_dir);
    let meta_path = cache_dir.join(format!("profile_{user_id}.json"));
    let avatar_path = cache_dir.join(format!("avatar_{user_id}.jpg"));

    if meta_path.is_file() && avatar_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&meta_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                let nick = val
                    .get("nickname")
                    .and_then(Value::as_str)
                    .unwrap_or(user_id)
                    .to_owned();
                let out = (nick, Some(avatar_path));
                if let Ok(mut guard) = PROFILE_MEM_CACHE.lock() {
                    guard.insert(user_id.to_owned(), out.clone());
                }
                return out;
            }
        }
    }

    let uid_owned = user_id.to_owned();
    let fetched = crate::runtime::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(8))
            .build()?;
        let url = format!("https://api.account.xiaomi.com/pass/usersCard?ids={uid_owned}");
        let resp = client
            .get(&url)
            .header(USER_AGENT, PASSPORT_UA)
            .send()
            .await?;
        let text = resp.text().await?;
        let trimmed = text.trim().strip_prefix("&&&START&&&").unwrap_or(text.trim());
        let val: Value = serde_json::from_str(trimmed)?;
        let item = val
            .get("data")
            .and_then(|d| d.get("list"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .cloned()
            .unwrap_or(Value::Null);
        let nickname = item
            .get("miliaoNick")
            .or_else(|| item.get("aliasNick"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&uid_owned)
            .to_owned();
        let icon_url = item
            .get("miliaoIcon")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut saved_avatar = None;
        if let Some(ref icon) = icon_url {
            if let Ok(img_resp) = client.get(icon).send().await {
                if img_resp.status().is_success() {
                    if let Ok(bytes) = img_resp.bytes().await {
                        if !bytes.is_empty() && fs::write(&avatar_path, &bytes).is_ok() {
                            saved_avatar = Some(avatar_path.clone());
                        }
                    }
                }
            }
        }
        let _ = fs::write(
            &meta_path,
            serde_json::to_string(&json!({ "nickname": nickname })).unwrap_or_default(),
        );
        Ok::<_, anyhow::Error>((nickname, saved_avatar))
    })
    .unwrap_or_else(|_| (user_id.to_owned(), None));

    if let Ok(mut guard) = PROFILE_MEM_CACHE.lock() {
        guard.insert(user_id.to_owned(), fetched.clone());
    }
    fetched
}

pub const RETENTION_OPTIONS: &[(i32, &str)] = &[
    (3600, "1 小时"),
    (43200, "12 小时"),
    (86400, "24 小时"),
    (604800, "7 天"),
    (2592000, "30 天"),
];


fn get_auto_launcher() -> anyhow::Result<auto_launch::AutoLaunch> {
    let current_exe = env::current_exe()?;
    let current_exe_str = current_exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("invalid current_exe path"))?;
    auto_launch::AutoLaunchBuilder::new()
        .set_app_name("XiaomiInterconnect")
        .set_app_path(current_exe_str)
        .set_args(&["--hidden"])
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

pub(super) fn is_autostart_enabled() -> bool {
    get_auto_launcher()
        .and_then(|a| a.is_enabled().map_err(Into::into))
        .unwrap_or(false)
}
static LOCAL_PREFS_CACHE: std::sync::Mutex<Option<(bool, bool, String)>> =
    std::sync::Mutex::new(None);

fn read_cached_local_prefs() -> (bool, bool, String) {
    if let Ok(guard) = LOCAL_PREFS_CACHE.lock() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }
    let prefs = (
        is_autostart_enabled(),
        crate::host::config::is_cross_device_clipboard_sync_enabled(),
        crate::host::config::resolve_download_dir()
            .to_string_lossy()
            .into_owned(),
    );
    if let Ok(mut guard) = LOCAL_PREFS_CACHE.lock() {
        *guard = Some(prefs.clone());
    }
    prefs
}

fn invalidate_local_prefs_cache() {
    if let Ok(mut guard) = LOCAL_PREFS_CACHE.lock() {
        *guard = None;
    }
}

#[derive(Clone)]
pub struct DaemonClient {
    runtime: std::sync::Arc<crate::runtime::Runtime>,
}

impl DaemonClient {
    pub fn new() -> Self {
        Self::try_new().expect("the runtime must be published before a backend client is created")
    }

    pub fn try_new() -> Option<Self> {
        crate::runtime::process_runtime().map(|runtime| Self { runtime })
    }

    pub fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let resp = self.runtime.dispatch_daemon_value(method, params);
        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "后台服务请求失败".to_string());
            bail!("{msg}")
        }
    }

    pub fn fetch_snapshot(&self) -> AppSnapshot {
        let (autostart_enabled, clipboard_sync_enabled, mishare_save_dir) =
            read_cached_local_prefs();
        let mut snap = AppSnapshot {
            autostart_enabled,
            clipboard_sync_enabled,
            mishare_save_dir,
            ..AppSnapshot::default()
        };
        let (service, is_full) = match self.call("ui.full_snapshot", json!({})) {
            Ok(v) => (v, true),
            Err(_) => match self.call("service.snapshot", json!({})) {
                Ok(v) => (v, false),
                Err(_) => return snap,
            },
        };
        snap.logged_in = service
            .get("logged_in")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.service_running = service
            .get("running")
            .or_else(|| service.get("service_running"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.cross_device_flow_enabled = service
            .get("cross_device_flow_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        snap.notification_relay_enabled = service
            .get("notification_relay_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        snap.mirror_relay_enabled = service
            .get("mirror_relay_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        snap.transport_ready = service
            .get("transport_ready")
            .or_else(|| service.get("xiaomi_transport_ready"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.local_monitor_running = service
            .get("clipboard_monitor_running")
            .or_else(|| service.get("local_clipboard_monitor_running"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.connected_device_count = service
            .get("connected_device_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        snap.phase = service
            .get("state")
            .and_then(|s| s.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("idle")
            .to_owned();
        snap.diagnostic = service
            .get("state")
            .and_then(|s| s.get("diagnostic"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        snap.app_version = service
            .get("app_version")
            .and_then(Value::as_str)
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_owned();
        snap.build_id = service
            .get("build_id")
            .and_then(Value::as_str)
            .unwrap_or(crate::runtime::runtime_build_id())
            .to_owned();
        snap.service_start_count = service
            .get("service_start_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        snap.pending_event_count = service
            .get("pending_event_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        snap.last_error = service
            .get("last_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        snap.ringfind_active = service
            .get("ringfind_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.ringfind_status_event_id = service
            .get("ringfind_status_event_id")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        snap.ringfind_status_message = service
            .get("ringfind_status_message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .map(str::to_owned);
        snap.p2p = P2pView::from_snapshot(&service);

        snap.mirror_active = service
            .get("mirror_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.mirror_device = service
            .get("mirror_device")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(arr) = service.get("mirror_devices").and_then(Value::as_array) {
            snap.mirror_devices = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        snap.mirror_video_frames = service
            .get("mirror_stats")
            .and_then(|s| s.get("video_frames"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        snap.mirror_audio_enabled = service
            .get("mirror_stats")
            .and_then(|s| s.get("audio_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let Some(obj) = service.get("mirror_device_stats").and_then(Value::as_object) {
            for (k, val) in obj {
                if let Some(vf) = val.get("video_frames").and_then(Value::as_u64) {
                    snap.mirror_device_frames.insert(k.clone(), vf);
                }
                if let Some(aud) = val.get("audio_enabled").and_then(Value::as_bool) {
                    snap.mirror_device_audio.insert(k.clone(), aud);
                }
            }
        }
        if let Some(spoof) = service.get("spoof_as_pad").and_then(Value::as_bool) {
            snap.spoof_as_pad = spoof;
        }
        if let Some(arr) = service.get("hotspot_devices").and_then(Value::as_array) {
            snap.hotspot_devices = arr.iter().map(HotspotDeviceView::from_json).collect();
        }
        if let Some(arr) = service.get("recent_apps").and_then(Value::as_array) {
            snap.recent_apps = arr.iter().map(RecentAppView::from_json).collect();
        }
        if let Some(arr) = service.get("devices").and_then(Value::as_array) {
            snap.devices = arr.iter().map(SyncDeviceView::from_json).collect();
        }
        if is_full {
            if let Some(name) = service
                .get("local_device_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                snap.device_name = name.to_owned();
            }
            if let Some(did) = service
                .get("local_device_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                snap.device_id = did.to_owned();
            }
            if let Some(arr) = service.get("history").and_then(Value::as_array) {
                snap.history = arr.iter().map(ClipboardItemView::from_json).collect();
            }
            if let Some(arr) = service.get("transfers").and_then(Value::as_array) {
                snap.transfers = arr.iter().map(MiShareTransferView::from_json).collect();
            }
            if let Some(arr) = service.get("notifications").and_then(Value::as_array) {
                snap.notifications = arr.iter().map(NotificationHistoryView::from_json).collect();
            }
            snap.notification_relay = service.get("notification_relay").cloned()
                .and_then(|value| serde_json::from_value(value).ok()).unwrap_or_default();
            snap.history_persistence_enabled = service
                .get("history_persistence_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            snap.history_ttl_seconds = service
                .get("history_ttl_seconds")
                .and_then(Value::as_i64)
                .and_then(|s| i32::try_from(s).ok())
                .unwrap_or(43200);
            snap.notifications_enabled = service
                .get("notifications_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            snap.tray_flash_enabled = service
                .get("tray_flash_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            snap.ble = BleView::from_snapshot(&service);
            if snap.logged_in {
                if snap.cross_device_flow_enabled && !snap.service_running {
                    let _ = self.call("service.start", json!({}));
                    snap.service_running = true;
                }
                let uid = service
                    .get("account_user_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && *s != "未登录")
                    .unwrap_or("")
                    .to_owned();
                if !uid.is_empty() {
                    let (nick, avatar) = fetch_and_cache_xiaomi_profile(&uid);
                    snap.account_user_id = uid;
                    snap.account_nickname = nick;
                    snap.account_avatar_path = avatar;
                }
            }
        } else {
            if let Ok(info) = self.call("runtime.info", json!({})) {
                if let Some(name) = info
                    .get("device_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    snap.device_name = name.to_owned();
                }
                if let Some(did) = info
                    .get("device_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    snap.device_id = did.to_owned();
                }
            }
            if let Ok(hist) = self.call("clipboard.history", json!({})) {
                if let Some(arr) = hist.as_array() {
                    snap.history = arr.iter().map(ClipboardItemView::from_json).collect();
                }
            }
            if let Ok(trans) = self.call("mishare.transfers", json!({})) {
                if let Some(arr) = trans
                    .get("transfers")
                    .and_then(Value::as_array)
                    .or_else(|| trans.as_array())
                {
                    snap.transfers = arr.iter().map(MiShareTransferView::from_json).collect();
                }
            }
            if let Ok(notifs) = self.call("notify_trans.history", json!({})) {
                if let Some(arr) = notifs
                    .get("notifications")
                    .and_then(Value::as_array)
                    .or_else(|| notifs.as_array())
                {
                    snap.notifications =
                        arr.iter().map(NotificationHistoryView::from_json).collect();
                }
            }
            if snap.logged_in {
                if snap.cross_device_flow_enabled && !snap.service_running {
                    let _ = self.call("service.start", json!({}));
                    snap.service_running = true;
                }
                if let Ok(u) = self.call("account.user_name", json!({})) {
                    let uid = u
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && *s != "未登录")
                        .unwrap_or("")
                        .to_owned();
                    if !uid.is_empty() {
                        let (nick, avatar) = fetch_and_cache_xiaomi_profile(&uid);
                        snap.account_user_id = uid;
                        snap.account_nickname = nick;
                        snap.account_avatar_path = avatar;
                    }
                }
            }
        }
        snap
    }

    pub fn set_clipboard_sync_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        let res = crate::host::config::set_cross_device_clipboard_sync_enabled(enabled);
        invalidate_local_prefs_cache();
        res
    }

    pub fn set_mishare_save_dir(&self, path: &Path) -> anyhow::Result<()> {
        let res = crate::host::config::set_download_dir(path);
        invalidate_local_prefs_cache();
        res
    }

    pub fn clear_mishare_transfers(&self) -> anyhow::Result<()> {
        self.call("mishare.clear_transfers", json!({}))?;
        Ok(())
    }

    /// 取消一条进行中（或等待对端确认）的互传任务。
    pub fn cancel_mishare_transfer(&self, transfer_id: &str) -> anyhow::Result<()> {
        self.call(
            "mishare.cancel_transfer",
            json!({ "transfer_id": transfer_id }),
        )?;
        Ok(())
    }

    /// 删除一条已完成/失败的互传记录。
    pub fn remove_mishare_transfer(&self, transfer_id: &str) -> anyhow::Result<()> {
        self.call(
            "mishare.remove_transfer",
            json!({ "transfer_id": transfer_id }),
        )?;
        Ok(())
    }

    /// 修改本机对外显示的名称，并持久化到后台配置。
    pub fn set_device_name(&self, device_name: &str) -> anyhow::Result<()> {
        self.call(
            "config.device_name.set",
            json!({ "device_name": device_name }),
        )?;
        Ok(())
    }

    /// 切换跨设备流转总开关。
    pub fn set_cross_device_flow_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.call(
            "config.cross_device_flow.set",
            json!({ "enabled": enabled }),
        )?;
        Ok(())
    }

    /// 切换跨设备通知流转分项开关。
    pub fn set_notification_relay_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.call(
            "config.notification_relay.set",
            json!({ "enabled": enabled }),
        )?;
        Ok(())
    }

    /// 切换投屏与应用流转分项开关。
    pub fn set_mirror_relay_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.call("config.mirror_relay.set", json!({ "enabled": enabled }))?;
        Ok(())
    }

    /// 切换本机向手机上报的设备类型（`true` = 平板 Pad `2`，`false` = 电脑 PC `4`）。
    pub fn set_spoof_as_pad(&self, enabled: bool) -> anyhow::Result<()> {
        self.call("config.spoof_as_pad.set", json!({ "enabled": enabled }))?;
        Ok(())
    }
    pub fn delete_notification(&self, id: i64) -> anyhow::Result<()> {
        self.call("notify_trans.delete", json!({ "id": id }))?;
        Ok(())
    }

    pub fn clear_notifications(&self) -> anyhow::Result<()> {
        self.call("notify_trans.clear", json!({}))?;
        Ok(())
    }
    pub fn start_ringfind(&self, device_id: &str, device_name: &str) -> anyhow::Result<()> {
        self.call(
            "ringfind.start",
            json!({
                "user_name": crate::paths::platform_name(),
                "device_id": device_id,
                "device_name": device_name,
            }),
        )?;
        Ok(())
    }

    pub fn stop_ringfind(&self, device_id: &str) -> anyhow::Result<()> {
        self.call("ringfind.stop", json!({ "device_id": device_id }))?;
        Ok(())
    }

    pub fn start_mirror_cast(&self, device_id: &str, ip: Option<&str>) -> anyhow::Result<()> {
        self.call(
            "mirror.open_screen",
            json!({
                "device_id": device_id,
                "ip": ip.unwrap_or(""),
                "session_id": 1,
            }),
        )?;
        Ok(())
    }

    pub fn stop_mirror_cast(&self) -> anyhow::Result<()> {
        self.call("mirror.stop", json!({}))?;
        Ok(())
    }

    /// 停止指定设备的镜像投屏会话，不影响其他正在投屏的设备。
    pub fn stop_mirror_cast_for_device(
        &self,
        device_id: &str,
        ip: Option<&str>,
    ) -> anyhow::Result<()> {
        self.call(
            "mirror.stop",
            json!({
                "device_id": device_id,
                "ip": ip.unwrap_or(""),
            }),
        )?;
        Ok(())
    }

    pub fn send_mirror_command(&self, device_id: &str, command: i32) -> anyhow::Result<()> {
        self.call(
            "mirror.inject_command",
            json!({
                "device_id": device_id,
                "command": command,
                "down": true,
                "screen_id": 0,
            }),
        )?;
        self.call(
            "mirror.inject_command",
            json!({
                "device_id": device_id,
                "command": command,
                "down": false,
                "screen_id": 0,
            }),
        )?;
        Ok(())
    }

    pub fn request_mirror_idr(&self, device_id: &str) -> anyhow::Result<()> {
        self.call("mirror.request_idr", json!({ "device_id": device_id }))?;
        Ok(())
    }

    /// 切换指定设备的镜像投屏声音输出端（`audio_to_pc = true` 为电脑发声，`false` 为手机发声）。
    pub fn set_mirror_audio_routing(
        &self,
        device_id: &str,
        ip: Option<&str>,
        audio_to_pc: bool,
    ) -> anyhow::Result<bool> {
        let resp = self.call(
            "mirror.set_audio_routing",
            json!({
                "device_id": device_id,
                "ip": ip.unwrap_or(""),
                "audio_to_pc": audio_to_pc,
            }),
        )?;
        Ok(resp
            .get("audio_to_pc")
            .and_then(Value::as_bool)
            .unwrap_or(audio_to_pc))
    }

    /// 请求查询手机最近任务列表（`mirror.query_recent_apps`）。
    pub fn query_recent_apps(&self, device_id: &str) -> anyhow::Result<()> {
        self.call(
            "mirror.query_recent_apps",
            json!({ "device_id": device_id }),
        )?;
        Ok(())
    }

    /// 请求在桌面独立投屏窗口中打开指定手机应用（`mirror.open_recent_app`）。
    pub fn open_recent_app(&self, device_id: &str, package_name: &str) -> anyhow::Result<()> {
        self.call(
            "mirror.open_recent_app",
            json!({
                "device_id": device_id,
                "package_name": package_name,
                "session_id": 1,
            }),
        )?;
        Ok(())
    }

    /// 请求开启手机个人热点（`hotspot.start`）。
    pub fn start_hotspot(&self, device_id: &str) -> anyhow::Result<()> {
        self.call(
            "hotspot.start",
            json!({
                "device_id": device_id,
                "auto_type": 0,
                "frequency_band": 0,
            }),
        )?;
        Ok(())
    }

    /// 请求关闭手机个人热点（`hotspot.stop`）。
    pub fn stop_hotspot(&self, device_id: &str) -> anyhow::Result<()> {
        self.call("hotspot.stop", json!({ "device_id": device_id }))?;
        Ok(())
    }
    pub fn copy_item(&self, item: &ClipboardItemView) -> anyhow::Result<()> {
        if item.is_image_or_file_write(self)? {
            return Ok(());
        }
        self.call("clipboard.write_text", json!({ "text": item.content }))?;
        Ok(())
    }


    pub fn toggle_favorite(&self, id: i64) -> anyhow::Result<()> {
        self.call("clipboard.toggle_favorite", json!({ "id": id }))?;
        Ok(())
    }

    pub fn delete_record(&self, id: i64) -> anyhow::Result<()> {
        self.call("clipboard.delete", json!({ "id": id }))?;
        Ok(())
    }

    pub fn clear_history(&self) -> anyhow::Result<()> {
        self.call("clipboard.clear_history", json!({}))?;
        Ok(())
    }

    pub fn set_history_persistence(&self, enabled: bool) -> anyhow::Result<()> {
        self.call(
            "clipboard.history_persistence.set",
            json!({ "enabled": enabled }),
        )?;
        Ok(())
    }

    pub fn set_history_ttl(&self, seconds: i32) -> anyhow::Result<()> {
        self.call("clipboard.history_ttl.set", json!({ "seconds": seconds }))?;
        Ok(())
    }

    pub fn set_notifications(&self, enabled: bool) -> anyhow::Result<()> {
        self.call("config.notifications.set", json!({ "enabled": enabled }))?;
        Ok(())
    }

    pub fn set_tray_flash(&self, enabled: bool) -> anyhow::Result<()> {
        self.call("config.tray_flash.set", json!({ "enabled": enabled }))?;
        Ok(())
    }

    pub fn set_autostart(&self, enabled: bool) -> anyhow::Result<()> {
        let launcher = get_auto_launcher()?;
        if enabled {
            launcher.enable()?;
        } else {
            launcher.disable()?;
        }
        invalidate_local_prefs_cache();
        Ok(())
    }

    pub fn send_mishare_files(
        &self,
        paths: &[PathBuf],
        target_device_id: Option<&str>,
    ) -> anyhow::Result<usize> {
        let mut sent = 0;
        let mut last_err: Option<anyhow::Error> = None;
        for path in paths {
            let Some(path_str) = path.to_str() else {
                continue;
            };
            let params = if let Some(target) = target_device_id.filter(|s| !s.is_empty()) {
                json!({ "path": path_str, "target": target })
            } else {
                json!({ "path": path_str })
            };
            match self.call("mishare.send", params) {
                Ok(_) => sent += 1,
                Err(e) => last_err = Some(e),
            }
        }
        if sent == 0 {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        Ok(sent)
    }

    pub fn logout(&self) -> anyhow::Result<()> {
        if let Some(cred) = self.runtime.current_credential() {
            super::passport::clear_cached_cloud_tokens(&cred.user_id);
        }
        self.call("account.logout", json!({}))?;
        Ok(())
    }

    pub fn store_credential(&self, cred: &XiaomiLoginCredential) -> anyhow::Result<()> {
        self.call(
            "account.store",
            json!({
                "user_id": cred.user_id,
                "service_token": cred.service_token,
                "c_user_id": cred.c_user_id,
                "ssecurity": cred.ssecurity,
                "pass_token": cred.pass_token,
            }),
        )?;
        if self.runtime.cross_device_flow_enabled() {
            let _ = self.call("service.start", json!({}));
        }
        Ok(())
    }

    pub fn shutdown_service(&self) -> anyhow::Result<()> {
        self.runtime.shutdown_daemon_runtime();
        Ok(())
    }

    pub fn micloud_client(&self) -> anyhow::Result<super::micloud::MiCloudAccountClient> {
        let cred = self
            .runtime
            .current_credential()
            .ok_or_else(|| anyhow::anyhow!("尚未登录小米账号"))?;
        let pass_token = cred
            .pass_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("当前登录凭证不含 passToken，请退出后重新登录一次以启用小米云服务"))?;
        Ok(super::micloud::MiCloudAccountClient::new(
            cred.user_id,
            pass_token,
            cred.c_user_id,
        ))
    }

    pub fn run_micloud_blocking<T, F, Fut>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(super::micloud::MiCloudAccountClient) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let mc = self.micloud_client()?;
        crate::runtime::async_rt::block_on_borrowed(f(mc))
    }

    pub fn remote_file_status(
        &self,
    ) -> anyhow::Result<Vec<crate::services::remote_file::RemoteDeviceFileState>> {
        let res = self.call("remote_file.status", json!({}))?;
        let list = res
            .get("devices")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        Ok(serde_json::from_value(list).unwrap_or_default())
    }

    pub fn remote_file_connect(
        &self,
        device_id: &str,
    ) -> anyhow::Result<(String, Vec<crate::services::remote_file::RemoteDeviceFileState>)> {
        let res = self.call("remote_file.connect", json!({ "device_id": device_id }))?;
        let msg = res
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("已连接手机文件服务")
            .to_string();
        let list = res
            .get("devices")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        Ok((msg, serde_json::from_value(list).unwrap_or_default()))
    }

    pub fn remote_file_list(
        &self,
        device_id: &str,
        path: &str,
    ) -> anyhow::Result<(String, Vec<crate::services::remote_file::RemoteFileEntry>)> {
        let res = self.call(
            "remote_file.list",
            json!({ "device_id": device_id, "path": path }),
        )?;
        let resolved_path = res
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(path)
            .to_string();
        let entries = res
            .get("entries")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        Ok((
            resolved_path,
            serde_json::from_value(entries).unwrap_or_default(),
        ))
    }

    pub fn remote_file_category(
        &self,
        device_id: &str,
        category: crate::services::remote_file::RemoteFileCategory,
    ) -> anyhow::Result<Vec<crate::services::remote_file::RemoteFileEntry>> {
        let res = self.call(
            "remote_file.category",
            json!({ "device_id": device_id, "category": category.type_code() }),
        )?;
        let entries = res
            .get("entries")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        Ok(serde_json::from_value(entries).unwrap_or_default())
    }

    pub fn remote_file_search(
        &self,
        device_id: &str,
        query: &str,
    ) -> anyhow::Result<Vec<crate::services::remote_file::RemoteFileEntry>> {
        let res = self.call(
            "remote_file.search",
            json!({ "device_id": device_id, "query": query }),
        )?;
        let entries = res
            .get("entries")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        Ok(serde_json::from_value(entries).unwrap_or_default())
    }

    pub fn remote_file_mkdir(&self, device_id: &str, path: &str) -> anyhow::Result<()> {
        self.call(
            "remote_file.mkdir",
            json!({ "device_id": device_id, "path": path }),
        )?;
        Ok(())
    }

    pub fn remote_file_delete(
        &self,
        device_id: &str,
        path: &str,
        is_dir: bool,
    ) -> anyhow::Result<()> {
        self.call(
            "remote_file.delete",
            json!({ "device_id": device_id, "path": path, "is_dir": is_dir }),
        )?;
        Ok(())
    }

    pub fn remote_file_rename(
        &self,
        device_id: &str,
        src_path: &str,
        dst_path: &str,
    ) -> anyhow::Result<()> {
        self.call(
            "remote_file.rename",
            json!({ "device_id": device_id, "src_path": src_path, "dst_path": dst_path }),
        )?;
        Ok(())
    }

    pub fn remote_file_download(
        &self,
        device_id: &str,
        remote_path: &str,
        dest_dir: Option<&Path>,
    ) -> anyhow::Result<PathBuf> {
        let params = match dest_dir {
            Some(d) => json!({
                "device_id": device_id,
                "remote_path": remote_path,
                "dest_dir": d.to_string_lossy(),
            }),
            None => json!({
                "device_id": device_id,
                "remote_path": remote_path,
            }),
        };
        let res = self.call("remote_file.download", params)?;
        let local_path = res
            .get("local_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(PathBuf::from(local_path))
    }

    pub fn remote_file_upload(
        &self,
        device_id: &str,
        local_path: &Path,
        remote_dir: &str,
    ) -> anyhow::Result<String> {
        let res = self.call(
            "remote_file.upload",
            json!({
                "device_id": device_id,
                "local_path": local_path.to_string_lossy(),
                "remote_dir": remote_dir,
            }),
        )?;
        Ok(res
            .get("remote_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    pub fn remote_file_mount_open(&self, device_id: &str) -> anyhow::Result<String> {
        let res = self.call("remote_file.mount_open", json!({ "device_id": device_id }))?;
        Ok(res
            .get("mount_target")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }
}

impl ClipboardItemView {
    pub(super) fn is_image_or_file_write(&self, client: &DaemonClient) -> anyhow::Result<bool> {
        if self.is_image() {
            client.call("clipboard.write_image", json!({ "path": self.content }))?;
            return Ok(true);
        }
        if self.is_file() {
            client.call("clipboard.record_file", json!({ "path": self.content }))?;
            return Ok(true);
        }
        Ok(false)
    }
}
