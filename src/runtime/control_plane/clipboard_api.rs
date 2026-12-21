//! 剪贴板控制平面 API（远端发送与本地历史/监听管理）。

use crate::host::storage::ClipboardRecord;
use crate::runtime::clipboard::local_clipboard_file_record;
use crate::runtime::clipboard_source::history_with_device_names;
use crate::runtime::history::pending_event_batch;
use crate::runtime::Runtime;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

impl Runtime {
    pub(crate) fn daemon_history_records(self: &Arc<Self>) -> anyhow::Result<Vec<ClipboardRecord>> {
        if self.history_persistence_enabled() {
            self.history.db.get_history(self.max_history())
        } else {
            Ok(self.runtime_history_snapshot())
        }
    }

    pub(super) fn handle_service_clipboard_method(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> Option<ServiceApiResponse> {
        let response = match request.method.as_str() {
            "clipboard.send_text" => {
                let Some(text) = request
                    .params
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard text is required",
                    ));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard file path is required",
                    ));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is required",
                    ));
                };
                let paths: Vec<String> = paths
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect();
                if paths.is_empty() {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is empty",
                    ));
                }
                if paths.len() == 1 {
                    match self.send_xiaomi_file(&paths[0], None) {
                        Ok(()) => service_api_success(serde_json::json!({"accepted": true})),
                        Err(code) => service_api_failure(
                            if code == -2 {
                                "not_connected"
                            } else {
                                "send_failed"
                            },
                            "Clipboard file send failed",
                        ),
                    }
                } else {
                    match self.send_xiaomi_files(&paths) {
                        Ok(()) => service_api_success(serde_json::json!({"accepted": true})),
                        Err(code) => {
                            let message = self
                                .last_error
                                .lock()
                                .unwrap()
                                .clone()
                                .unwrap_or_else(|| {
                                    "Clipboard files send failed".to_owned()
                                });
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
            _ => return None,
        };
        Some(response)
    }

    pub(super) fn handle_daemon_clipboard_method(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> Option<ServiceApiResponse> {
        let response = match request.method.as_str() {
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
                    // 兼容升级前未携带游标的旧调用方；新调用方始终按游标增量读取而不做破坏性排空。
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
            "clipboard.history" => match history_with_device_names(self) {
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard text is required",
                    ));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard image path is required",
                    ));
                };
                match self.write_clipboard_image_path(Path::new(path)) {
                    Ok(()) => {
                        let mime = crate::runtime::sync::inferred_clipboard_file_mime(Path::new(path));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard file path is required",
                    ));
                };
                let record = match local_clipboard_file_record(Path::new(path)) {
                    Ok(record) => record,
                    Err(error) => {
                        self.set_last_error(format!("Record local clipboard file failed: {error}"));
                        return Some(
                            self.daemon_failure("invalid_file", "Unable to read clipboard file"),
                        );
                    }
                };
                if let Err(error) = self.write_clipboard_files(&[record.content.clone().into()]) {
                    self.set_last_error(format!("写入文件剪贴板失败：{error}"));
                    return Some(self.daemon_failure("clipboard_write_failed", "无法写入文件剪贴板"));
                }
                if let Ok(events) = self.history.pending_events.lock() {
                    if let Some(last) = events.back() {
                        if last.record.content == record.content
                            && last.record.mime_type == record.mime_type
                            && record.created_at_ms.saturating_sub(last.record.created_at_ms) < 2_000
                        {
                            return Some(service_api_success(
                                serde_json::json!({"record": last.record}),
                            ));
                        }
                    }
                }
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is required",
                    ));
                };
                if paths.is_empty() {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard file paths array is empty",
                    ));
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
                            self.set_last_error(format!(
                                "Record local clipboard file failed: {error}"
                            ));
                            return Some(self.daemon_failure(
                                "invalid_file",
                                "Unable to read clipboard file",
                            ));
                        }
                    };
                    canonical_paths.push(record.content.clone());
                    records.push(record);
                }
                if records.is_empty() {
                    return Some(
                        self.daemon_failure("invalid_file", "No readable clipboard files"),
                    );
                }
                let file_paths: Vec<_> = canonical_paths.iter().map(std::path::PathBuf::from).collect();
                if let Err(error) = self.write_clipboard_files(&file_paths) {
                    self.set_last_error(format!("写入文件剪贴板失败：{error}"));
                    return Some(self.daemon_failure("clipboard_write_failed", "无法写入文件剪贴板"));
                }
                let mut stored = Vec::with_capacity(records.len());
                for record in &records {
                    match self.enqueue_record(record.clone()) {
                        Ok(stored_record) => stored.push(stored_record),
                        Err(error) => {
                            self.set_last_error(format!(
                                "Store local clipboard file failed: {error}"
                            ));
                            return Some(self.daemon_failure(
                                "history_write_failed",
                                "Unable to record clipboard file",
                            ));
                        }
                    }
                }
                let send_result = if canonical_paths.len() == 1 {
                    self.send_xiaomi_file(&canonical_paths[0], None)
                } else {
                    self.send_xiaomi_files(&canonical_paths)
                };
                // 即使对端当前断开连接，本机剪贴板事件仍须落库记录，此处仅保留有界诊断信息。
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard polling state is required",
                    ));
                };
                self.clipboard
                    .clipboard_polling_suspended
                    .store(suspended, Ordering::Release);
                service_api_success(serde_json::json!({"suspended": suspended}))
            }
            "clipboard.delete" => {
                let Some(id) = request.params.get("id").and_then(serde_json::Value::as_i64) else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard record id is required",
                    ));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "Clipboard record id is required",
                    ));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "History persistence state is required",
                    ));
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
                    return Some(service_api_failure(
                        "invalid_params",
                        "History retention period is required",
                    ));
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
            _ => return None,
        };
        Some(response)
    }
}
