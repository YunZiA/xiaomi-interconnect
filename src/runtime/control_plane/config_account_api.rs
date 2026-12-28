//! 本地配置与小米账号凭据控制平面 API。

use crate::continuity::identity::account::ServiceToken;
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use crate::runtime::Runtime;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use std::sync::Arc;

impl Runtime {
    pub(super) fn handle_config_account_method(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> Option<ServiceApiResponse> {
        let response = match request.method.as_str() {
            "config.device_name.set" => {
                let Some(device_name) = request
                    .params
                    .get("device_name")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Device name is required",
                    ));
                };
                match self.set_device_name(device_name) {
                    Ok(()) => service_api_success(serde_json::json!({
                        "device_name": self.device_name(),
                    })),
                    Err(error) if error.downcast_ref::<std::io::Error>()
                        .is_some_and(|cause| cause.kind() == std::io::ErrorKind::InvalidInput) => {
                        service_api_failure("invalid_device_name", error.to_string())
                    }
                    Err(error) => {
                        self.set_last_error(format!("Save device name failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save local device name",
                        )
                    }
                }
            }
            "config.notifications.get" => service_api_success(serde_json::json!({
                "enabled": self.notifications_enabled(),
            })),
            "config.notifications.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Notification enabled state is required",
                    ));
                };
                match self.set_notifications_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({"enabled": enabled})),
                    Err(error) => {
                        self.set_last_error(format!("Save notifications setting failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save notification setting",
                        )
                    }
                }
            }
            "config.cross_device_flow.get" => service_api_success(serde_json::json!({
                "enabled": self.cross_device_flow_enabled(),
            })),
            "config.cross_device_flow.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "cross_device_flow enabled state is required",
                    ));
                };
                match self.set_cross_device_flow_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({ "enabled": enabled })),
                    Err(error) => {
                        self.set_last_error(format!(
                            "Save cross_device_flow setting failed: {error}"
                        ));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save cross-device flow setting",
                        )
                    }
                }
            }
            "config.notification_relay.get" => service_api_success(serde_json::json!({
                "enabled": self.notification_relay_enabled(),
            })),
            "config.notification_relay.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "notification_relay enabled state is required",
                    ));
                };
                match self.set_notification_relay_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({ "enabled": enabled })),
                    Err(error) => {
                        self.set_last_error(format!(
                            "Save notification_relay setting failed: {error}"
                        ));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save notification relay setting",
                        )
                    }
                }
            }
            "config.mirror_relay.get" => service_api_success(serde_json::json!({
                "enabled": self.mirror_relay_enabled(),
            })),
            "config.mirror_relay.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "mirror_relay enabled state is required",
                    ));
                };
                match self.set_mirror_relay_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({ "enabled": enabled })),
                    Err(error) => {
                        self.set_last_error(format!(
                            "Save mirror_relay setting failed: {error}"
                        ));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save mirror relay setting",
                        )
                    }
                }
            }
            "config.device_profile.get" => service_api_success(serde_json::json!(self.device_profile_state())),
            "config.network_direct.set" => {
                let Ok(mode) = serde_json::from_value(request.params["mode"].clone()) else {
                    return Some(service_api_failure("invalid_params", "请指定支持的设备身份"));
                };
                let direct_mode = request.params.get("wifi_direct_mode").filter(|v| !v.is_null());
                let advanced = request.params.get("network_advanced").filter(|v| !v.is_null());
                if direct_mode.is_none() && advanced.is_none() {
                    return Some(service_api_failure(
                        "invalid_params",
                        "请至少提供 wifi_direct_mode 或 network_advanced",
                    ));
                }
                if let Some(val) = direct_mode {
                    let Ok(parsed) = serde_json::from_value(val.clone()) else {
                        return Some(service_api_failure("invalid_params", "无效的无线直连模式"));
                    };
                    if let Err(error) = self.set_wifi_direct_mode(mode, parsed) {
                        return Some(service_api_failure("device_profile_failed", error.to_string()));
                    }
                }
                if let Some(val) = advanced {
                    let Ok(parsed) = serde_json::from_value(val.clone()) else {
                        return Some(service_api_failure("invalid_params", "无效的高级网络设置"));
                    };
                    if let Err(error) = self.set_network_advanced_settings(mode, parsed) {
                        return Some(service_api_failure("device_profile_failed", error.to_string()));
                    }
                }
                service_api_success(serde_json::json!(self.device_profile_state()))
            }
            "config.device_mode.set" | "config.transfer_preferences.set" => {
                let Ok(mode) = serde_json::from_value(request.params["mode"].clone()) else {
                    return Some(service_api_failure("invalid_params", "请指定支持的设备身份"));
                };
                let result = if request.method == "config.device_mode.set" {
                    self.set_device_mode(mode)
                } else {
                    let Ok(preferences) = serde_json::from_value(request.params["preferences"].clone()) else {
                        return Some(service_api_failure("invalid_params", "请提供完整的文件传输偏好"));
                    };
                    self.set_transfer_preferences(mode, preferences)
                };
                match result {
                    Ok(()) => service_api_success(serde_json::json!(self.device_profile_state())),
                    Err(error) => service_api_failure("device_profile_failed", error.to_string()),
                }
            }
            "config.spoof_as_pad.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "spoof_as_pad enabled state is required",
                    ));
                };
                match self.set_spoof_as_pad(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({"spoof_as_pad": enabled})),
                    Err(error) => {
                        self.set_last_error(format!("Save spoof_as_pad failed: {error}"));
                        self.daemon_failure("settings_save_failed", "Unable to save spoof_as_pad")
                    }
                }
            }
            "config.tray_flash.get" => service_api_success(serde_json::json!({
                "enabled": self.tray_flash_enabled(),
            })),
            "config.language.get" => service_api_success(serde_json::json!({
                "language": self.language().as_code(),
            })),
            "config.language.set" => {
                let Some(raw) = request
                    .params
                    .get("language")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Language code is required",
                    ));
                };
                let parsed = match serde_json::from_value::<crate::i18n::LanguagePreference>(
                    serde_json::Value::String(raw.to_owned()),
                ) {
                    Ok(lang) => lang,
                    Err(_) => {
                        return Some(service_api_failure(
                            "invalid_params",
                            "Unsupported language code",
                        ));
                    }
                };
                match self.set_language(parsed) {
                    Ok(()) => service_api_success(serde_json::json!({
                        "language": self.language().as_code(),
                    })),
                    Err(error) => {
                        self.set_last_error(format!("Save language setting failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save language setting",
                        )
                    }
                }
            }
            "config.tray_flash.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Tray flash enabled state is required",
                    ));
                };
                match self.set_tray_flash_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({"enabled": enabled})),
                    Err(error) => {
                        self.set_last_error(format!("Save tray flash setting failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save tray flash setting",
                        )
                    }
                }
            }
            "config.clipboard_sync.get" => service_api_success(serde_json::json!({
                "enabled": self.clipboard_sync_enabled(),
            })),
            "config.clipboard_sync.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard sync enabled state is required",
                    ));
                };
                match self.set_clipboard_sync_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({"enabled": enabled})),
                    Err(error) => {
                        self.set_last_error(format!("Save clipboard_sync setting failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save clipboard sync setting",
                        )
                    }
                }
            }
            "config.mishare_save_dir.get" => service_api_success(serde_json::json!({
                "path": self.file_transfer.download_dir().to_string_lossy(),
            })),
            "config.mishare_save_dir.set" => {
                let Some(path) = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "MiShare save directory path is required",
                    ));
                };
                match self.set_mishare_save_dir(std::path::Path::new(path)) {
                    Ok(()) => service_api_success(serde_json::json!({ "path": path })),
                    Err(error) => {
                        self.set_last_error(format!("Save mishare_save_dir failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save MiShare directory setting",
                        )
                    }
                }
            }
            "config.autostart.get" => service_api_success(serde_json::json!({
                "enabled": crate::host::autostart::is_enabled().unwrap_or(false),
            })),
            "config.autostart.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Autostart enabled state is required",
                    ));
                };
                match self.set_autostart_enabled(enabled) {
                    Ok(()) => service_api_success(serde_json::json!({ "enabled": enabled })),
                    Err(error) => {
                        self.set_last_error(format!("Save autostart setting failed: {error}"));
                        self.daemon_failure(
                            "settings_save_failed",
                            "Unable to save autostart setting",
                        )
                    }
                }
            }
            "account.load" => match self.load_credential() {
                1 => service_api_success(serde_json::json!({"logged_in": true})),
                0 => service_api_success(serde_json::json!({"logged_in": false})),
                _ => self.daemon_failure("credential_load_failed", "无法读取系统密钥环"),
            },
            "account.logged_in" => service_api_success(serde_json::json!({
                "logged_in": self.is_logged_in() == 1,
            })),
            "account.logout" => {
                if self.logout_account().is_ok() {
                    service_api_success(serde_json::json!({"accepted": true}))
                } else {
                    self.daemon_failure(
                        "logout_failed",
                        "Unable to clear Xiaomi account credentials",
                    )
                }
            }
            "account.store" => {
                let Some(user_id) = request
                    .params
                    .get("user_id")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Xiaomi user id is required",
                    ));
                };
                let Some(service_token) = request
                    .params
                    .get("service_token")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Xiaomi service token is required",
                    ));
                };
                let c_user_id = request
                    .params
                    .get("c_user_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let ssecurity = request
                    .params
                    .get("ssecurity")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let pass_token = request
                    .params
                    .get("pass_token")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                let token = ServiceToken {
                    sid: XIAOMI_ACCOUNT_SID.into(),
                    service_token: service_token.to_owned(),
                    user_id: user_id.to_owned(),
                    c_user_id: c_user_id.to_owned(),
                    ssecurity: ssecurity.to_owned(),
                    pass_token,
                    user_name: Some(user_id.to_owned()),
                };
                match self.install_credential(token, true) {
                    Ok(()) => service_api_success(serde_json::json!({"accepted": true})),
                    Err(error) => {
                        self.set_last_error(format!("Xiaomi credential storage failed: {error}"));
                        self.daemon_failure(
                            "credential_store_failed",
                            "Unable to save Xiaomi credentials",
                        )
                    }
                }
            }
            "account.user_name" => service_api_success(serde_json::json!({
                "name": self
                    .account
                    .credential
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|token| token.user_name.as_deref())
                    .unwrap_or("未登录"),
            })),
            _ => return None,
        };
        Some(response)
    }
}

