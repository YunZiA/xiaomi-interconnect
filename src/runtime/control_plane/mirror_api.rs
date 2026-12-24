//! 镜像投屏（Mirror）、键鼠协同（Synergy）与通知流转（NotifyTrans）控制平面 API。

use crate::runtime::Runtime;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use std::sync::Arc;

impl Runtime {
    pub(super) fn handle_mirror_synergy_notify_method(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> Option<ServiceApiResponse> {
        let response = match request.method.as_str() {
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
                    message_number: request
                        .params
                        .get("message_number")
                        .and_then(serde_json::Value::as_i64)
                        .and_then(|n| i32::try_from(n).ok())
                        .unwrap_or(0),
                    notification_id: request
                        .params
                        .get("notification_id")
                        .and_then(serde_json::Value::as_i64)
                        .and_then(|n| i32::try_from(n).ok())
                        .unwrap_or(0),
                    notification_key: request
                        .params
                        .get("notification_key")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    ..Default::default()
                };
                if !self.effective_notification_relay_enabled() {
                    return Some(service_api_success(serde_json::json!({
                        "ok": true, "filtered": true, "reason": "relay_disabled"
                    })));
                }
                if msg.is_media_playback() {
                    return Some(service_api_success(serde_json::json!({
                        "ok": true, "filtered": true, "reason": "media_playback"
                    })));
                }
                let Some(item) = self
                    .plugin_host
                    .notify_trans
                    .accept_notification(peer_id, &msg)
                else {
                    return Some(service_api_success(
                        serde_json::json!({ "ok": true, "duplicate": true }),
                    ));
                };
                self.present_phone_notification(&msg);
                service_api_success(serde_json::json!({ "ok": true, "item": item }))
            }
            "notify_trans.status.report" => {
                let status = request.params.get("status").cloned().unwrap_or_default();
                let Ok(status) =
                    serde_json::from_value::<crate::services::notify_trans::ClientStatus>(status)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Notification relay status is invalid",
                    ));
                };
                self.report_notify_trans_status(status);
                service_api_success(serde_json::json!({ "ok": true }))
            }
            "notify_trans.status" => service_api_success(serde_json::json!({
                "devices": self.plugin_host.notify_trans.client_statuses(),
            })),
            "notify_trans.history" => {
                let list = self.notification_history_with_icons();
                service_api_success(serde_json::json!({ "notifications": list }))
            }
            "notify_trans.delete" => {
                let Some(id) = request.params.get("id").and_then(serde_json::Value::as_i64) else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Notification id is required",
                    ));
                };
                super::command_response(self.delete_notification(id), |deleted| serde_json::json!({ "deleted": deleted }))
            }
            "notify_trans.clear" => {
                super::command_response(self.clear_notifications(), |_| serde_json::json!({ "cleared": true }))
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
            "synergy.status" => {
                // 当前仅实现宿主侧虚拟输入注入；Android 端 Synergy 路径基于 Binder，尚未确认局域网线协议。
                service_api_success(serde_json::json!({
                    "input_device": self.plugin_host.synergy.has_input_device(),
                    "wire_protocol": false,
                }))
            }
            "synergy.send_key" => {
                let Some(keycode) = request
                    .params
                    .get("keycode")
                    .and_then(serde_json::Value::as_u64)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Missing 'keycode' parameter",
                    ));
                };
                let action = request
                    .params
                    .get("action")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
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
                let dx = request
                    .params
                    .get("dx")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0) as i32;
                let dy = request
                    .params
                    .get("dy")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0) as i32;
                let buttons = request
                    .params
                    .get("buttons")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0) as i32;
                let wheel = request
                    .params
                    .get("wheel")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let event = crate::services::synergy::protocol::SynergyPointerEvent::new_relative(
                    dx, dy, buttons,
                );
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
                let stats = session.miplay_sink().map(|s| s.stats());
                let device_streams = session
                    .miplay_sink()
                    .map(|s| s.all_stats())
                    .unwrap_or_default();
                let signaling = self.plugin_host.miplay_signaling.sessions_snapshot();
                let cast_sessions = self.plugin_host.mirror_cast.sessions_snapshot();
                let (state, active_devices, operation_states) = session.status_snapshot();
                service_api_success(serde_json::json!({
                    "sink": session.sink().is_some(),
                    "protocol": session.protocol().map(|protocol| protocol.as_str()),
                    "state": state,
                    "active_device": active_devices.first(),
                    "active_devices": active_devices,
                    "operation_states": operation_states,
                    "miplay_id": self.plugin_host.miplay_signaling.local_miplay_id(),
                    "stream_stats": stats,
                    "device_streams": device_streams,
                    "signaling_sessions": signaling,
                    "mirror_cast_sessions": cast_sessions,
                }))
            }
            "mirror.cast" => {
                if !self.cross_device_flow_enabled() {
                    return Some(service_api_failure(
                        "cross_device_flow_disabled",
                        "跨设备流转总开关已关闭，请先在「设置 → 设备互联」中开启",
                    ));
                }
                if !self.mirror_relay_enabled() {
                    return Some(service_api_failure(
                        "mirror_relay_disabled",
                        "投屏与应用流转开关已关闭，请先在「设置 → 设备互联」中开启",
                    ));
                }
                let Some(device_key) = request
                    .params
                    .get("device_key")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "device_key is required",
                    ));
                };
                let peer_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                if let Err(error) = self.require_target_capability(
                    peer_id.unwrap_or(device_key),
                    |caps| caps.screen_mirror,
                    "该设备不支持镜像投屏",
                ) {
                    return Some(service_api_failure(error.code, error.message));
                }
                match self
                    .plugin_host
                    .cast
                    .start_cast_for_peer(peer_id, device_key)
                {
                    Ok(()) => service_api_success(serde_json::json!({
                        "state": self.plugin_host.cast.current_state_for(peer_id.unwrap_or(device_key)),
                        "protocol": self.plugin_host.cast.protocol().map(|p| p.as_str()),
                        "active_devices": self.plugin_host.cast.active_devices(),
                    })),
                    Err(crate::services::mirror::session::CastError::NoSink) => {
                        service_api_failure(
                            "cast_unavailable",
                            "No cast receiver backend is configured",
                        )
                    }
                    Err(error) => service_api_failure("cast_failed", error.to_string()),
                }
            }
            "mirror.open_screen" => {
                let target_device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let peer_ip = request
                    .params
                    .get("ip")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.open_mirror_screen(target_device_id, peer_ip),
                    |(kcp_routed, already_opening)| {
                        if already_opening {
                            serde_json::json!({ "kcp_routed": kcp_routed, "already_opening": true })
                        } else {
                            serde_json::json!({ "kcp_routed": kcp_routed })
                        }
                    },
                )
            }
            "mirror.inject_touch" => {
                let action = request
                    .params
                    .get("action")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0) as i32;
                let x = request
                    .params
                    .get("x")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let y = request
                    .params
                    .get("y")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let window_w = request
                    .params
                    .get("window_width")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(1080.0) as f32;
                let window_h = request
                    .params
                    .get("window_height")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(2400.0) as f32;
                let phone_w = request
                    .params
                    .get("phone_width")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1080) as u32;
                let phone_h = request
                    .params
                    .get("phone_height")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(2400) as u32;
                let screen_id = request
                    .params
                    .get("screen_id")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                let target_device = request
                    .params
                    .get("device_id")
                    .or_else(|| request.params.get("ip"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let injector = crate::services::mirror::touch_injector::TouchInjector::with_screen(
                    0, screen_id, window_w, window_h, phone_w, phone_h,
                );
                let msg = injector.build_proto_finger(
                    crate::services::mirror::touch_injector::MotionAction::from(action),
                    x,
                    y,
                    0,
                );
                self.plugin_host
                    .mirror_cast
                    .queue_message_for(target_device, &msg);
                let delivered = if target_device.is_empty() {
                    self.plugin_host.flush_outbound().0
                } else {
                    self.plugin_host.flush_outbound_for(target_device)
                };
                service_api_success(serde_json::json!({
                    "queued": true,
                    "delivered": delivered,
                }))
            }
            "mirror.inject_command" => {
                let command_type = request
                    .params
                    .get("command")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0) as i32;
                let down = request
                    .params
                    .get("down")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let screen_id = request
                    .params
                    .get("screen_id")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                let target_device = request
                    .params
                    .get("device_id")
                    .or_else(|| request.params.get("ip"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let delivered =
                    self.inject_mirror_command(target_device, command_type, down, screen_id);
                service_api_success(serde_json::json!({ "queued": true, "delivered": delivered }))
            }
            "mirror.stop" => {
                let target_device = request
                    .params
                    .get("device_id")
                    .or_else(|| request.params.get("device_key"))
                    .or_else(|| request.params.get("ip"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let peer_ip = request
                    .params
                    .get("ip")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let (active, active_devices) = self.stop_mirror_screen(target_device, peer_ip);
                let state_str = if active { "streaming" } else { "terminated" };
                service_api_success(
                    serde_json::json!({ "state": state_str, "active_devices": active_devices }),
                )
            }
            "mirror.request_idr" => {
                let target_device = request
                    .params
                    .get("device_id")
                    .or_else(|| request.params.get("ip"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.request_mirror_idr(target_device),
                    |_| serde_json::json!({ "accepted": true }),
                )
            }
            "mirror.set_audio_routing" => {
                let target_device = request
                    .params
                    .get("device_id")
                    .or_else(|| request.params.get("ip"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let peer_ip = request
                    .params
                    .get("ip")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let toggle = request
                    .params
                    .get("toggle")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let requested = request
                    .params
                    .get("audio_to_pc")
                    .or_else(|| request.params.get("enabled"))
                    .and_then(serde_json::Value::as_bool);
                let (next, delivered) =
                    self.set_mirror_audio_routing(target_device, peer_ip, requested, toggle);
                service_api_success(
                    serde_json::json!({ "audio_to_pc": next, "delivered": delivered }),
                )
            }
            "mirror.query_recent_apps" => {
                let peer_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.query_recent_apps(peer_id),
                    |(delivered, cached)| serde_json::json!({ "queued": true, "delivered": delivered, "apps": cached }),
                )
            }
            "mirror.open_recent_app" => {
                if let Err(error) = self.require_mirror_relay() {
                    return Some(service_api_failure(error.code, error.message));
                }
                let Some(package_name) = request
                    .params
                    .get("app_id")
                    .or_else(|| request.params.get("package_name"))
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "app_id or package_name is required",
                    ));
                };
                let target_device = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let session_id = request
                    .params
                    .get("session_id")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1);
                super::command_response(
                    self.open_recent_app(target_device, session_id, package_name),
                    |delivered| serde_json::json!({ "accepted": true, "delivered": delivered }),
                )
            }
            "hotspot.start" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("default");
                let auto_type = request
                    .params
                    .get("auto_type")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u8;
                let frequency_band = request
                    .params
                    .get("frequency_band")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u8;
                super::command_response(
                    self.start_hotspot(device_id, auto_type, frequency_band),
                    |delivered| serde_json::json!({ "accepted": true, "delivered": delivered }),
                )
            }
            "hotspot.stop" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("default");
                super::command_response(
                    self.stop_hotspot(device_id),
                    |delivered| serde_json::json!({ "accepted": true, "delivered": delivered }),
                )
            }
            "hotspot.connect_wifi" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("default");
                super::command_response(
                    self.connect_hotspot_wifi(device_id),
                    |()| serde_json::json!({ "accepted": true }),
                )
            }
            "hotspot.status" => {
                let devices = self.plugin_host.hotspot.all_device_states();
                service_api_success(serde_json::json!({ "devices": devices }))
            }
            "clipboard.set_screen_locked" => {
                let locked = request
                    .params
                    .get("locked")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let flushed = self.set_screen_locked(locked);
                service_api_success(serde_json::json!({
                    "locked": locked,
                    "flushed_events": flushed,
                }))
            }
            "remote_file.status" => {
                let devices = self.remote_file_status();
                service_api_success(serde_json::json!({ "devices": devices }))
            }
            "remote_file.connect" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.remote_file_connect(device_id),
                    |(message, devices)| serde_json::json!({ "accepted": true, "command_dispatched": true, "message": message, "devices": devices }),
                )
            }
            "remote_file.list" => {
                let raw_dev_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let path = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("/sdcard");
                super::command_response(
                    self.remote_file_list(raw_dev_id, path),
                    |(path, entries)| serde_json::json!({ "path": path, "entries": entries }),
                )
            }
            "remote_file.category" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let cat_code = request
                    .params
                    .get("category")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0) as i32;
                let cat =
                    crate::services::remote_file::RemoteFileCategory::from_type_code(cat_code);
                let entries = self.remote_file_category(device_id, cat);
                service_api_success(serde_json::json!({
                    "category": cat_code,
                    "entries": entries,
                }))
            }
            "remote_file.search" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let query = request
                    .params
                    .get("query")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let entries = self.remote_file_search(device_id, query);
                service_api_success(serde_json::json!({
                    "query": query,
                    "entries": entries,
                }))
            }
            "remote_file.mkdir" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let path = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.remote_file_mkdir(device_id, path),
                    |_| serde_json::json!({ "ok": true }),
                )
            }
            "remote_file.delete" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let path = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let is_dir = request
                    .params
                    .get("is_dir")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                super::command_response(
                    self.remote_file_delete(device_id, path, is_dir),
                    |_| serde_json::json!({ "ok": true }),
                )
            }
            "remote_file.rename" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let src_path = request
                    .params
                    .get("src_path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let dst_path = request
                    .params
                    .get("dst_path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.remote_file_rename(device_id, src_path, dst_path),
                    |_| serde_json::json!({ "ok": true }),
                )
            }
            "remote_file.download" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let remote_path = request
                    .params
                    .get("remote_path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let dest_dir = request
                    .params
                    .get("dest_dir")
                    .and_then(serde_json::Value::as_str)
                    .map(std::path::Path::new);
                super::command_response(
                    self.remote_file_download(device_id, remote_path, dest_dir),
                    |saved| serde_json::json!({ "ok": true, "local_path": saved.to_string_lossy() }),
                )
            }
            "remote_file.upload" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let local_path = request
                    .params
                    .get("local_path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let remote_dir = request
                    .params
                    .get("remote_dir")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("/sdcard/Download");
                super::command_response(
                    self.remote_file_upload(
                        device_id,
                        std::path::Path::new(local_path),
                        remote_dir,
                    ),
                    |remote_path| serde_json::json!({ "ok": true, "remote_path": remote_path }),
                )
            }
            "remote_file.mount_open" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.remote_file_mount_open(device_id),
                    |mount_target| serde_json::json!({ "ok": true, "mount_target": mount_target }),
                )
            }
            "remote_file.writeback" => {
                let remote_url = request
                    .params
                    .get("remote_url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let local_path = request
                    .params
                    .get("local_path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                super::command_response(
                    self.remote_file_writeback(remote_url, std::path::Path::new(local_path)),
                    |_| serde_json::json!({ "ok": true }),
                )
            }
            _ => return None,
        };
        Some(response)
    }
}
