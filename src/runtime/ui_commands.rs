//! 进程内桌面命令契约，不经过 JSON 控制面；保留 Runtime 对底层业务的所有权。

use super::{Domain, MutexExt, Runtime};
use std::{sync::Arc, time::Duration};

mod clipboard;
mod mirror;
mod mishare;
mod remote_file;

/// v1 保留错误码和原消息，桌面入口按稳定错误码转换为可安全展示的应用错误。
#[derive(Debug)]
pub(crate) struct CommandError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl CommandError {
    pub(super) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}

impl std::error::Error for CommandError {}

type CommandResult<T> = Result<T, CommandError>;

impl Runtime {
    fn legacy_command_error(&self, fallback: &'static str) -> anyhow::Error {
        let message = crate::host::lock_policy::reset_cache(&self.last_error, "运行时诊断")
            .clone()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| fallback.to_string());
        anyhow::anyhow!(message)
    }

    fn require_cross_device_flow(&self) -> CommandResult<()> {
        if self.cross_device_flow_enabled() {
            Ok(())
        } else {
            Err(CommandError::new(
                "cross_device_flow_disabled",
                "跨设备流转总开关已关闭，请先在「设置 → 设备互联」中开启",
            ))
        }
    }

    pub(crate) fn start_ringfind(
        self: &Arc<Self>,
        user: &str,
        device: &str,
        target: &str,
    ) -> CommandResult<i32> {
        self.require_cross_device_flow()?;
        let handle = self.plugin_host.ringfind.impl_handle();
        if target.is_empty() {
            Ok(handle.start_ring(user, device))
        } else {
            self.send_xiaomi_ringfind(target, true);
            Ok(crate::services::ringfind::packet::ring_state::OK)
        }
    }

    pub(crate) fn stop_ringfind(self: &Arc<Self>, target: &str) -> i32 {
        if target.is_empty() {
            self.plugin_host.ringfind.impl_handle().stop_ring()
        } else {
            self.send_xiaomi_ringfind(target, false);
            crate::services::ringfind::packet::ring_state::OK
        }
    }

    pub(crate) fn start_hotspot(
        &self,
        device_id: &str,
        auto_type: u8,
        frequency_band: u8,
    ) -> CommandResult<usize> {
        self.require_cross_device_flow()?;
        self.plugin_host
            .hotspot
            .queue_start_hotspot(device_id, auto_type, frequency_band);
        Ok(self.plugin_host.flush_outbound_for(device_id))
    }

    pub(crate) fn stop_hotspot(&self, device_id: &str) -> usize {
        self.plugin_host.hotspot.queue_close_hotspot(device_id);
        self.plugin_host.flush_outbound_for(device_id)
    }

    fn require_open(&self) -> CommandResult<()> {
        if self.is_closed() {
            return Err(CommandError::new("runtime_closed", "Runtime has been shut down"));
        }
        Ok(())
    }

    pub(crate) fn write_clipboard_text(&self, text: &str) -> anyhow::Result<()> {
        self.require_open()?;
        self.clipboard
            .monitor
            .lock_or_recover()
            .write_and_suppress(text, Duration::from_secs(3))
    }

    pub(crate) fn delete_clipboard_history_record(self: &Arc<Self>, id: i64) -> anyhow::Result<()> {
        self.require_open()?;
        if self.delete_record(id) != 0 {
            return Err(self.legacy_command_error("删除剪贴板记录失败"));
        }
        Ok(())
    }

    pub(crate) fn toggle_clipboard_favorite(self: &Arc<Self>, id: i64) -> anyhow::Result<bool> {
        self.require_open()?;
        match self.toggle_favorite(id) {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(self.legacy_command_error("更新剪贴板收藏失败")),
        }
    }

    pub(crate) fn clear_clipboard_history(self: &Arc<Self>) -> anyhow::Result<usize> {
        self.require_open()?;
        usize::try_from(self.clear_history())
            .map_err(|_| self.legacy_command_error("清空剪贴板历史失败"))
    }

    pub(crate) fn set_clipboard_history_persistence(
        self: &Arc<Self>,
        enabled: bool,
    ) -> anyhow::Result<()> {
        self.require_open()?;
        if self.set_history_persistence(i32::from(enabled)) != 0 {
            return Err(self.legacy_command_error("保存剪贴板历史开关失败"));
        }
        Ok(())
    }

    pub(crate) fn set_clipboard_history_ttl(self: &Arc<Self>, seconds: i32) -> anyhow::Result<()> {
        self.require_open()?;
        if self.set_history_ttl_seconds(seconds) != 0 {
            return Err(self.legacy_command_error("保存剪贴板历史保留时间失败"));
        }
        Ok(())
    }

    pub(crate) fn set_autostart_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.require_open()?;
        crate::host::autostart::set_enabled(enabled)?;
        self.changes.notify(Domain::Settings);
        Ok(())
    }

    pub(crate) fn clear_mishare_transfers(&self) -> CommandResult<()> {
        self.require_open()?;
        self.file_transfer.clear_transfers();
        Ok(())
    }

    pub(crate) fn cancel_mishare_transfer(&self, id: &str) -> CommandResult<()> {
        self.require_open()?;
        self.file_transfer.request_cancel(id);
        Ok(())
    }

    pub(crate) fn remove_mishare_transfer(&self, id: &str) -> CommandResult<()> {
        self.require_open()?;
        self.file_transfer.remove_transfer(id);
        Ok(())
    }

    pub(crate) fn delete_notification(&self, id: i64) -> CommandResult<bool> {
        self.delete_notifications(&[id]).map(|count| count > 0)
    }

    pub(crate) fn delete_notifications(&self, ids: &[i64]) -> CommandResult<usize> {
        self.require_open()?;
        let ids = ids.iter().copied().collect();
        let deleted = self.plugin_host.notify_trans.delete_history_items(&ids);
        if deleted > 0 { self.changes.notify(Domain::Notification); }
        Ok(deleted)
    }

    pub(crate) fn clear_notifications(&self) -> CommandResult<()> {
        self.require_open()?;
        self.plugin_host.notify_trans.clear_history();
        self.changes.notify(Domain::Notification);
        Ok(())
    }

    pub(crate) fn logout_account(self: &Arc<Self>) -> anyhow::Result<()> {
        self.require_open()?;
        if self.logout() != 0 {
            return Err(self.legacy_command_error("清除小米账号凭据失败"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{AppConfig, Database};

    #[test]
    fn desktop_and_v1_observe_the_same_settings_and_history() {
        let dir = std::env::temp_dir().join(format!("app-contract-{}", uuid::Uuid::new_v4()));
        let runtime = Runtime::open(&dir).unwrap();
        let call = |method, params| runtime.dispatch_daemon_value(method, params).result.unwrap();
        runtime.set_notifications_enabled(false).unwrap();
        let snapshot = call("ui.full_snapshot", serde_json::json!({}));
        assert_eq!(snapshot["notifications_enabled"], false);
        assert_eq!(snapshot["history"], call("clipboard.history", serde_json::json!({})));
        assert_eq!(snapshot["transfers"], call("mishare.transfers", serde_json::json!({})));
        assert_eq!(snapshot["notifications"], call("notify_trans.history", serde_json::json!({}))["notifications"]);
        call("config.notifications.set", serde_json::json!({"enabled": true}));
        assert!(runtime.notifications_enabled());
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn typed_history_command_preserves_failure_detail_and_notifies_final_changes() {
        let dir = std::env::temp_dir().join(format!("ui-history-command-fixture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig::load_readonly(&dir);
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let runtime = Runtime::from_parts(config, db, Some("FEEDBEEF".into())).unwrap();
        let device = runtime.changes.subscribe(Domain::Device);
        let clipboard = runtime.changes.subscribe(Domain::Clipboard);
        let notification = runtime.changes.subscribe(Domain::Notification);
        let transfer = runtime.changes.subscribe(Domain::Transfer);

        let error = runtime.set_clipboard_history_ttl(0).unwrap_err();
        assert_eq!(error.to_string(), "clipboard history retention period is invalid");
        assert!(device.pending());
        assert!(!clipboard.pending());

        runtime.clear_clipboard_history().unwrap();
        assert!(clipboard.pending());
        assert!(!notification.pending());
        runtime.clear_notifications().unwrap();
        assert!(notification.pending());
        assert!(!transfer.pending());
        runtime.clear_mishare_transfers().unwrap();
        assert!(transfer.pending());

        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn typed_and_json_commands_enforce_the_same_disabled_flow_gate() {
        let dir = std::env::temp_dir().join(format!("ui-command-fixture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = AppConfig::load_readonly(&dir);
        config.cross_device_flow_enabled = false;
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let runtime = Runtime::from_parts(config, db, Some("CAFEBABE".into())).unwrap();
        let command_errors = [
            (
                "ringfind.start",
                runtime
                    .start_ringfind("example-user", "example-device", "")
                    .err()
                    .unwrap(),
            ),
            (
                "mirror.open_screen",
                runtime.open_mirror_screen("", "").err().unwrap(),
            ),
            (
                "mirror.query_recent_apps",
                runtime.query_recent_apps("").err().unwrap(),
            ),
            (
                "mirror.open_recent_app",
                runtime.open_recent_app("", 1, "example.app").err().unwrap(),
            ),
            (
                "hotspot.start",
                runtime.start_hotspot("", 0, 0).err().unwrap(),
            ),
            (
                "remote_file.connect",
                runtime.remote_file_connect("").err().unwrap(),
            ),
            (
                "mishare.send",
                runtime.send_mishare_files(&[], "").err().unwrap(),
            ),
        ];
        for (method, typed_error) in command_errors {
            assert_eq!(typed_error.code, "cross_device_flow_disabled");
            let response = runtime.dispatch_daemon_value(method, serde_json::json!({}));
            assert!(!response.ok);
            let error = response.error.unwrap();
            assert_eq!(error.code, typed_error.code);
            assert_eq!(error.message, typed_error.message);
        }
        assert!(runtime.remote_file_status().is_empty());
        let response = runtime.dispatch_daemon_value("remote_file.status", serde_json::json!({}));
        assert_eq!(response.result.unwrap()["devices"], serde_json::json!([]));

        let typed_error = runtime
            .copy_clipboard_history_file("relative-fixture.txt")
            .err()
            .unwrap();
        let response = runtime.dispatch_daemon_value(
            "clipboard.record_file",
            serde_json::json!({"path": "relative-fixture.txt"}),
        );
        assert_eq!(typed_error.code, "invalid_file");
        let error = response.error.unwrap();
        assert_eq!(error.code, typed_error.code);
        assert_eq!(error.message, typed_error.message);

        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
