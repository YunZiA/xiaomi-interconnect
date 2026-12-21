//! 显式持有运行时的控制平面请求分发与子模块入口。

mod clipboard_api;
mod config_account_api;
mod mirror_api;
mod mishare_api;
pub(crate) mod snapshot;

use super::safe_error_chain;
use super::sync_lock::MutexExt;
use super::Runtime;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use crate::service_api::VERSION as SERVICE_API_VERSION;
use std::sync::Arc;

impl Runtime {
    pub(crate) fn dispatch_service_api(self: &Arc<Self>, input: &str) -> ServiceApiResponse {
        let request = match serde_json::from_str::<ServiceApiRequest>(input) {
            Ok(request) => request,
            Err(_) => return service_api_failure("invalid_request", "Invalid service API request"),
        };
        self.dispatch_service_api_typed(&request)
    }

    /// 进程内结构化服务 API 分发入口，避免无意义的 JSON 字符串二次解析。
    pub(crate) fn dispatch_service_api_typed(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> ServiceApiResponse {
        if request.version != SERVICE_API_VERSION {
            return service_api_failure("unsupported_version", "Unsupported service API version");
        }
        if self.is_closed() && request.method != "runtime.shutdown" {
            return service_api_failure("runtime_closed", "Runtime has been shut down");
        }

        if let Some(response) = self.handle_service_clipboard_method(request) {
            return response;
        }
        if let Some(response) = self.handle_mishare_method(request) {
            return response;
        }
        if let Some(response) = self.handle_mirror_synergy_notify_method(request) {
            return response;
        }

        match request.method.as_str() {
            "runtime.shutdown" => {
                self.shutdown_daemon_runtime();
                service_api_success(serde_json::json!({"accepted": true}))
            }
            "service.start" => match self.start_unified_service() {
                Ok(()) => service_api_success(self.service_api_snapshot()),
                Err(error) => service_api_failure("start_failed", safe_error_chain(&error)),
            },
            "service.stop" => {
                self.stop_unified_service();
                service_api_success(self.service_api_snapshot())
            }
            "service.snapshot" => service_api_success(self.service_api_snapshot()),
            "service.refresh_devices" => {
                self.request_ble_refresh();
                service_api_success(self.service_api_snapshot())
            }
            "service.capabilities" => service_api_success(serde_json::json!({
                "api": "clipboard_sync.service",
                "api_version": SERVICE_API_VERSION,
                "app_version": env!("CARGO_PKG_VERSION"),
                "protocols": ["xiaomi_lyra"],
                "content_types": [
                    "text/plain",
                    "image/png",
                    "image/jpeg",
                    "image/gif",
                    "image/bmp",
                    "image/tiff",
                    "image/heic",
                    "image/heif",
                    "application/octet-stream"
                ],
                "features": [
                    "bidirectional_text",
                    "outbound_images",
                    "outbound_files",
                    "authenticated_device_presence",
                    "remote_clipboard_history",
                    "source_device_labels",
                    "mishare_http_pull",
                    "express_channel_stream",
                    "shared_channel",
                    "device_profile",
                    "ring_find",
                    "notification_transfer",
                    "cross_device_messenger",
                    "app_handoff",
                    "distributed_kv_sync",
                    "aiot_actions",
                    "audio_cast_receiver",
                    "screen_mirror_cast",
                    "remote_file_management"
                ],
                "platform": std::env::consts::OS,
            })),
            // ── 插件业务服务 ───────────────────────────────────────────
            "plugin.capabilities" => {
                let properties: Vec<serde_json::Value> = self
                    .plugin_host
                    .properties
                    .snapshot()
                    .into_iter()
                    .map(|(property, value)| {
                        serde_json::json!({
                            "name": property.name(),
                            "index": property.as_i32(),
                            "value": match value {
                                crate::continuity::networking::PropertyValue::Int(v) => serde_json::json!(v),
                                crate::continuity::networking::PropertyValue::String(v) => serde_json::json!(v),
                            },
                        })
                    })
                    .collect();
                service_api_success(serde_json::json!({
                    "service_mask": self.plugin_host.aggregate_service_mask(),
                    "ble": self.transport.ble_roles.snapshot().0,
                    "services": self.plugin_host.business_service_names(),
                    "shared_channel_handlers": self.plugin_host.shared_channel.handler_count(),
                    "kv_service": "DistDatabaseService",
                    "local_device_id": self.plugin_host.kv_sync.local_device_id(),
                    "available_mediums": crate::continuity::transport::local_medium::available_mediums(),
                    "preferred_interface": crate::continuity::transport::local_medium::preferred_interface().map(|interface| serde_json::json!({
                        "name": interface.name,
                        "ip": interface.address.to_string(),
                        "medium": interface.medium,
                    })),
                    "properties": properties,
                }))
            }
            "ringfind.start" => {
                if !self.cross_device_flow_enabled() {
                    return service_api_failure(
                        "cross_device_flow_disabled",
                        "跨设备流转总开关已关闭，请先在「设置 → 设备互联」中开启",
                    );
                }
                let user = request
                    .params
                    .get("user_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(crate::paths::platform_name());
                let device = request
                    .params
                    .get("device_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(crate::paths::default_device_name());
                let target_device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let status = if !target_device_id.is_empty() {
                    let handle = self.plugin_host.ringfind.impl_handle();
                    let st = handle.set_remote_ringing(true);
                    self.send_xiaomi_ringfind(target_device_id, true);
                    self.schedule_ringfind_timeout();
                    st
                } else {
                    self.plugin_host.ringfind.impl_handle().start_ring(user, device)
                };
                service_api_success(serde_json::json!({ "status": status }))
            }
            "ringfind.stop" => {
                let target_device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                self.cancel_ringfind_timeout();
                self.send_xiaomi_ringfind(target_device_id, false);
                let status = self.plugin_host.ringfind.impl_handle().stop_ring();
                service_api_success(serde_json::json!({ "status": status }))
            }
            "ringfind.status" => service_api_success(serde_json::json!({
                "status": self.plugin_host.ringfind.impl_handle().status(),
            })),
            "deviceprofile.get" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str);
                match device_id {
                    Some(device_id) => match self.plugin_host.deviceprofile.remote_device_info(device_id) {
                        Some(info) => service_api_success(serde_json::json!({
                            "device_id": info.dev_id,
                            "battery": info.battery,
                            "charging_state": info.charging_state,
                            "charging": info.is_charging(),
                            "update_time": info.update_time,
                        })),
                        None => service_api_failure("not_found", "No profile for that device"),
                    },
                    None => {
                        let devices: Vec<serde_json::Value> = self
                            .plugin_host
                            .deviceprofile
                            .remote_devices()
                            .into_iter()
                            .map(|info| serde_json::json!({
                                "device_id": info.dev_id,
                                "battery": info.battery,
                                "charging_state": info.charging_state,
                                "update_time": info.update_time,
                            }))
                            .collect();
                        service_api_success(serde_json::json!({
                            "initial_sync": self.plugin_host.deviceprofile.initial_sync_done(),
                            "devices": devices,
                        }))
                    }
                }
            }
            "messenger.send" => {
                let Some(category) = request.params.get("category").and_then(serde_json::Value::as_str) else {
                    return service_api_failure("invalid_params", "category is required");
                };
                let content = request
                    .params
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let target = request.params.get("device_id").and_then(serde_json::Value::as_str).filter(|id| !id.is_empty());
                let result = match target {
                    Some(peer) => self.plugin_host.messenger.send_message_for(peer, category, content.as_bytes()),
                    None => self.plugin_host.messenger.send_message(category, content.as_bytes()),
                };
                match result {
                    Ok(()) => {
                        let (delivered, _) = self.plugin_host.flush_outbound();
                        service_api_success(serde_json::json!({
                            "queued": true,
                            "delivered": delivered > 0,
                        }))
                    }
                    Err(error) => service_api_failure("send_failed", safe_error_chain(&error)),
                }
            }
            "handoff.report" => {
                let session_id = request.params.get("session_id").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
                let task_id = request.params.get("task_id").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
                let code = request.params.get("code").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
                let msg = request
                    .params
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if let Some(peer) = request.params.get("device_id").and_then(serde_json::Value::as_str).filter(|id| !id.is_empty()) {
                    self.plugin_host.handoff.report_result_for(peer, session_id, task_id, code, msg);
                } else if !self.plugin_host.handoff.report_result(session_id, task_id, code, msg) {
                    return service_api_failure("invalid_params", "无法唯一确定接续任务的对端，请提供 device_id");
                }
                let (delivered, _) = self.plugin_host.flush_outbound();
                service_api_success(serde_json::json!({
                    "queued": true,
                    "delivered": delivered > 0,
                }))
            }
            "kv.put" => {
                let service_id = request.params.get("service_id").and_then(serde_json::Value::as_str).unwrap_or("kv");
                let peers = self.plugin_host.session_handle().active_peers();
                let default_device = if let [peer] = peers.as_slice() { peer.to_string() } else { String::new() };
                let device = request.params.get("device_id").and_then(serde_json::Value::as_str).unwrap_or(&default_device);
                let Some(key) = request.params.get("key").and_then(serde_json::Value::as_str) else {
                    return service_api_failure("invalid_params", "key is required");
                };
                let value = request.params.get("value").and_then(serde_json::Value::as_str).unwrap_or("");
                self.plugin_host
                    .kv_sync
                    .put_and_push(service_id, device, key, value.as_bytes().to_vec());
                let (delivered, _) = self.plugin_host.flush_outbound();
                service_api_success(serde_json::json!({
                    "stored": true,
                    "delivered": delivered > 0,
                }))
            }
            "kv.get" => {
                let service_id = request.params.get("service_id").and_then(serde_json::Value::as_str).unwrap_or("kv");
                let requested = request.params.get("device_id").and_then(serde_json::Value::as_str).unwrap_or("");
                let local_device = self.plugin_host.kv_sync.local_device_id();
                let device = if requested.is_empty() { local_device } else { requested };
                let Some(key) = request.params.get("key").and_then(serde_json::Value::as_str) else {
                    return service_api_failure("invalid_params", "key is required");
                };
                let store = self.plugin_host.kv_sync.store();
                let store = store.lock_or_recover();
                // 本地写入按本机设备 ID 分域，远端条目按对端设备 ID 分域；请求分域无记录时回退查询本机分域。
                let entry = store
                    .get(service_id, device, key)
                    .or_else(|| store.get(service_id, local_device, key));
                match entry {
                    Some(entry) => service_api_success(serde_json::json!({
                        "value": String::from_utf8_lossy(&entry.value),
                        "write_version": entry.write_version,
                    })),
                    None => service_api_failure("not_found", "KV key is not present"),
                }
            }
            "aiot.dispatch" => {
                let req: crate::services::aiot_action::AiActionRequest =
                    match serde_json::from_value(request.params.clone()) {
                        Ok(req) => req,
                        Err(error) => {
                            return service_api_failure(
                                "invalid_params",
                                format!("invalid action request: {error}"),
                            );
                        }
                    };
                match self.plugin_host.aiot.dispatch(&req) {
                    Ok(()) => {
                        let results = self.plugin_host.aiot.drain_results();
                        service_api_success(serde_json::json!({ "results": results }))
                    }
                    Err(error) => service_api_failure("action_failed", safe_error_chain(&error)),
                }
            }
            _ => service_api_failure("unsupported_method", "Unsupported service API method"),
        }
    }

    pub(crate) fn daemon_failure(
        self: &Arc<Self>,
        code: &'static str,
        fallback: &str,
    ) -> ServiceApiResponse {
        let message = self
            .last_error
            .lock_or_recover()
            .clone()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| fallback.to_owned());
        service_api_failure(code, message)
    }

