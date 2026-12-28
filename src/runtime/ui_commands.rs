//! 进程内桌面命令契约，不经过 JSON 控制面；保留 Runtime 对底层业务的所有权。

use super::{Domain, Runtime};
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

pub(crate) type CommandResult<T> = Result<T, CommandError>;

impl Runtime {
    fn legacy_command_error(&self, fallback: &'static str) -> anyhow::Error {
        let message = self
            .last_error
            .lock()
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

    /// 解析可见目标设备并校验其设备类型是否支持指定能力。
    /// 当目标已出现在当前可见设备列表中但不具备该能力时，返回稳定错误码 `device_not_supported`。
    pub(super) fn require_target_capability(
        self: &Arc<Self>,
        target: &str,
        supports: impl FnOnce(crate::continuity::device_type::DeviceCapabilities) -> bool,
        unsupported_message: &'static str,
    ) -> CommandResult<()> {
        let target = target.trim();
        if target.is_empty() || target == "default" {
            return Ok(());
        }
        let visible = self.current_visible_discovered_devices();
        let matched = match crate::runtime::sync::resolve_visible_device(&visible, target) {
            Ok(device) => device,
            Err(error) => return Err(CommandError::new("ambiguous_device", error.to_string())),
        };
        if let Some(device) = matched {
            if !supports(device.capabilities()) {
                return Err(CommandError::new(
                    "device_not_supported",
                    unsupported_message,
                ));
            }
        }
        Ok(())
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
            self.require_target_capability(
                target,
                |caps| caps.ringfind,
                "该设备不支持响铃查找",
            )?;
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
        self: &Arc<Self>,
        device_id: &str,
        auto_type: u8,
        frequency_band: u8,
    ) -> CommandResult<usize> {
        self.require_cross_device_flow()?;
        self.require_target_capability(
            device_id,
            |caps| caps.hotspot,
            "该设备不支持一键手机热点",
        )?;
        self.send_xiaomi_hotspot_open(device_id, auto_type, frequency_band)
    }

    pub(crate) fn stop_hotspot(self: &Arc<Self>, device_id: &str) -> CommandResult<usize> {
        self.send_xiaomi_hotspot_close(device_id)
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
            .lock()?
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
    fn desktop_and_readonly_v1_snapshot_observe_the_same_settings_and_history() {
        let dir = std::env::temp_dir().join(format!("app-contract-{}", uuid::Uuid::new_v4()));
        let runtime = Runtime::open(&dir).unwrap();
        runtime.set_notifications_enabled(false).unwrap();
        let snapshot = runtime
            .dispatch_daemon_value("ui.full_snapshot", serde_json::json!({}))
            .result
            .unwrap();
        assert_eq!(snapshot["notifications_enabled"], false);
        assert_eq!(snapshot["history"], serde_json::json!([]));
        assert_eq!(snapshot["transfers"], serde_json::json!([]));
        assert_eq!(snapshot["notifications"], serde_json::json!([]));

        // JSON v1 已裁剪为纯只读诊断，旧的领域读写方法统一返回 unsupported_method。
        for (method, params) in [
            (
                "config.notifications.set",
                serde_json::json!({"enabled": true}),
            ),
            ("clipboard.history", serde_json::json!({})),
            ("mishare.transfers", serde_json::json!({})),
            ("notify_trans.history", serde_json::json!({})),
        ] {
            let response = runtime.dispatch_daemon_value(method, params);
            assert!(!response.ok, "{method}");
            assert_eq!(response.error.unwrap().code, "unsupported_method", "{method}");
        }
        assert!(!runtime.notifications_enabled());

        runtime.set_notifications_enabled(true).unwrap();
        assert!(runtime.notifications_enabled());
        let refreshed = runtime
            .dispatch_daemon_value("ui.full_snapshot", serde_json::json!({}))
            .result
            .unwrap();
        assert_eq!(refreshed["notifications_enabled"], true);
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
                runtime.send_mishare_files(&[], "", Default::default()).err().unwrap(),
            ),
        ];
        for (method, typed_error) in command_errors {
            assert_eq!(typed_error.code, "cross_device_flow_disabled");
            let response = runtime.dispatch_daemon_value(method, serde_json::json!({}));
            assert!(!response.ok, "{method}");
            assert_eq!(response.error.unwrap().code, "unsupported_method", "{method}");
        }
        assert!(runtime.remote_file_status().is_empty());
        let response = runtime.dispatch_daemon_value("remote_file.status", serde_json::json!({}));
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "unsupported_method");

