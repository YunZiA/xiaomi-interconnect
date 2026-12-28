//! JSON v1 只读诊断控制面分发入口。
//!
//! 仅保留 `service.snapshot`、`service.capabilities`、`plugin.capabilities`、
//! `ui.full_snapshot` 四个只读诊断方法；所有业务写操作统一经 `AppClient` / 强类型 IPC 执行。

pub(crate) mod snapshot;

use super::Runtime;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use crate::service_api::VERSION as SERVICE_API_VERSION;
use std::sync::Arc;

impl Runtime {
    /// 供回归测试构造版本化 JSON v1 控制面请求。
    #[cfg(test)]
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

    /// 文本 JSON 控制面入口（用于 `ui.sock` 本地只读诊断查询与回归测试）。
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn dispatch_daemon_request(self: &Arc<Self>, input: &str) -> ServiceApiResponse {
        let request = match serde_json::from_str::<ServiceApiRequest>(input) {
            Ok(request) => request,
            Err(_) => return service_api_failure("invalid_request", "Invalid daemon request"),
        };
        self.dispatch_daemon_request_typed(&request)
    }

    /// 结构化只读诊断控制面分发主入口。
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn dispatch_daemon_request_typed(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> ServiceApiResponse {
        if request.version != SERVICE_API_VERSION {
            return service_api_failure("unsupported_version", "Unsupported daemon API version");
        }
        if self.is_closed() {
            return service_api_failure("runtime_closed", "Runtime has been shut down");
        }

        match request.method.as_str() {
            "service.snapshot" => service_api_success(self.service_api_snapshot()),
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
            "ui.full_snapshot" => self.handle_ui_full_snapshot(),
            _ => service_api_failure("unsupported_method", "Unsupported daemon API method"),
        }
    }
}
