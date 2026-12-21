//! 镜像投屏（Mirror）、键鼠协同（Synergy）与通知流转（NotifyTrans）控制平面 API。

use crate::runtime::Runtime;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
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
                        .unwrap_or("").to_owned(),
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
                self.present_phone_notification(peer_id, &msg);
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
                let deleted = self.plugin_host.notify_trans.delete_history_item(id);
                service_api_success(serde_json::json!({ "deleted": deleted }))
            }
            "notify_trans.clear" => {
                self.plugin_host.notify_trans.clear_history();
                service_api_success(serde_json::json!({ "cleared": true }))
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
                    "active_devices": session.active_devices(),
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
                match self
                    .plugin_host
                    .cast
                    .start_cast_for_peer(peer_id, device_key)
                {
                    Ok(()) => service_api_success(serde_json::json!({
                        "state": "streaming",
                        "protocol": self.plugin_host.cast.protocol().map(|p| p.as_str()),
                        "active_devices": self.plugin_host.cast.active_devices(),
                    })),
                    Err(crate::services::mirror::session::CastError::NoSink) => service_api_failure(
                        "cast_unavailable",
                        "No cast receiver backend is configured",
                    ),
                    Err(error) => service_api_failure("cast_failed", error.to_string()),
                }
            }
            "mirror.open_screen" => {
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
                let _session_id = request
                    .params
                    .get("session_id")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1);
                let target_device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let peer_ip = request
                    .params
                    .get("ip")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !target_device_id.is_empty() && !peer_ip.is_empty() {
                    self.plugin_host
                        .mirror_cast
                        .set_peer_ip(target_device_id, peer_ip.clone());
                }
                let reset_key = if !target_device_id.is_empty() {
                    target_device_id
                } else {
                    peer_ip.as_str()
                };
                if !reset_key.is_empty()
                    && (self.plugin_host.cast.is_device_active(reset_key)
                        || self
                            .plugin_host
                            .mirror_cast
                            .is_subroute_opening(reset_key, std::time::Duration::from_secs(10)))
                {
                    return Some(service_api_success(serde_json::json!({
                        "kcp_routed": true,
                        "already_opening": true,
                    })));
                }
                if !reset_key.is_empty() {
                    let _ = self.plugin_host.mirror_cast.drain_outbound_for(reset_key);
                    self.plugin_host.cast.prepare_for_device(reset_key);
                    self.plugin_host.mirror_cast.clear_session_for(reset_key);
                } else {
                    let _ = self.plugin_host.mirror_cast.drain_outbound();
                    self.plugin_host.cast.prepare_for_new_session();
                }
                let kcp_routed = self.send_xiaomi_mirror_cast(target_device_id);
                if !peer_ip.is_empty() {
                    let cast_clone = Arc::clone(&self.plugin_host.cast);
                    let target_id_owned = target_device_id.trim().to_string();
                    let peer_ip_owned = peer_ip.clone();
                    std::thread::Builder::new()
                        .name("xiaomi-mirror-direct-probe".into())
                        .spawn(move || {
                            // 预留 2.4s 等待 KCP `ON_CREATE` 与 `mirrorCallKey` 优先到达，超时后再探测直连 RTSP 7236
                            std::thread::sleep(std::time::Duration::from_millis(1200));
                            for _ in 0..12 {
                                std::thread::sleep(std::time::Duration::from_millis(1200));
                                let check_key = if !target_id_owned.is_empty() {
                                    target_id_owned.as_str()
                                } else {
                                    peer_ip_owned.as_str()
                                };
                                if cast_clone.is_stop_requested_for(check_key)
                                    || cast_clone.is_device_active(check_key)
                                    || cast_clone.is_device_active(&peer_ip_owned)
                                {
                                    break;
                                }
                                let pid_opt = (!target_id_owned.is_empty())
                                    .then_some(target_id_owned.as_str());
                                if cast_clone
                                    .start_cast_for_peer(pid_opt, &peer_ip_owned)
                                    .is_ok()
                                {
                                    break;
                                }
                            }
                        })
                        .ok();
                }
                service_api_success(serde_json::json!({
                    "kcp_routed": kcp_routed,
                }))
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
                let msg = crate::services::mirror::protocol::MirrorCastMessage::Command(
                    crate::services::mirror::protocol::ProtoCommand {
                        screen_id,
                        down,
                        command_type,
                    },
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
                let resolved_target = self.plugin_host.mirror_cast.canonical_peer_for_target(target_device);
                let target_device = resolved_target.as_deref().unwrap_or(target_device);
                let restore_sound =
                    crate::services::mirror::protocol::MirrorCastMessage::SimpleEvent(
                        crate::services::mirror::protocol::ProtoSimpleEvent::pad_sound_routing(
                            0, false,
                        ),
                    );
                let destroy = crate::services::mirror::protocol::MirrorCastMessage::ScreenAction(
                    crate::services::mirror::protocol::ProtoScreenAction::destroy_screen(0),
                );
                if !target_device.is_empty() {
                    self.plugin_host
                        .mirror_cast
                        .queue_message_for(target_device, &restore_sound);
                    self.plugin_host
                        .mirror_cast
                        .queue_message_for(target_device, &destroy);
                    let _ = self.plugin_host.flush_outbound_for(target_device);
                    self.plugin_host.cast.stop_device(target_device);
                    if !peer_ip.is_empty() && peer_ip != target_device {
                        self.plugin_host.cast.stop_device(peer_ip);
                    }
                    self.plugin_host.mirror_cast.clear_session_for(target_device);
                } else {
                    self.plugin_host.mirror_cast.queue_message(&restore_sound);
                    self.plugin_host.mirror_cast.queue_message(&destroy);
                    let _ = self.plugin_host.flush_outbound();
                    self.plugin_host.cast.stop();
                    self.plugin_host.mirror_cast.clear_sessions();
                }
                let state_str = if self.plugin_host.cast.is_active() {
                    "streaming"
                } else {
                    "terminated"
                };
                service_api_success(serde_json::json!({
                    "state": state_str,
                    "active_devices": self.plugin_host.cast.active_devices(),
                }))
            }
            "mirror.request_idr" => {
                let target_device = request
                    .params
                    .get("device_id")
                    .or_else(|| request.params.get("ip"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if let Some(sink) = self.plugin_host.cast.miplay_sink() {
                    sink.request_idr_for(target_device);
                    service_api_success(serde_json::json!({ "accepted": true }))
                } else {
                    service_api_failure("cast_unavailable", "No MiPlay cast sink is configured")
                }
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
                let current = self
                    .plugin_host
                    .cast
                    .miplay_sink()
                    .map(|sink| sink.is_audio_enabled_for(target_device))
                    .unwrap_or_else(|| {
                        self.plugin_host
                            .mirror_cast
                            .is_audio_to_sink_for(target_device)
                    });
                let next = if request
                    .params
                    .get("toggle")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    !current
                } else {
                    request
                        .params
                        .get("audio_to_pc")
                        .or_else(|| request.params.get("enabled"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(!current)
                };
                self.plugin_host
                    .mirror_cast
                    .set_audio_to_sink_for(target_device, next);
                if let Some(sink) = self.plugin_host.cast.miplay_sink() {
                    sink.set_audio_enabled_for(target_device, next);
                    if !peer_ip.is_empty() && peer_ip != target_device {
                        sink.set_audio_enabled_for(peer_ip, next);
                    }
                }
                let delivered = if target_device.is_empty() {
                    self.plugin_host.flush_outbound().0
                } else {
                    self.plugin_host.flush_outbound_for(target_device)
                };
                service_api_success(serde_json::json!({
                    "audio_to_pc": next,
                    "delivered": delivered,
                }))
            }
            "mirror.query_recent_apps" => {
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
                let peer_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                self.plugin_host
                    .mirror_cast
                    .queue_query_recent_apps_for(peer_id);
                let delivered = if peer_id.is_empty() {
                    self.plugin_host.flush_outbound().0
                } else {
                    self.plugin_host.flush_outbound_for(peer_id)
                };
                let cached = self.plugin_host.mirror_cast.recent_apps(peer_id);
                service_api_success(serde_json::json!({
                    "queued": true,
                    "delivered": delivered,
                    "apps": cached,
                }))
            }
            "mirror.open_recent_app" => {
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
                self.plugin_host.mirror_cast.queue_open_recent_app_for(
                    target_device,
                    session_id,
                    package_name,
                );
                let delivered = if target_device.is_empty() {
                    self.plugin_host.flush_outbound().0
                } else {
                    self.plugin_host.flush_outbound_for(target_device)
                };
                service_api_success(serde_json::json!({
                    "accepted": true,
                    "delivered": delivered,
                }))
            }
            "hotspot.start" => {
                if !self.cross_device_flow_enabled() {
                    return Some(service_api_failure(
                        "cross_device_flow_disabled",
                        "跨设备流转总开关已关闭，请先在「设置 → 设备互联」中开启",
                    ));
                }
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
                self.plugin_host
                    .hotspot
                    .queue_start_hotspot(device_id, auto_type, frequency_band);
                let delivered = self.plugin_host.flush_outbound_for(device_id);
                service_api_success(serde_json::json!({
                    "accepted": true,
                    "delivered": delivered,
                }))
            }
            "hotspot.stop" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("default");
                self.plugin_host.hotspot.queue_close_hotspot(device_id);
                let delivered = self.plugin_host.flush_outbound_for(device_id);
                service_api_success(serde_json::json!({
                    "accepted": true,
                    "delivered": delivered,
                }))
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
                let mut eligible = self.automatic_discovered_devices();
                // 远程文件控制与数据通道均使用 SDK 认证身份分桶，而不是发现别名。
                for device in &mut eligible {
                    if let Some(id) = self.resolve_sdk_peer(&device.device_id) {
                        device.device_id = id.to_string();
                    }
                }
                let mut unique = std::collections::HashSet::new();
                eligible.retain(|device| unique.insert(device.device_id.clone()));
                let visible_id = |id: &str| eligible.iter().any(|d| crate::continuity::discovery::endpoint_cache::same_device_id(&d.device_id, id));
                for d in &eligible {
                    let ip = d.ip_addresses.first().map(String::as_str).unwrap_or("");
                    self.plugin_host
                        .remote_file
                        .register_peer(&d.device_id, &d.device_name, ip);
                }
                let mut devices = self.plugin_host.remote_file.device_states();
                devices.retain(|state| visible_id(&state.device_id));
                let lan_target = eligible.iter().find(|d| !d.ip_addresses.is_empty() && devices.iter().any(|state| crate::continuity::discovery::endpoint_cache::same_device_id(&d.device_id, &state.device_id) && state.storage_info.is_empty()));
                let selected = lan_target.or_else(|| {
                    devices.iter().all(|state| state.storage_info.is_empty()).then(|| crate::runtime::sync::default_automatic_device(&eligible)).flatten()
                });
                if let Some(target) = selected {
                    self.plugin_host.remote_file.auto_connect_if_needed(&target.device_id);
                    devices = self.plugin_host.remote_file.device_states();
                    devices.retain(|state| visible_id(&state.device_id));
                }
                service_api_success(serde_json::json!({ "devices": devices }))
            }
            "remote_file.connect" => {
                if !self.cross_device_flow_enabled() {
                    return Some(service_api_failure(
                        "cross_device_flow_disabled",
                        "跨设备流转总开关已关闭，请先在「设置 → 设备互联」中开启",
                    ));
                }
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let visible = self.current_visible_discovered_devices();
                let target = if device_id.trim().is_empty() || device_id == "default" {
                    crate::runtime::sync::default_automatic_device(&visible)
                } else {
                    match crate::runtime::sync::resolve_visible_device(&visible, device_id) {
                        Ok(device) => device,
                        Err(error) => return Some(service_api_failure("ambiguous_device", &error.to_string())),
                    }
                };
                let Some(target) = target else { return Some(service_api_failure("no_eligible_device", "没有可连接的当前账号设备")); };
                let device_id = self.resolve_sdk_peer(&target.device_id).map(|id| id.to_string()).unwrap_or_else(|| target.device_id.clone());
                self.plugin_host.remote_file.register_peer(&device_id, &target.device_name, target.ip_addresses.first().map(String::as_str).unwrap_or(""));
                let message = self
                    .plugin_host
                    .remote_file
                    .connect_and_authorize(&device_id)
                    .unwrap_or_else(|e| e.to_string());
                let devices = self.plugin_host.remote_file.device_states();
                service_api_success(serde_json::json!({
                    "accepted": true,
                    "command_dispatched": true,
                    "message": message,
                    "devices": devices,
                }))
            }
            "remote_file.list" => {
                let visible = self.current_visible_discovered_devices();
                let raw_dev_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let target = if raw_dev_id.trim().is_empty() || raw_dev_id == "default" {
                    crate::runtime::sync::default_automatic_device(&visible)
                } else {
                    match crate::runtime::sync::resolve_visible_device(&visible, raw_dev_id) {
                        Ok(device) => device,
                        Err(error) => return Some(service_api_failure("ambiguous_device", &error.to_string())),
                    }
                };
                let Some(target) = target else { return Some(service_api_failure("no_eligible_device", "没有可读取的当前账号设备")); };
                let device_id = self.resolve_sdk_peer(&target.device_id).map(|id| id.to_string()).unwrap_or_else(|| target.device_id.clone());
                self.plugin_host.remote_file.register_peer(&device_id, &target.device_name, target.ip_addresses.first().map(String::as_str).unwrap_or(""));
                let path = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("/sdcard");
                if target.supports_automatic_session() && self
                    .plugin_host
                    .remote_file
                    .device_states()
                    .iter()
                    .find(|s| crate::continuity::discovery::endpoint_cache::same_device_id(&s.device_id, &device_id))
                    .is_none_or(|s| s.storage_info.is_empty())
                {
                    self.plugin_host.remote_file.auto_connect_if_needed(&device_id);
                }
                match self.plugin_host.remote_file.list_directory(&device_id, path) {
                    Ok(entries) => service_api_success(serde_json::json!({
                        "path": crate::services::remote_file::RemoteFileService::normalize_remote_path(path),
                        "entries": entries,
                    })),
                    Err(err) => service_api_failure("remote_file_list_failed", &err.to_string()),
                }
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
                let cat = crate::services::remote_file::RemoteFileCategory::from_type_code(cat_code);
                let entries = self.plugin_host.remote_file.list_by_category(device_id, cat);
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
                let entries = self.plugin_host.remote_file.search_files(device_id, query);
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
                match self.plugin_host.remote_file.create_directory(device_id, path) {
                    Ok(()) => service_api_success(serde_json::json!({ "ok": true })),
                    Err(err) => service_api_failure("remote_file_mkdir_failed", &err.to_string()),
                }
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
                match self.plugin_host.remote_file.delete_entry(device_id, path, is_dir) {
                    Ok(()) => service_api_success(serde_json::json!({ "ok": true })),
                    Err(err) => service_api_failure("remote_file_delete_failed", &err.to_string()),
                }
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
                match self
                    .plugin_host
                    .remote_file
                    .rename_or_move_entry(device_id, src_path, dst_path)
                {
                    Ok(()) => service_api_success(serde_json::json!({ "ok": true })),
                    Err(err) => service_api_failure("remote_file_rename_failed", &err.to_string()),
                }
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
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| self.file_transfer.download_dir());
                match self
                    .plugin_host
                    .remote_file
                    .download_file(device_id, remote_path, &dest_dir)
                {
                    Ok(saved) => service_api_success(serde_json::json!({
                        "ok": true,
                        "local_path": saved.to_string_lossy(),
                    })),
                    Err(err) => service_api_failure("remote_file_download_failed", &err.to_string()),
                }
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
                match self.plugin_host.remote_file.upload_file(
                    device_id,
                    std::path::Path::new(local_path),
                    remote_dir,
                ) {
                    Ok(remote_path) => service_api_success(serde_json::json!({
                        "ok": true,
                        "remote_path": remote_path,
                    })),
                    Err(err) => service_api_failure("remote_file_upload_failed", &err.to_string()),
                }
            }
            "remote_file.mount_open" => {
                let device_id = request
                    .params
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                match self
                    .plugin_host
                    .remote_file
                    .mount_and_open_in_system_file_manager(device_id)
                {
                    Ok(mount_target) => service_api_success(serde_json::json!({
                        "ok": true,
                        "mount_target": mount_target,
                    })),
                    Err(err) => service_api_failure("remote_file_mount_failed", &err.to_string()),
                }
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
                match std::fs::read(local_path).and_then(|bytes| {
                    self.plugin_host
                        .remote_file
                        .writeback_mirror_resource(remote_url, &bytes)
                        .map_err(std::io::Error::other)
                }) {
                    Ok(()) => service_api_success(serde_json::json!({ "ok": true })),
                    Err(err) => service_api_failure("remote_file_writeback_failed", &err.to_string()),
                }
            }
            _ => return None,
        };
        Some(response)
    }
}
