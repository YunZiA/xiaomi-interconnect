//! JSON v1 只读诊断控制面分发入口。
//!
//! 仅保留 `service.snapshot`、`service.capabilities`、`plugin.capabilities`、
//! `ui.full_snapshot` 四个只读诊断方法；所有业务写操作统一经 `AppClient` / 强类型 IPC 执行。

pub(crate) mod snapshot;

use super::Runtime;
use crate::host::device_profile::DeviceMode;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use crate::service_api::VERSION as SERVICE_API_VERSION;
use std::sync::Arc;

/// 只读 API 展示身份支持的功能。具体服务是否已启用由插件注册表决定。
fn supported_features(mode: DeviceMode) -> &'static [&'static str] {
    if mode == DeviceMode::OtherPc {
        return &[
            "bidirectional_text", "outbound_images", "outbound_files",
            "authenticated_device_presence", "remote_clipboard_history",
            "source_device_labels", "express_channel_stream", "remote_file_management",
        ];
    }
    &[
        "bidirectional_text", "outbound_images", "outbound_files",
        "authenticated_device_presence", "remote_clipboard_history",
        "source_device_labels", "mishare_http_pull", "express_channel_stream",
        "shared_channel", "device_profile", "ring_find", "notification_transfer",
        "cross_device_messenger", "app_handoff", "distributed_kv_sync", "aiot_actions",
        "audio_cast_receiver", "screen_mirror_cast", "remote_file_management",
    ]
}

impl Runtime {
    fn service_features(&self) -> Vec<&'static str> {
        let mode = self.device_mode();
        let mut features = supported_features(mode).to_vec();
        // 其他电脑只从在用副身份补充已开放的业务，不能据此宣称整套电脑服务可用。
        if mode == DeviceMode::OtherPc && self.secondary_engine().is_some() {
            features.extend(["shared_channel", "ring_find", "notification_transfer", "screen_mirror_cast"]);
        }
        features
    }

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
                "features": self.service_features(),
                "platform": std::env::consts::OS,
            })),
            "plugin.capabilities" => {
                // 旧模式保留兼容清单。自定义方案按各引擎实际准入合并，避免报告已停用的线路。
                let other = self.device_mode() == DeviceMode::OtherPc;
                let registry = &self.plugin_host.registry;
                let additional = self.identities.active_engines();
                let active_only = other || self.sdk_host.assignment().is_some();
                let mut mask = 0;
                let mut shared = false;
                let services: Vec<String> = if active_only {
                    let mut names = std::collections::BTreeSet::new();
                    for source in std::iter::once(registry).chain(additional.iter().map(|e| e.registry())) {
                        mask |= source.capability_mask();
                        shared |= source.is_enabled("com.milink.service:shared_channel");
                        for spec in source.specifications() {
                            names.extend(source.wlan_profile(&spec.canonical_name)
                                .map(|profile| profile.allowed_wire_services)
                                .filter(|names| !names.is_empty())
                                .unwrap_or_else(|| vec![spec.canonical_name]));
                        }
                    }
                    names.into_iter().collect()
                } else {
                    mask = self.plugin_host.aggregate_service_mask();
                    shared = true;
                    self.plugin_host.business_service_names().into_iter().map(str::to_owned).collect()
                };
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
                    "service_mask": mask,
                    "ble": self.transport.ble_roles.snapshot().0,
                    "services": services,
                    "shared_channel_handlers": if shared { self.plugin_host.shared_channel.handler_count() } else { 0 },
                    "kv_service": if other { "" } else { "DistDatabaseService" },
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