#[cfg(test)]
mod tests {
    use crate::runtime::Runtime;
    use crate::service_api::VERSION;

    fn call(runtime: &std::sync::Arc<Runtime>, method: &str, params: serde_json::Value) -> crate::service_api::Response {
        let req = serde_json::json!({
            "version": VERSION,
            "method": method,
            "params": params,
        })
        .to_string();
        runtime.dispatch_daemon_request(&req)
    }

    #[test]
    fn cross_device_flow_switches_persist_independently_and_gate_actions() {
        let data_dir = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-flow-api-test-{}",
            uuid::Uuid::new_v4()
        ));
        let runtime = Runtime::open(&data_dir).expect("open runtime");

        // 连续修改不同配置项不得互相覆盖
        assert!(call(&runtime, "config.notifications.set", serde_json::json!({"enabled": false})).ok);
        assert!(call(&runtime, "config.notification_relay.set", serde_json::json!({"enabled": false})).ok);
        assert!(call(&runtime, "config.mirror_relay.set", serde_json::json!({"enabled": false})).ok);

        let snap = call(&runtime, "service.snapshot", serde_json::json!({}));
        assert!(snap.ok);
        let res = snap.result.unwrap();
        assert_eq!(res["cross_device_flow_enabled"], serde_json::json!(true));
        assert_eq!(res["notification_relay_enabled"], serde_json::json!(false));
        assert_eq!(res["mirror_relay_enabled"], serde_json::json!(false));

        // 投屏开关关闭时拒绝投屏请求
        let mirror_resp = call(
            &runtime,
            "mirror.open_screen",
            serde_json::json!({"device_id": "AABBCCDD", "ip": "198.51.100.10"}),
        );
        assert!(!mirror_resp.ok);
        assert_eq!(
            mirror_resp.error.as_ref().map(|e| e.code),
            Some("mirror_relay_disabled")
        );

        // 通知流转关闭时过滤入站通知上报
        let notify_resp = call(
            &runtime,
            "notify_trans.report",
            serde_json::json!({
                "peer_id": "AABBCCDD",
                "package_name": "org.example.chat",
                "title": "示例标题",
                "content": "示例内容"
            }),
        );
        assert!(notify_resp.ok);
        assert_eq!(
            notify_resp.result.unwrap()["reason"],
            serde_json::json!("relay_disabled")
        );

        // 关闭总开关并验证持久化和拦截行为
        assert!(call(&runtime, "config.cross_device_flow.set", serde_json::json!({"enabled": false})).ok);
        let ring_resp = call(
            &runtime,
            "ringfind.start",
            serde_json::json!({"device_id": "AABBCCDD"}),
        );
        assert!(!ring_resp.ok);
        assert_eq!(
            ring_resp.error.as_ref().map(|e| e.code),
            Some("cross_device_flow_disabled")
        );

        let mishare_resp = call(
            &runtime,
            "mishare.send",
            serde_json::json!({"path": "/tmp/nonexistent"}),
        );
        assert!(!mishare_resp.ok);
        assert_eq!(
            mishare_resp.error.as_ref().map(|e| e.code),
            Some("cross_device_flow_disabled")
        );

        // 重新打开 Runtime 验证所有开关持久化且互不覆盖
        let reopened = Runtime::open(&data_dir).expect("reopen runtime");
        assert!(!reopened.notifications_enabled());
        assert!(!reopened.cross_device_flow_enabled());
        assert!(!reopened.notification_relay_enabled());
        assert!(!reopened.mirror_relay_enabled());
        assert!(!reopened.plugin_host.notify_trans.is_relay_enabled());
        assert!(!reopened.plugin_host.is_mirror_relay_enabled());
        assert!(!reopened.file_transfer.is_inbound_enabled());

        reopened.shutdown_daemon_runtime();
        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn settings_roundtrip_updates_plugin_host_mishare_and_tray_flash() {
        let data_dir = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-settings-roundtrip-{}",
            uuid::Uuid::new_v4()
        ));
        let runtime = Runtime::open(&data_dir).expect("open runtime");

        // 1. 改名同步热更新 PluginHost 属性表
        assert!(call(
            &runtime,
            "config.device_name.set",
            serde_json::json!({"device_name": "桌面工作站"}),
        )
        .ok);
        assert_eq!(runtime.device_name(), "桌面工作站");
        let props = runtime.plugin_host.properties.snapshot();
        assert_eq!(
            props.get(&crate::continuity::networking::property::PropertyType::PropDeviceName),
            Some(&crate::continuity::networking::property::PropertyValue::String(
                "桌面工作站".to_owned()
            ))
        );

        // 2. 跨端剪贴板开关与 MiShare 保存目录收口进 AppConfig 与 FileTransferEngine
        assert!(call(
            &runtime,
            "config.clipboard_sync.set",
            serde_json::json!({"enabled": false}),
        )
        .ok);
        assert!(!runtime.clipboard_sync_enabled());

        let save_dir = data_dir.join("recv_files");
        assert!(call(
            &runtime,
            "config.mishare_save_dir.set",
            serde_json::json!({"path": save_dir.to_string_lossy()}),
        )
        .ok);
        assert_eq!(
            runtime.file_transfer.download_dir(),
            save_dir
        );

        // 3. 托盘闪烁请求原子消费
        assert!(call(
            &runtime,
            "config.tray_flash.set",
            serde_json::json!({"enabled": true}),
        )
        .ok);
        runtime.trigger_tray_flash();
        assert!(runtime.take_tray_flash_requested());
        assert!(!runtime.take_tray_flash_requested());

        // 4. 重开 Runtime 验证持久化闭环
        let reopened = Runtime::open(&data_dir).expect("reopen runtime");
        assert_eq!(reopened.device_name(), "桌面工作站");
        assert!(!reopened.clipboard_sync_enabled());
        assert_eq!(
            reopened.mishare_save_dir().as_deref(),
            Some(save_dir.to_string_lossy().as_ref())
        );
        assert!(reopened.tray_flash_enabled());

        reopened.shutdown_daemon_runtime();
        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(data_dir);
    }
}
