//! control plane operations on an explicitly owned runtime.

use super::clipboard::local_clipboard_file_record;
use super::history::pending_event_batch;
use super::runtime_build_id;
use super::safe_error_chain;
use super::sync::discovered_device_values;
use super::Runtime;
use super::MAX_HISTORY_ITEMS;
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use crate::service_api::VERSION as SERVICE_API_VERSION;
use crate::host::storage::ClipboardRecord;
use crate::continuity::identity::account::ServiceToken;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

impl Runtime {
    pub(crate) fn service_api_snapshot(self: &Arc<Self>) -> serde_json::Value {
        let devices = self.current_visible_discovered_devices();
        let authenticated_routes = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .len();
        let state = self.transport.client.lock().unwrap().state();
        let message_center_ready = matches!(
            state,
            crate::runtime::sync_state::SyncState::MessageCenterReady { .. }
        );
        // BLE advertisements only prove proximity. A Xiaomi device is connected
        // for clipboard purposes once an authenticated logical route exists;
        // counting advertisements here made the UI claim sync was ready while
        // phone-to-PC events could not arrive.
        let ble_clipboard_ready = self.transport.ble_clipboard_ready.load(Ordering::Acquire);
        let transport_ready =
            message_center_ready || authenticated_routes > 0 || ble_clipboard_ready;
        let listener_running = self.transport.helper_running.load(Ordering::Acquire);
        let last_error = self.last_error.lock().unwrap().clone();
        let visible_connected = devices
            .iter()
            .filter(|d| {
                d.connection_state
                    == crate::continuity::discovery::mdns::ConnectionState::Connected
                    && d.sync_capable
            })
            .count();
        let connected_device_count = visible_connected
            .max(authenticated_routes)
            .max(usize::from(message_center_ready))
            .max(usize::from(ble_clipboard_ready));
        serde_json::json!({
            "running": self.transport.service_requested.load(Ordering::Acquire),
            "listener_running": listener_running,
            "transport_ready": transport_ready,
            "clipboard_monitor_running": self.clipboard.clipboard_monitor_running.load(Ordering::Acquire),
            "connected_device_count": connected_device_count,
            "protocol": "xiaomi_lyra",
            "platform": std::env::consts::OS,
            "app_version": env!("CARGO_PKG_VERSION"),
            "build_id": runtime_build_id(),
            "helper_start_count": self.transport.helper_start_count.load(Ordering::Acquire),
            "pending_event_count": self.history.pending_events.lock().unwrap().len(),
            "logged_in": self.is_logged_in() == 1,
            "state": state,
            "devices": discovered_device_values(&devices),
            "last_error": last_error,
        })
    }