    /// 进程内零字符串序列化派发入口（供 GPUI 前端与内部回调直接调用）。
    pub(crate) fn dispatch_daemon_value(
        self: &Arc<Self>,
        method: &str,
        params: serde_json::Value,
    ) -> ServiceApiResponse {
        let request = ServiceApiRequest {
            version: SERVICE_API_VERSION,
            method: method.to_owned(),
            params,
        };
        self.dispatch_daemon_request_typed(&request)
    }

    /// 文本 JSON 控制面入口（用于 `ui.sock` 单实例唤醒/外部调试协议与回归测试）。
    pub(crate) fn dispatch_daemon_request(self: &Arc<Self>, input: &str) -> ServiceApiResponse {
        let request = match serde_json::from_str::<ServiceApiRequest>(input) {
            Ok(request) => request,
            Err(_) => return service_api_failure("invalid_request", "Invalid daemon request"),
        };
        self.dispatch_daemon_request_typed(&request)
    }

    /// 结构化控制面分发主入口。
    pub(crate) fn dispatch_daemon_request_typed(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> ServiceApiResponse {
        if request.version != SERVICE_API_VERSION {
            return service_api_failure("unsupported_version", "Unsupported daemon API version");
        }
        if self.is_closed() && request.method != "runtime.shutdown" {
            return service_api_failure("runtime_closed", "Runtime has been shut down");
        }

        if request.method.starts_with("service.")
            || request.method.starts_with("mishare.")
            || request.method.starts_with("synergy.")
            || request.method.starts_with("mirror.")
            || request.method.starts_with("plugin.")
            || request.method.starts_with("ringfind.")
            || request.method.starts_with("deviceprofile.")
            || request.method.starts_with("notify_trans.")
            || request.method.starts_with("messenger.")
            || request.method.starts_with("handoff.")
            || request.method.starts_with("kv.")
            || request.method.starts_with("aiot.")
            || request.method.starts_with("remote_file.")
            || request.method.starts_with("hotspot.")
            || matches!(
                request.method.as_str(),
                "clipboard.send_text"
                    | "clipboard.send_file"
                    | "clipboard.send_files"
                    | "runtime.shutdown"
            )
        {
            return self.dispatch_service_api_typed(request);
        }

        if let Some(response) = self.handle_daemon_clipboard_method(request) {
            return response;
        }
        if let Some(response) = self.handle_config_account_method(request) {
            return response;
        }

        match request.method.as_str() {
            "runtime.last_error" => service_api_success(serde_json::json!({
                "message": self.last_error.lock_or_recover().clone().unwrap_or_default(),
            })),
            "runtime.info" => service_api_success(serde_json::json!({
                "device_name": self.device_name(),
                "device_id": self.config.device_id,
                "channel_port": self.config.sync_port,
            })),
            "identity.state" => {
                let snapshot = self.service_api_snapshot();
                service_api_success(
                    snapshot
                        .get("state")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({"phase": "native_unavailable"})),
                )
            }
            "ui.full_snapshot" => self.handle_ui_full_snapshot(),
            _ => service_api_failure("unsupported_method", "Unsupported daemon API method"),
        }
    }
}
