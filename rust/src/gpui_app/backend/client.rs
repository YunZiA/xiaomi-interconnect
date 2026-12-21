use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, bail};
use reqwest::header::USER_AGENT;
use serde_json::{Value, json};

use super::models::{
    AppSnapshot, ClipboardItemView, MiShareTransferView, NotificationHistoryView, SyncDeviceView,
};
use super::passport::{PASSPORT_UA, XiaomiLoginCredential};
use crate::daemon::{default_socket_path, request_at, socket_path_from_environment};
use crate::service_api::VERSION;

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

    let cache_dir = crate::daemon::default_data_directory().join("xiaomi");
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
    let fetched = std::thread::spawn(move || -> anyhow::Result<(String, Option<PathBuf>)> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let client = reqwest::Client::builder()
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
            Ok((nickname, saved_avatar))
        })
    })
    .join()
    .ok()
    .and_then(Result::ok)
    .unwrap_or_else(|| (user_id.to_owned(), None));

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

pub fn retention_label(seconds: i32) -> &'static str {
    for (s, label) in RETENTION_OPTIONS {
        if *s == seconds {
            return label;
        }
    }
    "12 小时"
}

fn autostart_desktop_path() -> PathBuf {
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        });
    config_home.join("autostart/com.xiaomi.interconnect.desktop")
}

fn legacy_autostart_desktop_path() -> PathBuf {
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        });
    config_home.join("autostart/clipboard-sync.desktop")
}

pub(super) fn is_autostart_enabled() -> bool {
    let path = autostart_desktop_path();
    let legacy = legacy_autostart_desktop_path();
    let Ok(contents) = fs::read_to_string(&path).or_else(|_| fs::read_to_string(&legacy)) else {
        return false;
    };
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("Hidden=true")
            || trimmed.eq_ignore_ascii_case("X-GNOME-Autostart-enabled=false")
        {
            return false;
        }
    }
    true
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
        crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled(),
        crate::continuity::channel_rpc::resolve_download_dir()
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
    socket_path: PathBuf,
}

impl DaemonClient {
    pub fn new() -> Self {
        Self {
            socket_path: socket_path_from_environment(),
        }
    }

    pub fn ensure_daemon_running(&self) {
        if self.call("daemon.ping", json!({})).is_ok() {
            return;
        }
        let Ok(ui_exe) = env::current_exe() else {
            return;
        };
        let Some(exe_dir) = ui_exe.parent() else {
            return;
        };
        let candidates = [
            exe_dir.join("lib/clipboard_sync_daemon"),
            exe_dir.join("clipboard_sync_daemon"),
        ];
        let Some(daemon_exe) = candidates.into_iter().find(|p| p.is_file()) else {
            return;
        };
        let socket = default_socket_path();
        if let Some(parent) = socket.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let log_path = socket
            .parent()
            .unwrap_or_else(|| std::path::Path::new("/tmp"))
            .join("daemon.log");
        let stdout_cfg = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map(std::process::Stdio::from)
            .unwrap_or_else(|_| std::process::Stdio::null());
        let stderr_cfg = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map(std::process::Stdio::from)
            .unwrap_or_else(|_| std::process::Stdio::null());
        let _ = Command::new(daemon_exe)
            .arg("--socket")
            .arg(&socket)
            .arg("--ui")
            .arg(&ui_exe)
            .stdin(std::process::Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg)
            .spawn();
    }

    pub fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let req = json!({
            "version": VERSION,
            "method": method,
            "params": params,
        })
        .to_string();
        let raw = request_at(&self.socket_path, &req)?;
        let parsed: Value = serde_json::from_str(&raw).context("parse daemon JSON")?;
        if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let msg = parsed
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("后台服务请求失败");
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
        snap.daemon_online = true;
        snap.logged_in = service
            .get("logged_in")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.service_running = service
            .get("running")
            .or_else(|| service.get("service_running"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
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
        snap.helper_start_count = service
            .get("helper_start_count")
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
            if snap.logged_in {
                if !snap.service_running {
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
                if !snap.service_running {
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
        let res = crate::continuity::channel_rpc::set_cross_device_clipboard_sync_enabled(enabled);
        invalidate_local_prefs_cache();
        res
    }

    pub fn set_mishare_save_dir(&self, path: &Path) -> anyhow::Result<()> {
        let res = crate::continuity::channel_rpc::set_download_dir(path);
        invalidate_local_prefs_cache();
        res
    }

    pub fn clear_mishare_transfers(&self) -> anyhow::Result<()> {
        self.call("mishare.clear_transfers", json!({}))?;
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
                "user_name": "Linux",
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

    pub fn copy_item(&self, item: &ClipboardItemView) -> anyhow::Result<()> {
        if item.is_image_or_file_write(self)? {
            return Ok(());
        }
        self.call("clipboard.write_text", json!({ "text": item.content }))?;
        Ok(())
    }

    pub fn send_text(&self, text: &str) -> anyhow::Result<()> {
        let _ = self.call("clipboard.write_text", json!({ "text": text }));
        self.call("xiaomi.send_text", json!({ "text": text }))?;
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
        let path = autostart_desktop_path();
        let legacy = legacy_autostart_desktop_path();
        let _ = fs::remove_file(&legacy);
        if !enabled {
            if path.exists() {
                fs::remove_file(&path).context("移除开机自启配置失败")?;
            }
            invalidate_local_prefs_cache();
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let exe = env::current_exe().unwrap_or_else(|_| {
            PathBuf::from("/home/demo/.local/opt/xiaomi-interconnect/xiaomi_interconnect")
        });
        let daemon = exe
            .parent()
            .map(|p| p.join("lib/clipboard_sync_daemon"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| exe.clone());
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=小米互联\nComment=跨设备剪贴板同步与隔空互传后台服务\nExec=\"{}\" --ui \"{}\"\nIcon=xiaomi-interconnect\nTerminal=false\nCategories=Utility;\nX-GNOME-Autostart-enabled=true\n",
            daemon.display(),
            exe.display()
        );
        fs::write(&path, content).context("写入开机自启配置失败")?;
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
        let _ = self.call("service.start", json!({}));
        Ok(())
    }

    pub fn shutdown_daemon(&self) -> anyhow::Result<()> {
        let _ = self.call("daemon.shutdown", json!({}));
        Ok(())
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