    pub(crate) fn dispatch_service_api(self: &Arc<Self>, input: &str) -> ServiceApiResponse {
        let request = match serde_json::from_str::<ServiceApiRequest>(input) {
            Ok(request) => request,
            Err(_) => return service_api_failure("invalid_request", "Invalid service API request"),
        };
        if request.version != SERVICE_API_VERSION {
            return service_api_failure("unsupported_version", "Unsupported service API version");
        }
        if self.is_closed() && request.method != "runtime.shutdown" {
            return service_api_failure("runtime_closed", "Runtime has been shut down");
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
                    "audio_cast_receiver"
                ],
                "platform": std::env::consts::OS,
            })),
            "clipboard.send_text" => {
                let Some(text) = request
                    .params
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure("invalid_params", "Clipboard text is required");
                };
                match self.send_xiaomi_text(text) {
                    Ok(()) => service_api_success(serde_json::json!({"accepted": true})),
                    Err(code) => {
                        let message = self
                            .last_error
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "Clipboard send failed".to_owned());
                        service_api_failure(
                            if code == -2 {
                                "not_connected"
                            } else {
                                "send_failed"
                            },
                            message,
                        )
                    }
                }
            }
            "clipboard.send_file" => {
                let Some(path) = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard file path is required",
                    );
                };
                let mime_type = request
                    .params
                    .get("mime_type")
                    .and_then(serde_json::Value::as_str);
                match self.send_xiaomi_file(path, mime_type) {
                    Ok(()) => service_api_success(serde_json::json!({"accepted": true})),
                    Err(code) => {
                        let message = self
                            .last_error
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "Clipboard file send failed".to_owned());
                        service_api_failure(
                            if code == -2 {
                                "not_connected"
                            } else if code == -1 {
                                "invalid_file"
                            } else {
                                "send_failed"
                            },
                            message,
                        )
                    }
                }
            }
            "clipboard.send_files" => {
                let Some(paths) = request
                    .params
                    .get("paths")
                    .and_then(serde_json::Value::as_array)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is required",
                    );
                };
                let paths: Vec<String> = paths
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect();
                if paths.is_empty() {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is empty",
                    );
                }
                if paths.len() == 1 {
                    match self.send_xiaomi_file(&paths[0], None) {
                        Ok(()) => {
                            service_api_success(serde_json::json!({"accepted": true}))
                        }
                        Err(code) => service_api_failure(
                            if code == -2 { "not_connected" } else { "send_failed" },
                            "Clipboard file send failed",
                        ),
                    }
                } else {
                    match self.send_xiaomi_files(&paths) {
                        Ok(()) => {
                            service_api_success(serde_json::json!({"accepted": true}))
                        }
                        Err(code) => {
                            let message = self
                                .last_error
                                .lock()
                                .unwrap()
                                .clone()
                                .unwrap_or_else(|| "Clipboard files send failed".to_owned());
                            service_api_failure(
                                if code == -2 {
                                    "not_connected"
                                } else if code == -1 {
                                    "invalid_file"
                                } else {
                                    "send_failed"
                                },
                                message,
                            )
                        }
                    }
                }
            }
            "mishare.status" => {
                let transfers = self.file_transfer.list_transfers();
                service_api_success(serde_json::json!({
                    "enabled": true,
                    "service": "com.xiaomi.mirror:CrossFileShare",
                    "active_transfers": transfers,
                    "download_dir": self.config.data_dir.join("downloads"),
                }))
            }
            "mishare.transfers" => {
                let transfers = self.file_transfer.list_transfers();
                service_api_success(serde_json::json!(transfers))
            }
            "mishare.clear_transfers" => {
                self.file_transfer.clear_transfers();
                service_api_success(serde_json::json!({ "cleared": true }))
            }
            "mishare.report_progress" => {
                let transfer_id = request
                    .params
                    .get("transfer_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("inbound");
                let file_name = request
                    .params
                    .get("file_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("received_file");
                let transferred_bytes = request
                    .params
                    .get("transferred_bytes")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0);
                let total_bytes = request
                    .params
                    .get("total_bytes")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(1);
                let is_complete = request
                    .params
                    .get("is_complete")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                self.file_transfer.report_external_progress(
                    transfer_id,
                    file_name,
                    transferred_bytes,
                    total_bytes,
                    is_complete,
                );
                service_api_success(serde_json::json!({ "ok": true }))
            }
            "notify_trans.report" => {
                let peer_id = request
                    .params
                    .get("peer_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("小米手机");
                let msg = crate::services::notify_trans::NotificationMessage {
                    package_name: request
                        .params
                        .get("package_name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    category: request
                        .params
                        .get("category")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    title: request
                        .params
                        .get("title")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    content: request
                        .params
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    verify_code: request
                        .params
                        .get("verify_code")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    device_name: request
                        .params
                        .get("device_name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    timestamp: request
                        .params
                        .get("timestamp")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0),
                    ..Default::default()
                };
                let item = self.plugin_host.notify_trans.record_notification(peer_id, &msg);
                service_api_success(serde_json::json!({ "ok": true, "item": item }))
            }
            "notify_trans.history" => {
                let list = self.plugin_host.notify_trans.list_history();
                service_api_success(serde_json::json!({ "notifications": list }))
            }
            "notify_trans.delete" => {
                let Some(id) = request.params.get("id").and_then(serde_json::Value::as_i64) else {
                    return service_api_failure("invalid_params", "Notification id is required");
                };
                let deleted = self.plugin_host.notify_trans.delete_history_item(id);
                service_api_success(serde_json::json!({ "deleted": deleted }))
            }
            "notify_trans.clear" => {
                self.plugin_host.notify_trans.clear_history();
                service_api_success(serde_json::json!({ "cleared": true }))
            }
            "synergy.status" => {
                // Host-side input injection only; the Android synergy path is
                // Binder-based with no confirmed LAN protocol.
                service_api_success(serde_json::json!({
                    "input_device": self.plugin_host.synergy.has_input_device(),
                    "wire_protocol": false,
                }))
            }
            "synergy.send_key" => {
                let Some(keycode) = request.params.get("keycode").and_then(serde_json::Value::as_u64) else {
                    return service_api_failure("invalid_params", "Missing 'keycode' parameter");
                };
                let action = request.params.get("action").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
                let event = crate::services::synergy::protocol::SynergyKeyEvent {
                    android_keycode: keycode as i32,
                    action: action as i32,
                    meta_state: 0,
                };
                self.plugin_host.synergy.handle_key(&event);
                service_api_success(serde_json::json!({
                    "accepted": self.plugin_host.synergy.has_input_device(),
                    "event": {
                        "android_keycode": event.android_keycode,
                        "action": event.action,
                    }
                }))
            }
            "synergy.send_pointer" => {
                let dx = request.params.get("dx").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
                let dy = request.params.get("dy").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
                let buttons = request.params.get("buttons").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
                let wheel = request.params.get("wheel").and_then(serde_json::Value::as_f64).unwrap_or(0.0) as f32;
                let event = crate::services::synergy::protocol::SynergyPointerEvent::new_relative(dx, dy, buttons);
                let event = crate::services::synergy::protocol::SynergyPointerEvent {
                    wheel_delta: wheel,
                    ..event
                };
                self.plugin_host.synergy.handle_pointer(&event);
                service_api_success(serde_json::json!({
                    "accepted": self.plugin_host.synergy.has_input_device(),
                }))
            }
            "mirror.status" => {
                let session = &self.plugin_host.cast;
                service_api_success(serde_json::json!({
                    "sink": session.sink().is_some(),
                    "protocol": session.protocol().map(|protocol| protocol.as_str()),
                    "state": match session.current_state() {
                        crate::services::mirror::session::CastSessionState::Idle => "idle",
                        crate::services::mirror::session::CastSessionState::Negotiating => "negotiating",
                        crate::services::mirror::session::CastSessionState::Streaming => "streaming",
                        crate::services::mirror::session::CastSessionState::Paused => "paused",
                        crate::services::mirror::session::CastSessionState::Terminated => "terminated",
                    },
                    "active_device": session.active_device(),
                }))
            }
            "mirror.cast" => {
                let Some(device_key) = request
                    .params
                    .get("device_key")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure("invalid_params", "device_key is required");
                };
                match self.plugin_host.cast.start_cast(device_key) {
                    Ok(()) => service_api_success(serde_json::json!({
                        "state": "streaming",
                        "protocol": self.plugin_host.cast.protocol().map(|p| p.as_str()),
                    })),
                    Err(crate::services::mirror::session::CastError::NoSink) => {
                        service_api_failure("cast_unavailable", "No cast receiver backend is configured")
                    }
                    Err(error) => service_api_failure("cast_failed", error.to_string()),
                }
            }
            "mirror.stop" => {
                self.plugin_host.cast.stop();
                service_api_success(serde_json::json!({ "state": "terminated" }))
            }
            "mishare.prepare_send" => {
                let Some(file_path) = request.params.get("path").and_then(serde_json::Value::as_str) else {
                    return service_api_failure("invalid_params", "Missing 'path' parameter");
                };
                let path = std::path::Path::new(file_path);
                if !path.exists() {
                    return service_api_failure("file_not_found", "Specified file does not exist");
                }
                let transfer_id = uuid::Uuid::new_v4().to_string();
                match crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(path, &transfer_id) {
                    Ok(meta) => service_api_success(serde_json::json!({
                        "transfer_id": meta.transfer_id,
                        "file_name": meta.file_name,
                        "file_size": meta.file_size,
                        "mime_type": meta.mime_type,
                        "sha256_hash": meta.sha256_hash,
                        "total_chunks": meta.total_chunks,
                        "chunk_size": meta.chunk_size,
                    })),
                    Err(err) => service_api_failure("meta_failed", format!("Failed to read file metadata: {err}")),
                }
            }
            "mishare.send" => {
                let mut all_paths: Vec<String> = Vec::new();
                if let Some(arr) = request.params.get("paths").and_then(serde_json::Value::as_array) {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            all_paths.push(s.to_owned());
                        }
                    }
                }
                if let Some(single) = request.params.get("path").and_then(serde_json::Value::as_str) {
                    all_paths.push(single.to_owned());
                }
                if all_paths.is_empty() {
                    return service_api_failure("invalid_params", "Missing 'path' or 'paths' parameter");
                }
                let file_path = all_paths[0].as_str();
                let path = std::path::Path::new(file_path);
                if !path.exists() {
                    return service_api_failure("file_not_found", "Specified file does not exist");
                }
                let target = request.params.get("target").and_then(serde_json::Value::as_str).unwrap_or("");
                let transfer_id = uuid::Uuid::new_v4().to_string();
                let meta = match crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(path, &transfer_id) {
                    Ok(m) => m,
                    Err(err) => return service_api_failure("meta_failed", format!("Failed to prepare metadata: {err}")),
                };

                let size_str = crate::services::file_transfer::engine::format_bytes_human(meta.file_size);
                let matched_dev = if !target.is_empty() {
                    self.current_visible_discovered_devices()
                        .into_iter()
                        .find(|d| {
                            d.device_id.eq_ignore_ascii_case(target)
                                || d.device_name.eq_ignore_ascii_case(target)
                        })
                } else {
                    self.current_visible_discovered_devices().into_iter().next()
                };
                let is_ble_only = matched_dev
                    .as_ref()
                    .is_some_and(|d| d.ip_addresses.is_empty() || d.kcp_port.is_none());
                let target_display = matched_dev
                    .map(|d| d.device_name)
                    .unwrap_or_else(|| target.to_string());
                let size_with_hint = if is_ble_only {
                    format!("{size_str} · 连接同一 Wi-Fi 更快")
                } else {
                    size_str
                };
                crate::host::notify::mishare_sending(
                    &meta.file_name,
                    &size_with_hint,
                    (!target_display.is_empty()).then_some(target_display.as_str()),
                    Some(path),
                );
                match self.send_mishare_to_device(path, &transfer_id, target) {
                    Ok((target_name, transport)) => {
                        crate::host::notify::mishare_sent(
                            &meta.file_name,
                            (!target_name.is_empty()).then_some(target_name.as_str()),
                            Some(path),
                        );
                        service_api_success(serde_json::json!({
                            "status": "completed",
                            "transfer_id": meta.transfer_id,
                            "file_name": meta.file_name,
                            "file_size": meta.file_size,
                            "target": target_name,
                            "transport": transport,
                        }))
                    }
                    Err(err) => {
                        let message = format!("隔空互传发送失败: {err}");
                        self.set_last_error(&message);
                        service_api_failure("send_failed", message)
                    }
                }
            }
            "mishare.receive_push" => {
                let target = request
                    .params
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let addr: std::net::SocketAddr = match target.parse() {
                    Ok(addr) => addr,
                    Err(_) => {
                        return service_api_failure("invalid_params", "target must be host:port");
                    }
                };
                let dest = std::path::PathBuf::from(
                    request
                        .params
                        .get("dest")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("."),
                );
                let received = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        service_api_failure("runtime_failed", format!("Tokio runtime: {error}"))
                    })
                    .and_then(|rt| {
                        rt.block_on(
                            crate::services::file_transfer::PcPushClient::receive_one(
                                addr, &dest,
                            ),
                        )
                        .map_err(|error| service_api_failure("push_failed", error.to_string()))
                    });
                match received {
                    Ok(file) => service_api_success(serde_json::json!({
                        "file_name": file.file_name,
                        "path": file.path.display().to_string(),
                        "size": file.size,
                        "sha256": file.sha256,
                    })),
                    Err(response) => response,
                }
            }
            "mishare.cancel" => {
                let task_id = request
                    .params
                    .get("task_id")
                    .or_else(|| request.params.get("transfer_id"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let request_id = request
                    .params
                    .get("request_id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(1) as i32;
                use prost::Message;
                let cancel_pkt = crate::services::file_transfer::protocol::MiShareFileSendProtocol {
                    tag: crate::services::file_transfer::protocol::MISHARE_TAG_FILE_SEND_CANCEL,
                    body: crate::services::file_transfer::protocol::MiShareFileSendCancel {
                        request_id,
                        task_id: task_id.to_string(),
                        cancel_reason: 2,
                    }
                    .encode_to_vec(),
                    version: 1,
                }
                .encode_to_vec();
                service_api_success(serde_json::json!({
                    "status": "cancelled",
                    "task_id": task_id,
                    "packet_len": cancel_pkt.len(),
                }))
            }
            // ── plugin business services ───────────────────────────────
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
                                crate::continuity::networking::PropertyValue::Bytes(v) => serde_json::json!(hex::encode(v)),
                            },
                        })
                    })
                    .collect();
                service_api_success(serde_json::json!({
                    "service_mask": self.plugin_host.aggregate_service_mask(),
                    "services": self.plugin_host.business_service_names(),
                    "shared_channel_handlers": self.plugin_host.shared_channel.handler_count(),
                    "kv_service": "DistDatabaseService",
                    "local_device_id": self.plugin_host.kv_sync.local_device_id(),
                    "available_mediums": crate::transport::local_medium::available_mediums(),
                    "preferred_interface": crate::transport::local_medium::preferred_interface().map(|interface| serde_json::json!({
                        "name": interface.name,
                        "ip": interface.address.to_string(),
                        "medium": interface.medium,
                    })),
                    "properties": properties,
                }))
            }
            "ringfind.start" => {
                let user = request
                    .params
                    .get("user_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Linux");
                let device = request
                    .params
                    .get("device_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Linux PC");
                let target_device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let status = if !target_device_id.is_empty() {
                    let handle = self.plugin_host.ringfind.impl_handle();
                    let st = handle.set_remote_ringing(true);
                    self.send_xiaomi_ringfind(target_device_id, true);
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(30));
                        handle.stop_for_timeout();
                    });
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
            "notify_trans.subscribed" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                service_api_success(serde_json::json!({
                    "device_id": device_id,
                    "apps": self.plugin_host.notify_trans.subscribed_apps(device_id),
                    "encrypted": self.plugin_host.notify_trans.has_encryption_key(device_id),
                }))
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
                match self.plugin_host.messenger.send_message(category, content.as_bytes()) {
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
                self.plugin_host.handoff.report_result(session_id, task_id, code, msg);
                let (delivered, _) = self.plugin_host.flush_outbound();
                service_api_success(serde_json::json!({
                    "queued": true,
                    "delivered": delivered > 0,
                }))
            }
            "kv.put" => {
                let service_id = request.params.get("service_id").and_then(serde_json::Value::as_str).unwrap_or("kv");
                let device = request.params.get("device_id").and_then(serde_json::Value::as_str).unwrap_or("");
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
                let store = store.lock().unwrap();
                // Local writes are keyed by the local device id; remote
                // entries use the peer id. Fall back to the local scope when
                // the requested scope has no row.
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
                        return service_api_failure("invalid_params", format!("invalid action request: {error}"));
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
            .lock()
            .unwrap()
            .clone()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| fallback.to_owned());
        service_api_failure(code, message)
    }

    pub(crate) fn daemon_history_records(self: &Arc<Self>) -> anyhow::Result<Vec<ClipboardRecord>> {
        if self.history_persistence_enabled() {
            self.history.db.get_history(MAX_HISTORY_ITEMS)
        } else {
            Ok(self.runtime_history_snapshot())
        }
    }

    /// Handles non-UI runtime requests received through the per-user daemon
    /// socket. Service lifecycle and Xiaomi send commands retain their existing
    /// versioned contract; local history and account operations are exposed as
    /// small typed JSON results to the short-lived Flutter client.
    pub(crate) fn dispatch_daemon_request(self: &Arc<Self>, input: &str) -> ServiceApiResponse {
        let request = match serde_json::from_str::<ServiceApiRequest>(input) {
            Ok(request) => request,
            Err(_) => return service_api_failure("invalid_request", "Invalid daemon request"),
        };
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
            || matches!(
                request.method.as_str(),
                "clipboard.send_text" | "clipboard.send_file" | "clipboard.send_files" | "runtime.shutdown"
            )
        {
            return self.dispatch_service_api(input);
        }

        match request.method.as_str() {
            "clipboard.sample" => match self.capture_local_clipboard_event() {
                Ok(content) => service_api_success(serde_json::json!({"content": content})),
                Err(error) => {
                    self.set_last_error(format!("Capture local clipboard failed: {error}"));
                    self.daemon_failure(
                        "clipboard_read_failed",
                        "Unable to read the local clipboard",
                    )
                }
            },
            "clipboard.events.cursor" => service_api_success(serde_json::json!({
                "cursor": self.history.next_event_sequence.load(Ordering::Acquire),
            })),
            "clipboard.events" => {
                if let Some(after) = request
                    .params
                    .get("after")
                    .and_then(serde_json::Value::as_u64)
                {
                    let limit = request
                        .params
                        .get("limit")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok())
                        .unwrap_or(64);
                    let events = self.history.pending_events.lock().unwrap();
                    let (events, next_cursor, gap) = pending_event_batch(&events, after, limit);
                    service_api_success(serde_json::json!({
                        "events": events,
                        "next_cursor": next_cursor,
                        "gap": gap,
                    }))
                } else {
                    // Compatibility for pre-cursor clients during an in-place
                    // daemon upgrade. New clients never destructively drain.
                    let events = self
                        .history
                        .pending_events
                        .lock()
                        .unwrap()
                        .drain(..)
                        .map(|event| event.record)
                        .collect::<Vec<_>>();
                    service_api_success(serde_json::json!(events))
                }
            }
            "clipboard.history" => match self.daemon_history_records() {
                Ok(history) => service_api_success(serde_json::json!(history)),
                Err(error) => {
                    self.set_last_error(format!("Read clipboard history failed: {error}"));
                    self.daemon_failure("history_read_failed", "Unable to read clipboard history")
                }
            },
            "clipboard.write_text" => {
                let Some(text) = request
                    .params
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure("invalid_params", "Clipboard text is required");
                };
                match self
                    .clipboard
                    .monitor
                    .lock()
                    .unwrap()
                    .write_and_suppress(text, Duration::from_secs(3))
                {
                    Ok(()) => service_api_success(serde_json::json!({"accepted": true})),
                    Err(error) => {
                        self.set_last_error(format!("Write clipboard text failed: {error}"));
                        self.daemon_failure(
                            "clipboard_write_failed",
                            "Unable to write the local clipboard",
                        )
                    }
                }
            }
            "clipboard.write_image" => {
                let Some(path) = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard image path is required",
                    );
                };
                match self.write_clipboard_image_path(Path::new(path)) {
                    Ok(()) => {
                        let mime = super::sync::inferred_clipboard_file_mime(Path::new(path));
                        let _ = self.send_xiaomi_file(path, Some(mime));
                        service_api_success(serde_json::json!({"accepted": true}))
                    }
                    Err(error) => {
                        self.set_last_error(format!("Write clipboard image failed: {error}"));
                        self.daemon_failure(
                            "clipboard_write_failed",
                            "Unable to write the local clipboard",
                        )
                    }
                }
            }
            "clipboard.record_file" => {
                let Some(path) = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard file path is required",
                    );
                };
                let record = match local_clipboard_file_record(Path::new(path)) {
                    Ok(record) => record,
                    Err(error) => {
                        self.set_last_error(format!("Record local clipboard file failed: {error}"));
                        return self
                            .daemon_failure("invalid_file", "Unable to read clipboard file");
                    }
                };
                if let Ok(events) = self.history.pending_events.lock() {
                    if let Some(last) = events.back() {
                        if last.record.content == record.content
                            && last.record.mime_type == record.mime_type
                            && record.created_at_ms.saturating_sub(last.record.created_at_ms) < 2_000
                        {
                            return service_api_success(serde_json::json!({"record": last.record}));
                        }
                    }
                }
                self.clipboard
                    .clipboard_polling_suspended
                    .store(true, Ordering::Release);
                match self.enqueue_record(record) {
                    Ok(record) => {
                        self.forward_local_clipboard_record(&record);
                        service_api_success(serde_json::json!({"record": record}))
                    }
                    Err(error) => {
                        self.set_last_error(format!("Store local clipboard file failed: {error}"));
                        self.daemon_failure(
                            "history_write_failed",
                            "Unable to record clipboard file",
                        )
                    }
                }
            }
            "clipboard.record_files" => {
                let Some(paths) = request
                    .params
                    .get("paths")
                    .and_then(serde_json::Value::as_array)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is required",
                    );
                };
                if paths.is_empty() {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is empty",
                    );
                }
                let mut records = Vec::with_capacity(paths.len());
                let mut canonical_paths: Vec<String> = Vec::with_capacity(paths.len());
                for value in paths {
                    let Some(raw) = value.as_str() else {
                        continue;
                    };
                    let record = match local_clipboard_file_record(Path::new(raw)) {
                        Ok(record) => record,
                        Err(error) => {
                            self.set_last_error(format!("Record local clipboard file failed: {error}"));
                            return self.daemon_failure(
                                "invalid_file",
                                "Unable to read clipboard file",
                            );
                        }
                    };
                    canonical_paths.push(record.content.clone());
                    records.push(record);
                }
                if records.is_empty() {
                    return self.daemon_failure("invalid_file", "No readable clipboard files");
                }
                self.clipboard
                    .clipboard_polling_suspended
                    .store(true, Ordering::Release);
                let mut stored = Vec::with_capacity(records.len());
                for record in &records {
                    match self.enqueue_record(record.clone()) {
                        Ok(stored_record) => stored.push(stored_record),
                        Err(error) => {
                            self.set_last_error(format!("Store local clipboard file failed: {error}"));
                            return self.daemon_failure(
                                "history_write_failed",
                                "Unable to record clipboard file",
                            );
                        }
                    }
                }
                let send_result = if canonical_paths.len() == 1 {
                    self.send_xiaomi_file(&canonical_paths[0], None)
                } else {
                    self.send_xiaomi_files(&canonical_paths)
                };
                // Recording a local clipboard event must still succeed when a
                // peer is disconnected; retain a bounded diagnostic only.
                if send_result.is_err() {
                    if let Some(error) = self.last_error.lock().unwrap().as_ref() {
                        tracing::warn!(%error, "Multi-file clipboard forward deferred");
                    }
                }
                service_api_success(serde_json::json!({"records": stored}))
            }
