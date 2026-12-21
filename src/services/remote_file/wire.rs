//! DistributedFile JSON-RPC 与 Mirror ContentProvider 报文编解码。

use super::*;

// ============================================================================
// 引擎二协议实现：com.xiaomi.mirror Channel 65538 (/content/** & FuseProxy)
// ============================================================================

/// `T3/m.java` & `T3/c.java` 远程 ContentProvider 请求方法。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum MirrorRemoteResolverRequest {
    #[serde(rename = "query")]
    Query {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        projection: Option<Vec<String>>,
        #[serde(rename = "queryArgs", skip_serializing_if = "Option::is_none")]
        query_args: Option<String>,
    },
    #[serde(rename = "query-pull")]
    QueryPull {
        id: String,
        #[serde(rename = "queryId")]
        query_id: String,
        pos: usize,
        #[serde(rename = "expectedSize")]
        expected_size: usize,
    },
    #[serde(rename = "query-close")]
    QueryClose {
        id: String,
        #[serde(rename = "queryId")]
        query_id: String,
    },
    #[serde(rename = "getType")]
    GetType { id: String },
    #[serde(rename = "delete")]
    Delete {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        extras: Option<String>,
    },
    #[serde(rename = "insert")]
    Insert {
        id: String,
        values: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        extras: Option<String>,
    },
    #[serde(rename = "update")]
    Update {
        id: String,
        values: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        extras: Option<String>,
    },
    #[serde(rename = "call")]
    Call {
        id: String,
        method: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        arg: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        extras: Option<String>,
    },
    #[serde(rename = "io")]
    Io {
        id: String,
        method: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        descriptor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pos: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<usize>,
    },
}

/// 将 `content://<authority>/<path>` 转换为 `T3/m.java:201` 的 `https://<host>/content/<authority>/<path>`。
pub fn mirror_content_uri_to_https(host: &str, content_uri: &str) -> Result<String> {
    let rest = content_uri
        .strip_prefix("content://")
        .ok_or_else(|| anyhow!("URI must start with content://: {content_uri}"))?;
    Ok(format!("https://{host}/content/{rest}"))
}

/// 编码 `T3/g.java` 的 HTTP 请求帧（支持纯 JSON 与 `application/x.miuiplus.json+oct` 二进制复合帧）。
pub fn encode_mirror_65538_http_request(
    http_method: &str,
    request_uri: &str,
    json_body: &Value,
    binary_tail: Option<&[u8]>,
) -> Vec<u8> {
    let json_bytes = serde_json::to_vec(json_body).unwrap_or_default();
    let mut out = Vec::new();
    if let Some(tail) = binary_tail {
        let total_len = json_bytes.len() + tail.len();
        let header = format!(
            "{http_method} {request_uri} HTTP/1.1\r\n\
             {MIUIPLUS_JSON_LENGTH_HEADER}: {}\r\n\
             content-type: {MIUIPLUS_JSON_OCTET_MIME}; charset=utf-8\r\n\
             content-length: {total_len}\r\n\r\n",
            json_bytes.len()
        );
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(tail);
    } else {
        let header = format!(
            "{http_method} {request_uri} HTTP/1.1\r\n\
             content-type: application/json; charset=utf-8\r\n\
             content-length: {}\r\n\r\n",
            json_bytes.len()
        );
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&json_bytes);
    }
    out
}

/// 解码 `T3/f.java` 的 `application/json` 或 `application/x.miuiplus.json+oct` 响应体。
pub fn decode_mirror_65538_payload(
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Result<(Value, Vec<u8>)> {
    let content_type = headers
        .get("content-type")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if content_type.contains(MIUIPLUS_JSON_OCTET_MIME) {
        let json_len: usize = headers
            .get(MIUIPLUS_JSON_LENGTH_HEADER)
            .ok_or_else(|| anyhow!("missing {MIUIPLUS_JSON_LENGTH_HEADER} header"))?
            .trim()
            .parse()
            .context("invalid x-miuiplus-json-length")?;
        if body.len() < json_len {
            bail!(
                "miuiplus.json+oct body shorter than json_len ({} < {})",
                body.len(),
                json_len
            );
        }
        let json_val: Value = serde_json::from_slice(&body[..json_len])
            .context("decode miuiplus.json+oct JSON prefix")?;
        let octets = body[json_len..].to_vec();
        Ok((json_val, octets))
    } else {
        let json_val: Value =
            serde_json::from_slice(body).context("decode mirror 65538 JSON body")?;
        Ok((json_val, Vec::new()))
    }
}

/// 解析 `T3/m.java:235` 返回的 `rows` 与 `projection` 矩阵游标。
/// 每一列单元格格式为 `{"0": null}` / `{"1": <long>}` / `{"2": <double>}` / `{"3": "<string>"}` / `{"4": "<base64>"}`。
pub fn parse_mirror_65538_cursor_rows(resp: &Value) -> Result<Vec<BTreeMap<String, Value>>> {
    let projection = resp
        .get("projection")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing projection array in cursor response"))?;
    let col_names: Vec<String> = projection
        .iter()
        .map(|v| v.as_str().unwrap_or("").to_string())
        .collect();
    let rows = resp
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing rows array in cursor response"))?;
    let mut parsed_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(cells) = row.as_array() else {
            continue;
        };
        let mut map = BTreeMap::new();
        for (idx, col_name) in col_names.iter().enumerate() {
            let Some(cell_obj) = cells.get(idx).and_then(Value::as_object) else {
                continue;
            };
            if let Some((type_key, raw_val)) = cell_obj.iter().next() {
                let normalized = match type_key.as_str() {
                    "0" => Value::Null,
                    "1" | "2" | "3" | "4" => raw_val.clone(),
                    _ => raw_val.clone(),
                };
                map.insert(col_name.clone(), normalized);
            }
        }
        parsed_rows.push(map);
    }
    Ok(parsed_rows)
}

