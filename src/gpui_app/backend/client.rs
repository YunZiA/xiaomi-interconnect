use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context};
use reqwest::header::USER_AGENT;
use serde_json::{json, Value};

use super::models::{
    AppSnapshot, BleView, ClipboardItemView, HotspotDeviceView, MiShareTransferView,
    NotificationHistoryView, P2pView, RecentAppView, SyncDeviceView,
};
use super::passport::{XiaomiLoginCredential, PASSPORT_UA};

static PROFILE_MEM_CACHE: std::sync::Mutex<BTreeMap<(PathBuf, String), (String, Option<PathBuf>)>> =
    std::sync::Mutex::new(BTreeMap::new());

fn fetch_and_cache_xiaomi_profile(data_dir: &Path, user_id: &str) -> (String, Option<PathBuf>) {
    if user_id.is_empty() || user_id == "未登录" {
        return (String::new(), None);
    }
    let key = (data_dir.to_path_buf(), user_id.to_string());
    if let Ok(guard) = PROFILE_MEM_CACHE.lock() {
        if let Some(cached) = guard.get(&key) {
            return cached.clone();
        }
    }

    let cache_dir = data_dir.join("xiaomi");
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
                    guard.insert(key.clone(), out.clone());
                }
                return out;
            }
        }
    }

    let uid_owned = user_id.to_owned();
    let fetched = crate::host::async_rt::block_on(async move {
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
        let trimmed = text
            .trim()
            .strip_prefix("&&&START&&&")
            .unwrap_or(text.trim());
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
                        if !bytes.is_empty()
                            && crate::host::atomic_file::write(&avatar_path, &bytes).is_ok()
                        {
                            saved_avatar = Some(avatar_path.clone());
                        }
                    }
                }
            }
        }
        if let Ok(bytes) = serde_json::to_vec(&json!({ "nickname": nickname })) {
            let _ = crate::host::atomic_file::write(&meta_path, &bytes);
        }
        Ok::<_, anyhow::Error>((nickname, saved_avatar))
    })
    .unwrap_or_else(|_| (user_id.to_owned(), None));

    if let Ok(mut guard) = PROFILE_MEM_CACHE.lock() {
        guard.insert(key, fetched.clone());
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

#[derive(Clone)]
pub struct DaemonClient {
    runtime: std::sync::Arc<crate::runtime::Runtime>,
    cloud_scope: Option<(u64, String)>,
}

impl DaemonClient {
    pub(crate) fn migrate_saved_login(&self) -> anyhow::Result<()> {
        super::migrate_saved_login(&self.runtime.config.data_dir)
    }
    pub(crate) fn load_saved_login_metadata(&self) -> (String, bool) {
        super::load_saved_login_metadata(&self.runtime.config.data_dir)
    }
    pub(crate) fn load_saved_login_credentials(&self) -> (String, String, bool) {
        super::load_saved_login_credentials(&self.runtime.config.data_dir)
    }
    pub(crate) fn save_login_credentials(
        &self,
        account: &str,
        password: &str,
        remember: bool,
    ) -> anyhow::Result<()> {
        super::save_login_credentials(&self.runtime.config.data_dir, account, password, remember)
    }
    pub(crate) fn load_cloud_snapshot(&self, uid: &str) -> Option<super::CloudSnapshot> {
        super::load_cached_cloud_snapshot(&self.runtime.config.data_dir, uid)
    }

    pub(crate) fn save_cloud_snapshot(&self, snapshot: &super::CloudSnapshot) {
        self.runtime.with_account_cache_write(&snapshot.user_id, || super::save_cached_cloud_snapshot(&self.runtime.config.data_dir, snapshot));
    }
    pub(crate) fn map_tile_cache(&self) -> std::sync::Arc<super::map_tiles::TileCache> {
        std::sync::Arc::new(super::map_tiles::TileCache::new(
            self.runtime.config.data_dir.join("map_tiles"),
        ))
    }
    #[cfg(test)]
    pub(crate) fn from_test_runtime(runtime: std::sync::Arc<crate::runtime::Runtime>) -> Self {
        Self {
            runtime,
            cloud_scope: None,
        }
    }

    pub fn new() -> Self {
        Self::try_new().expect("the runtime must be published before a backend client is created")
    }

    pub fn try_new() -> Option<Self> {
        crate::runtime::process_runtime().map(|runtime| Self {
            runtime,
            cloud_scope: None,
        })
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
        use crate::runtime::sync_state::SyncState;
        let full = self.runtime.ui_full_snapshot_typed();
        let (phase, diagnostic) = match &full.service.state {
            SyncState::DiscoveryOnly { .. } => ("discovery_only".to_owned(), None),
            SyncState::IdentityBootstrapping { .. } => ("identity_bootstrapping".to_owned(), None),
            SyncState::AwaitingTrustedIdentity { reason, .. } => (
                "awaiting_trusted_identity".to_owned(),
                (!reason.is_empty()).then(|| reason.clone()),
            ),
            SyncState::MessageCenterReady { .. } => ("message_center_ready".to_owned(), None),
            SyncState::Failed { reason, .. } => (
                "failed".to_owned(),
                (!reason.is_empty()).then(|| reason.clone()),
            ),
        };
        let mut mirror_device_frames = std::collections::HashMap::new();
        let mut mirror_device_audio = std::collections::HashMap::new();
        for (k, stats) in &full.mirror_device_stats {
            mirror_device_frames.insert(k.clone(), stats.video_frames);
            mirror_device_audio.insert(k.clone(), stats.audio_enabled);
        }

        let mut snap = AppSnapshot {
            logged_in: full.service.logged_in,
            service_running: full.service.running,
            transport_ready: full.service.transport_ready,
            local_monitor_running: full.service.clipboard_monitor_running,
            phase,
            connected_device_count: full.service.connected_device_count,
            device_name: if full.local_device_name.is_empty() {
                crate::paths::platform_name().to_owned()
            } else {
                full.local_device_name
            },
            device_id: full.local_device_id,
            app_version: full.service.app_version.to_owned(),
            build_id: full.service.build_id.to_owned(),
            service_start_count: full.service.service_start_count,
            pending_event_count: full.service.pending_event_count as u64,
            diagnostic,
            last_error: full.service.last_error.clone().filter(|s| !s.is_empty()),
            devices: full
                .service
                .devices
                .iter()
                .map(SyncDeviceView::from_snapshot_item)
                .collect(),
            history: full
                .history
                .iter()
                .map(ClipboardItemView::from_record)
                .collect(),
            transfers: full
                .transfers
                .iter()
                .map(MiShareTransferView::from_transfer_progress)
                .collect(),
            notifications: full
                .notifications
                .iter()
                .map(NotificationHistoryView::from_snapshot_item)
                .collect(),
            notification_relay: full.notification_relay,
            notifications_enabled: full.notifications_enabled,
            tray_flash_enabled: full.tray_flash_enabled,
            cross_device_flow_enabled: full.service.cross_device_flow_enabled,
            notification_relay_enabled: full.service.notification_relay_enabled,
            mirror_relay_enabled: full.service.mirror_relay_enabled,
            spoof_as_pad: full.spoof_as_pad,
            history_persistence_enabled: full.history_persistence_enabled,
            history_ttl_seconds: i32::try_from(full.history_ttl_seconds)
                .unwrap_or(crate::host::config::DEFAULT_TTL_SECONDS as i32),
            autostart_enabled: full.autostart_enabled,
            clipboard_sync_enabled: full.clipboard_sync_enabled,
            mishare_save_dir: full.mishare_save_dir,
            account_user_id: String::new(),
            account_nickname: String::new(),
            account_avatar_path: None,
            ringfind_active: full.ringfind_active,
            ringfind_status_event_id: full.ringfind_status_event_id,
            ringfind_status_message: full.ringfind_status_message.filter(|s| !s.is_empty()),
            mirror_active: full.mirror_active,
            mirror_device: full.mirror_device.filter(|s| !s.is_empty()),
            mirror_devices: full
                .mirror_devices
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            mirror_video_frames: full.mirror_stats.as_ref().map_or(0, |s| s.video_frames),
            mirror_device_frames,
            mirror_audio_enabled: full.mirror_stats.as_ref().is_none_or(|s| s.audio_enabled),
            mirror_device_audio,
            hotspot_devices: full
                .hotspot_devices
                .iter()
                .map(HotspotDeviceView::from_device_state)
                .collect(),
            recent_apps: full
                .recent_apps
                .iter()
                .map(RecentAppView::from_snapshot_item)
                .collect(),
            ble: BleView::from_typed_snapshot(&full.service),
            p2p: P2pView::from_typed_snapshot(&full.service.p2p),
        };

        if snap.logged_in {
            if snap.cross_device_flow_enabled && !snap.service_running {
                let _ = self.call("service.start", json!({}));
                snap.service_running = true;
            }
            let uid = full.account_user_name.trim();
            if !uid.is_empty() && uid != "未登录" {
                let (nick, avatar) =
                    fetch_and_cache_xiaomi_profile(&self.runtime.config.data_dir, uid);
                snap.account_user_id = uid.to_owned();
                snap.account_nickname = nick;
                snap.account_avatar_path = avatar;
            }
        }
        snap
    }

    pub fn set_clipboard_sync_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.call("config.clipboard_sync.set", json!({ "enabled": enabled }))?;
        Ok(())
    }

    pub fn set_mishare_save_dir(&self, path: &Path) -> anyhow::Result<()> {
        self.call(
            "config.mishare_save_dir.set",
            json!({ "path": path.to_string_lossy() }),
        )?;
        Ok(())
    }

    /// 触发局域网/蓝牙设备发现主动刷新。
    pub fn refresh_devices(&self) -> anyhow::Result<()> {
        self.call("service.refresh_devices", json!({}))?;
        Ok(())
    }

    /// 写入纯文本到本机及对端剪贴板。
    pub fn write_clipboard_text(&self, text: &str) -> anyhow::Result<()> {
        self.call("clipboard.write_text", json!({ "text": text }))?;
        Ok(())
    }

    /// 将本地缓存文件修改写回远端手机文档。
    pub fn remote_file_writeback(&self, remote_url: &str, local_path: &str) -> anyhow::Result<()> {
        self.call(
            "remote_file.writeback",
            json!({
                "remote_url": remote_url,
                "local_path": local_path,
            }),
        )?;
        Ok(())
    }

    /// 获取强类型的 MiShare 文件传输列表（供独立确认窗口实时轮询进度）。
    pub fn list_mishare_transfers(&self) -> Vec<MiShareTransferView> {
        self.runtime
            .file_transfer
            .list_transfers()
            .iter()
            .map(MiShareTransferView::from_transfer_progress)
            .collect()
    }

    /// 解析当前生效的 MiShare 接收保存目录。
    pub fn resolve_mishare_save_dir(&self) -> PathBuf {
        self.runtime
            .mishare_save_dir()
            .map(PathBuf::from)
            .unwrap_or_else(Self::default_mishare_save_dir)
    }

    /// 返回默认的 MiShare 接收保存目录（用于无运行时客户端句柄时的兜底）。
    pub fn default_mishare_save_dir() -> PathBuf {
        crate::host::config::default_system_download_dir()
    }

    /// 在系统文件管理器或默认应用中打开本地路径。
    pub fn open_local_path(path: &Path) -> anyhow::Result<()> {
        Ok(crate::host::file_manager::open_path(path)?)
    }

    /// 使用系统默认浏览器打开外部链接。
    pub fn open_external_url(url: &str) {
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(url).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(url).spawn();
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .spawn();
        }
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

    pub fn send_mirror_command(
        &self,
        device_id: &str,
        command: super::MirrorNavigation,
    ) -> anyhow::Result<()> {
        let command = command.wire_command();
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
        self.call("config.autostart.set", json!({ "enabled": enabled }))?;
        Ok(())
    }

    pub fn send_mishare_files(
        &self,
        paths: &[PathBuf],
        target_device_id: Option<&str>,
    ) -> anyhow::Result<usize> {
        let paths: Vec<_> = paths
            .iter()
            .map(|path| path.to_str().context("文件路径不是有效 UTF-8"))
            .collect::<anyhow::Result<_>>()?;
        let params = json!({ "paths": paths, "target": target_device_id.unwrap_or("") });
        let result = self.call("mishare.send", params)?;
        Ok(result
            .get("transfer_ids")
            .and_then(Value::as_array)
            .map_or(1, Vec::len))
    }

    pub fn logout(&self) -> anyhow::Result<()> {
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

    /// 捕获 UI 发起操作时的账号身份，后台任务不得临时换用另一个账号的凭证。
    pub fn cloud_session(&self, user_id: &str) -> Self {
        let mut bound = self.clone();
        bound.cloud_scope = Some((
            self.runtime.account_session_generation(),
            user_id.to_owned(),
        ));
        bound
    }

    /// 凭证重新签发即使账号 UID 不变，也使旧的云业务请求失效。
    pub(crate) fn account_session_generation(&self) -> u64 {
        self.runtime.account_session_generation()
    }

    pub fn cloud_session_is_current(&self) -> bool {
        self.cloud_scope.as_ref().is_some_and(|(generation, uid)| {
            *generation == self.runtime.account_session_generation()
                && self
                    .runtime
                    .current_credential()
                    .is_some_and(|cred| &cred.user_id == uid)
        })
    }

    pub fn micloud_client(&self) -> anyhow::Result<super::micloud::MiCloudAccountClient> {
        anyhow::ensure!(
            self.cloud_session_is_current(),
            "小米账号已变化，请重新打开云服务"
        );
        let cred = self
            .runtime
            .current_credential()
            .ok_or_else(|| anyhow::anyhow!("尚未登录小米账号"))?;
        anyhow::ensure!(
            self.cloud_scope
                .as_ref()
                .is_some_and(|(_, uid)| uid == &cred.user_id),
            "小米账号已变化"
        );
        let pass_token = cred
            .pass_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("当前登录凭证不含 passToken，请退出后重新登录一次以启用小米云服务")
            })?;
        let runtime = std::sync::Arc::downgrade(&self.runtime);
        let user_id = cred.user_id.clone();
        let generation = self.runtime.account_session_generation();
        Ok(super::micloud::MiCloudAccountClient::new(
            cred.user_id,
            pass_token,
            cred.c_user_id,
            self.runtime.config.data_dir.clone(),
        ).with_cache_gate(std::sync::Arc::new(move |write| runtime.upgrade().is_some_and(|rt| rt.with_account_cache_write_for_generation(&user_id, generation, write)))))
    }

    pub fn run_micloud_blocking<T, F, Fut>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(super::micloud::MiCloudAccountClient) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let mc = self.micloud_client()?;
        let result = crate::host::async_rt::block_on_borrowed(f(mc));
        anyhow::ensure!(
            self.cloud_session_is_current(),
            "小米账号已变化，已忽略旧请求结果"
        );
        result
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
    ) -> anyhow::Result<(
        String,
        Vec<crate::services::remote_file::RemoteDeviceFileState>,
    )> {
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
        let local_path = res.get("local_path").and_then(Value::as_str).unwrap_or("");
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