        let typed_error = runtime
            .copy_clipboard_history_file("relative-fixture.txt")
            .err()
            .unwrap();
        assert_eq!(typed_error.code, "invalid_file");
        let response = runtime.dispatch_daemon_value(
            "clipboard.record_file",
            serde_json::json!({"path": "relative-fixture.txt"}),
        );
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "unsupported_method");

        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capability_gates_reject_unsupported_device_types_across_typed_and_json_commands() {
        let dir = std::env::temp_dir().join(format!(
            "ui-device-capability-gate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig::load_readonly(&dir);
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let runtime = Runtime::from_parts(config, db, Some("FEEDBEEF".into())).unwrap();

        let account_uid = "fixture-account";
        let account_hash = [0x12, 0x34];
        *runtime.account.same_account_hash.lock().unwrap() = Some(account_hash);
        *runtime.account.credential.lock().unwrap() =
            Some(crate::continuity::identity::account::ServiceToken {
                sid: crate::continuity::identity::account::XIAOMI_ACCOUNT_SID.into(),
                user_id: account_uid.into(),
                c_user_id: String::new(),
                service_token: "fixture-token".into(),
                ssecurity: "fixture-ssecurity".into(),
                pass_token: None,
                user_name: Some("示例用户".into()),
            });
        runtime
            .transport
            .service_requested
            .store(true, std::sync::atomic::Ordering::Release);
        crate::continuity::discovery::endpoint_cache::set_account_cache_owner(&dir, account_uid)
            .unwrap();

        let stop = crate::runtime::service_bus::ServiceStopToken::default();
        let p2p = runtime.build_p2p_client(
            stop.clone(),
            Arc::new(crate::services::clipboard::history::OutboundClipboardHistory::new()),
        );
        let test_gen = Arc::new(crate::runtime::sync::ServiceGeneration::new(1, stop, None, p2p));
        runtime.transport.install_generation(Arc::clone(&test_gen));

        for (id, kind, name) in [
            ("AA000001", 1u8, "示例手机"),
            ("AA000002", 2u8, "示例平板"),
            ("AA000004", 4u8, "示例电脑"),
            ("AA000003", 3u8, "示例电视"),
        ] {
            let written = crate::continuity::discovery::endpoint_cache::upsert_endpoint_entry(
                &dir,
                Some(account_uid),
                id,
                |obj| {
                    obj.insert("device_type".into(), serde_json::json!(kind));
                    obj.insert("device_name".into(), serde_json::json!(name));
                    obj.insert("updated_at_ms".into(), serde_json::json!(1_700_000_000_000i64));
                },
            )
            .unwrap();
            assert!(written);
            test_gen
                .peers
                .write()
                .unwrap()
                .connected_xiaomi_devices
                .insert(id.to_string());
        }

        // PC 不允许投屏、最近应用、热点与远程文件管理。
        let pc_denied = [
            (
                "mirror.open_screen",
                serde_json::json!({"device_id": "AA000004"}),
                runtime.open_mirror_screen("AA000004", "").err().unwrap(),
            ),
            (
                "mirror.query_recent_apps",
                serde_json::json!({"device_id": "AA000004"}),
                runtime.query_recent_apps("AA000004").err().unwrap(),
            ),
            (
                "mirror.open_recent_app",
                serde_json::json!({"device_id": "AA000004", "package_name": "com.example.app"}),
                runtime
                    .open_recent_app("AA000004", 1, "com.example.app")
                    .err()
                    .unwrap(),
            ),
            (
                "hotspot.start",
                serde_json::json!({"device_id": "AA000004"}),
                runtime.start_hotspot("AA000004", 0, 0).err().unwrap(),
            ),
            (
                "remote_file.connect",
                serde_json::json!({"device_id": "AA000004"}),
                runtime.remote_file_connect("AA000004").err().unwrap(),
            ),
            (
                "remote_file.list",
                serde_json::json!({"device_id": "AA000004", "path": "/sdcard"}),
                runtime.remote_file_list("AA000004", "/sdcard").err().unwrap(),
            ),
            (
                "remote_file.mount_open",
                serde_json::json!({"device_id": "AA000004"}),
                runtime.remote_file_mount_open("AA000004").err().unwrap(),
            ),
        ];
        for (method, params, typed_error) in pc_denied {
            assert_eq!(typed_error.code, "device_not_supported", "{method}");
            let response = runtime.dispatch_daemon_value(method, params);
            assert!(!response.ok, "{method}");
            assert_eq!(response.error.unwrap().code, "unsupported_method", "{method}");
        }

        // JSON v1 写命令（如 mirror.cast）已裁剪，统一返回 unsupported_method。
        let cast_resp = runtime.dispatch_daemon_value(
            "mirror.cast",
            serde_json::json!({"device_id": "AA000004", "device_key": "AA000004"}),
        );
        assert!(!cast_resp.ok);
        assert_eq!(cast_resp.error.unwrap().code, "unsupported_method");

        // PC 允许响铃查找（不返回 device_not_supported），电视仍被拒绝。
        assert!(runtime
            .start_ringfind("example-user", "example-device", "AA000004")
            .is_ok());
        assert_eq!(
            runtime
                .start_ringfind("example-user", "example-device", "AA000003")
                .err()
                .unwrap()
                .code,
            "device_not_supported"
        );
        let tv_ring_resp = runtime.dispatch_daemon_value(
            "ringfind.start",
            serde_json::json!({"device_id": "AA000003"}),
        );
        assert!(!tv_ring_resp.ok);
        assert_eq!(tv_ring_resp.error.unwrap().code, "unsupported_method");

        // 平板不支持手机热点。
        assert_eq!(
            runtime.start_hotspot("AA000002", 0, 0).err().unwrap().code,
            "device_not_supported"
        );

        // 支持投屏的手机在无可用 WLAN 连接时查询/打开最近应用不得假成功，应返回 device_offline；空包名应返回 invalid_package。
        assert_eq!(
            runtime.query_recent_apps("AA000001").err().unwrap().code,
            "device_offline"
        );
        assert_eq!(
            runtime
                .open_recent_app("AA000001", 1, "com.example.app")
                .err()
                .unwrap()
                .code,
            "device_offline"
        );
        assert_eq!(
            runtime
                .open_recent_app("AA000001", 1, "   ")
                .err()
                .unwrap()
                .code,
            "invalid_package"
        );

        // 支持热点的手机在无可用 WLAN/BLE 路由时不得假成功返回 Ok(0)，应报错并落入 Failed。
        let offline_err = runtime
            .start_hotspot("AA000001", 0, 0)
            .expect_err("无路由时应返回错误");
        assert_eq!(offline_err.code, "hotspot_route_unavailable");
        let hs = runtime
            .plugin_host
            .hotspot
            .device_state("AA000001")
            .expect("hotspot failed state");
        assert_eq!(hs.phase, crate::services::hotspot::HotspotPhase::Failed);
        assert!(hs.error_message.as_deref().is_some_and(|m| !m.is_empty()));
        assert_eq!(
            runtime
                .connect_hotspot_wifi("AA000001")
                .err()
                .unwrap()
                .code,
            "hotspot_not_active"
        );

        // 电视不支持文件互传。
        let dummy_file = dir.join("fixture.txt");
        std::fs::write(&dummy_file, b"hello").unwrap();
        assert_eq!(
            runtime
                .send_mishare_files(std::slice::from_ref(&dummy_file), "AA000003", Default::default())
                .err()
                .unwrap()
                .code,
            "device_not_supported"
        );

        // 只读跟进不注册尚未建连的平板，也不返回已登记但不支持远程文件的设备。
        let service = &runtime.plugin_host.remote_file;
        service.register_peer("AA000001", "示例手机", "");
        service.register_peer("AA000003", "示例电视", "");
        let before = runtime.remote_file_status_snapshot();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].device_id, "AA000001");
        assert_eq!(before[0].auth_status, "idle");
        assert_eq!(service.device_states().len(), 2);

        // remote_file.status 只包含手机与平板，不包含 PC 与电视。
        let rf_ids: Vec<String> = runtime
            .remote_file_status()
            .into_iter()
            .map(|s| s.device_id)
            .collect();
        assert!(rf_ids.iter().any(|id| id == "AA000001"));
        assert!(rf_ids.iter().any(|id| id == "AA000002"));
        assert!(!rf_ids.iter().any(|id| id == "AA000004"));
        assert!(!rf_ids.iter().any(|id| id == "AA000003"));

        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