"clipboard.set_polling_suspended" => {
                let Some(suspended) = request
                    .params
                    .get("suspended")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard polling state is required",
                    );
                };
                self.clipboard
                    .clipboard_polling_suspended
                    .store(suspended, Ordering::Release);
                service_api_success(serde_json::json!({"suspended": suspended}))
            }
            "clipboard.delete" => {
                let Some(id) = request.params.get("id").and_then(serde_json::Value::as_i64) else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard record id is required",
                    );
                };
                if self.delete_record(id) == 0 {
                    service_api_success(serde_json::json!({"deleted": true}))
                } else {
                    self.daemon_failure(
                        "history_write_failed",
                        "Unable to delete clipboard history",
                    )
                }
            }
            "clipboard.toggle_favorite" => {
                let Some(id) = request.params.get("id").and_then(serde_json::Value::as_i64) else {
                    return service_api_failure(
                        "invalid_params",
                        "Clipboard record id is required",
                    );
                };
                match self.toggle_favorite(id) {
                    0 => service_api_success(serde_json::json!({"favorite": false})),
                    1 => service_api_success(serde_json::json!({"favorite": true})),
                    _ => self.daemon_failure(
                        "history_write_failed",
                        "Unable to update clipboard history",
                    ),
                }
            }
            "clipboard.clear_history" => match self.clear_history() {
                count if count >= 0 => service_api_success(serde_json::json!({"deleted": count})),
                _ => {
                    self.daemon_failure("history_write_failed", "Unable to clear clipboard history")
                }
            },
            "clipboard.history_persistence.get" => service_api_success(
                serde_json::json!({"enabled": self.history_persistence_enabled()}),
            ),
            "clipboard.history_persistence.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "History persistence state is required",
                    );
                };
                if self.set_history_persistence(i32::from(enabled)) == 0 {
                    service_api_success(serde_json::json!({"enabled": enabled}))
                } else {
                    self.daemon_failure(
                        "settings_write_failed",
                        "Unable to save clipboard history setting",
                    )
                }
            }
            "clipboard.history_ttl.get" => service_api_success(serde_json::json!({
                "seconds": self.get_history_ttl_seconds(),
            })),
            "clipboard.history_ttl.set" => {
                let Some(seconds) = request
                    .params
                    .get("seconds")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|value| i32::try_from(value).ok())
                else {
                    return service_api_failure(
                        "invalid_params",
                        "History retention period is required",
                    );
                };
                if self.set_history_ttl_seconds(seconds) == 0 {
                    service_api_success(serde_json::json!({"seconds": seconds}))
                } else {
                    self.daemon_failure(
                        "settings_write_failed",
                        "Unable to save clipboard retention period",
                    )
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
                    return service_api_failure(
                        "invalid_params",
                        "Notification enabled state is required",
                    );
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
            "config.tray_flash.get" => service_api_success(serde_json::json!({
                "enabled": self.tray_flash_enabled(),
            })),
            "config.tray_flash.set" => {
                let Some(enabled) = request
                    .params
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Tray flash enabled state is required",
                    );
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
            "clipboard.cleanup_ephemeral" => {
                if self.cleanup_ephemeral_history() == 0 {
                    service_api_success(serde_json::json!({"accepted": true}))
                } else {
                    self.daemon_failure(
                        "cleanup_failed",
                        "Unable to clear temporary clipboard history",
                    )
                }
            }
            "runtime.last_error" => service_api_success(serde_json::json!({
                "message": self.last_error.lock().unwrap().clone().unwrap_or_default(),
            })),
            "runtime.info" => service_api_success(serde_json::json!({
                "device_name": self.config.device_name,
                "device_id": self.config.device_id,
                "public_key": self.account.key_manager.public_key_hex(),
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
            "account.load" => match self.load_credential() {
                1 => service_api_success(serde_json::json!({"logged_in": true})),
                0 => service_api_success(serde_json::json!({"logged_in": false})),
                _ => self.daemon_failure("credential_load_failed", "无法读取系统密钥环"),
            },
            "account.logged_in" => service_api_success(serde_json::json!({
                "logged_in": self.is_logged_in() == 1,
            })),
            "account.logout" => {
                if self.logout() == 0 {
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
                    return service_api_failure("invalid_params", "Xiaomi user id is required");
                };
                let Some(service_token) = request
                    .params
                    .get("service_token")
                    .and_then(serde_json::Value::as_str)
                else {
                    return service_api_failure(
                        "invalid_params",
                        "Xiaomi service token is required",
                    );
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
                    .account.credential
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|token| token.user_name.as_deref())
                    .unwrap_or("未登录"),
            })),
            "ui.full_snapshot" => {
                let mut snap = self.service_api_snapshot();
                let history = self.daemon_history_records().unwrap_or_default();
                let transfers = self.file_transfer.list_transfers();
                let notifications = self.plugin_host.notify_trans.list_history();
                let profiles: Vec<serde_json::Value> = self
                    .plugin_host
                    .deviceprofile
                    .remote_devices()
                    .into_iter()
                    .map(|info| {
                        serde_json::json!({
                            "device_id": info.dev_id,
                            "battery": info.battery,
                            "charging_state": info.charging_state,
                            "charging": info.is_charging(),
                            "update_time": info.update_time,
                        })
                    })
                    .collect();
                let user_name = self
                    .account
                    .credential
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|token| token.user_name.clone())
                    .unwrap_or_else(|| "未登录".to_string());
                if let Some(obj) = snap.as_object_mut() {
                    obj.insert(
                        "local_device_name".to_string(),
                        serde_json::json!(self.config.device_name),
                    );
                    obj.insert(
                        "local_device_id".to_string(),
                        serde_json::json!(self.config.device_id),
                    );
                    obj.insert("history".to_string(), serde_json::json!(history));
                    obj.insert("transfers".to_string(), serde_json::json!(transfers));
                    obj.insert("notifications".to_string(), serde_json::json!(notifications));
                    obj.insert("device_profiles".to_string(), serde_json::json!(profiles));
                    obj.insert(
                        "ringfind_active".to_string(),
                        serde_json::json!(self.plugin_host.ringfind.impl_handle().is_ringing()),
                    );
                    obj.insert(
                        "history_persistence_enabled".to_string(),
                        serde_json::json!(self.history_persistence_enabled()),
                    );
                    obj.insert(
                        "history_ttl_seconds".to_string(),
                        serde_json::json!(self.history.history_ttl_seconds.load(Ordering::Acquire)),
                    );
                    obj.insert(
                        "notifications_enabled".to_string(),
                        serde_json::json!(self.notifications_enabled()),
                    );
                    obj.insert(
                        "tray_flash_enabled".to_string(),
                        serde_json::json!(self.tray_flash_enabled.load(Ordering::Acquire)),
                    );
                    obj.insert("account_user_name".to_string(), serde_json::json!(user_name));
                }
                service_api_success(snap)
            }
            _ => service_api_failure("unsupported_method", "Unsupported daemon API method"),
        }
    }
}