// ============================================================================
// 引擎三协议实现：com.xiaomi.mirror /api/1.0/* 流式读取与 POST 原地写回 (V3.V)
// ============================================================================

/// 构造 `V3/V.java:1385` (`sendResourceDirectBlock`) 的 HTTP `POST /api/1.0/<token>` 原地写回报文头。
pub fn build_mirror_api_v1_writeback_request(
    path_and_query: &str,
    host: &str,
    data: &[u8],
) -> Vec<u8> {
    let mut req = format!(
        "POST {path_and_query} HTTP/1.1\r\n\
         Host: {host}\r\n\
         content-type: application/octet-stream\r\n\
         content-length: {}\r\n\
         connection: keep-alive\r\n\r\n",
        data.len()
    )
    .into_bytes();
    req.extend_from_slice(data);
    req
}

// ============================================================================
// 引擎一A协议实现：com.milink.service:DistributedFile JSON-RPC 2.0 报文构造与解析
// ============================================================================

/// 将 `MediaTools.unixToWindowsTimestamp` 的 100ns FILETIME 转回 Unix 秒。
pub fn windows_filetime_to_unix_secs(win_timestamp: i64) -> i64 {
    if win_timestamp <= 0 {
        return 0;
    }
    // 如果本身已经是秒级或毫秒级 Unix 时间戳，直接兼容返回
    if win_timestamp < 100_000_000_000_000 {
        if win_timestamp > 2_000_000_000_000 {
            return win_timestamp / 1000;
        }
        return win_timestamp;
    }
    (win_timestamp / WINDOWS_TICK_PER_SEC).saturating_sub(WINDOWS_EPOCH_DIFF_SECS)
}

pub fn unix_secs_to_windows_filetime(unix_secs: i64) -> i64 {
    (unix_secs + WINDOWS_EPOCH_DIFF_SECS) * WINDOWS_TICK_PER_SEC
}

fn callback_service_component_json(handle_name: &str) -> Value {
    json!({
        "packageName": "com.milink.service",
        "name": DISTRIBUTED_FILE_SERVICE_NAME,
        "handleName": handle_name,
    })
}

pub fn build_rpc_get_path_info(req_id: i32, local_device_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.getPathInfo",
        "params": [local_device_id],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_init(req_id: i32, local_device_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.init",
        "params": [
            local_device_id,
            callback_service_component_json(SERVER_STATUS_LISTENER_HANDLE)
        ],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_init_search(req_id: i32, local_device_id: &str, scope: i32) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.initSearch",
        "params": [
            local_device_id,
            scope,
            callback_service_component_json(SERVER_STATUS_LISTENER_HANDLE)
        ],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_generate_db(req_id: i32, local_device_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.generateDb",
        "params": [local_device_id],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_query_type_db(
    req_id: i32,
    local_device_id: &str,
    media_type: i32,
    random_id: &str,
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.queryTypeDb",
        "params": [local_device_id, media_type, random_id],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_search(
    req_id: i32,
    local_device_id: &str,
    search_key: &str,
    random_id: &str,
    scope: i32,
    timeout_ms: i32,
) -> Vec<u8> {
    let params_json = serde_json::to_string(&json!({
        "search_key": search_key,
        "random_id": random_id,
        "search_scope": scope,
        "search_timeout": timeout_ms,
    }))
    .unwrap_or_default();
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.search",
        "params": [local_device_id, params_json],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_cancel_search(req_id: i32, local_device_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.cancelSearch",
        "params": [local_device_id],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_monitor_folder(
    req_id: i32,
    local_device_id: &str,
    folder_path: &str,
    subscribe: bool,
) -> Vec<u8> {
    let action_json = serde_json::to_string(&json!([{
        "_data": folder_path,
        "media_type": 0,
        "action": if subscribe { 1 } else { 0 },
    }]))
    .unwrap_or_default();
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.sendCustomRequest",
        "params": [local_device_id, "android_type_monitor_folder", action_json],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_remove_directory(
    req_id: i32,
    local_device_id: &str,
    remote_path: &str,
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.removeDirectory",
        "params": [local_device_id, remote_path],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_move_file(
    req_id: i32,
    local_device_id: &str,
    operation_id: &str,
    src_path: &str,
    dst_path: &str,
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.moveFile",
        "params": [
            local_device_id,
            operation_id,
            src_path,
            dst_path,
            callback_service_component_json(FILE_PROGRESS_LISTENER_HANDLE)
        ],
    }))
    .unwrap_or_default()
}

pub fn build_rpc_copy_file(
    req_id: i32,
    local_device_id: &str,
    operation_id: &str,
    src_path: &str,
    dst_dir: &str,
    file_name: &str,
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "distributedfile.copyFile",
        "params": [
            local_device_id,
            operation_id,
            src_path,
            dst_dir,
            file_name,
            callback_service_component_json(FILE_PROGRESS_LISTENER_HANDLE)
        ],
    }))
    .unwrap_or_default()
}
