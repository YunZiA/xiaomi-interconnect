//! 隔空互传（MiShare）控制平面 API。

use crate::runtime::Runtime;
use crate::service_api::Request as ServiceApiRequest;
use crate::service_api::Response as ServiceApiResponse;
use crate::service_api::failure as service_api_failure;
use crate::service_api::success as service_api_success;
use std::sync::Arc;

impl Runtime {
    pub(super) fn handle_mishare_method(
        self: &Arc<Self>,
        request: &ServiceApiRequest,
    ) -> Option<ServiceApiResponse> {
        let response = match request.method.as_str() {
            "mishare.status" => {
                let transfers = self.file_transfer.list_transfers();
                service_api_success(serde_json::json!({
                    "enabled": self.cross_device_flow_enabled(),
                    "service": "com.xiaomi.mirror:CrossFileShare",
                    "active_transfers": transfers,
                    "download_dir": self.file_transfer.download_dir(),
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
            "mishare.cancel_transfer" => {
                let Some(transfer_id) = request
                    .params
                    .get("transfer_id")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Missing 'transfer_id' parameter",
                    ));
                };
                self.file_transfer.request_cancel(transfer_id);
                service_api_success(serde_json::json!({
                    "cancelled": true,
                    "transfer_id": transfer_id,
                }))
            }
            "mishare.remove_transfer" => {
                let Some(transfer_id) = request
                    .params
                    .get("transfer_id")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Missing 'transfer_id' parameter",
                    ));
                };
                self.file_transfer.remove_transfer(transfer_id);
                service_api_success(serde_json::json!({
                    "removed": true,
                    "transfer_id": transfer_id,
                }))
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
            "mishare.report_failed" => {
                let transfer_id = request
                    .params
                    .get("transfer_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("inbound");
                let file_name = request
                    .params
                    .get("file_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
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
                let error = request
                    .params
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("传输失败");
                self.file_transfer.report_external_failure(
                    transfer_id,
                    file_name,
                    transferred_bytes,
                    total_bytes,
                    error,
                );
                service_api_success(
                    serde_json::json!({ "failed": true, "transfer_id": transfer_id }),
                )
            }
            "mishare.prepare_send" => {
                let Some(file_path) = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                else {
                    return Some(service_api_failure(
                        "invalid_params",
                        "Missing 'path' parameter",
                    ));
                };
                let path = std::path::Path::new(file_path);
                if !path.exists() {
                    return Some(service_api_failure(
                        "file_not_found",
                        "Specified file does not exist",
                    ));
                }
                let transfer_id = uuid::Uuid::new_v4().to_string();
                match crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(
                    path,
                    &transfer_id,
                ) {
                    Ok(meta) => service_api_success(serde_json::json!({
                        "transfer_id": meta.transfer_id,
                        "file_name": meta.file_name,
                        "file_size": meta.file_size,
                        "mime_type": meta.mime_type,
                        "sha256_hash": meta.sha256_hash,
                        "total_chunks": meta.total_chunks,
                        "chunk_size": meta.chunk_size,
                    })),
                    Err(err) => service_api_failure(
                        "meta_failed",
                        format!("Failed to read file metadata: {err}"),
                    ),
                }
            }
            "mishare.send" => {
                let mut all_paths: Vec<String> = Vec::new();
                if let Some(arr) = request
                    .params
                    .get("paths")
                    .and_then(serde_json::Value::as_array)
                {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            all_paths.push(s.to_owned());
                        }
                    }
                }
                if let Some(single) = request
                    .params
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                {
                    all_paths.push(single.to_owned());
                }
                let target = request
                    .params
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let paths: Vec<_> = all_paths
                    .into_iter()
                    .map(std::path::PathBuf::from)
                    .collect();
                super::command_response(self.send_mishare_files(&paths, target), |batch| {
                    serde_json::json!({
                        "status": "accepted",
                        "transfer_id": batch.transfer_id,
                        "transfer_ids": batch.transfer_ids,
                        "file_name": batch.file_name,
                        "file_size": batch.file_size,
                        "target": batch.target,
                        "transport": "initiating",
                        "ble_only_hint": batch.is_ble_only,
                    })
                })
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
                        return Some(service_api_failure(
                            "invalid_params",
                            "target must be host:port",
                        ));
                    }
                };
                let dest = std::path::PathBuf::from(
                    request
                        .params
                        .get("dest")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("."),
                );
                let received = crate::host::async_rt::block_on_borrowed(
                    crate::services::file_transfer::PcPushClient::receive_one(addr, &dest),
                )
                .map_err(|error| service_api_failure("push_failed", error.to_string()));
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
                let cancel_pkt =
                    crate::services::file_transfer::protocol::MiShareFileSendProtocol {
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
            _ => return None,
        };
        Some(response)
    }
}
