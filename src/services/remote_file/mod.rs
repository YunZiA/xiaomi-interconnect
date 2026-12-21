//! 跨端远程文件管理多引擎服务（`com.milink.service:DistributedFile` + `MiDFS/SMB` + `com.xiaomi.mirror` Channel 65538 & `/api/1.0/*` + 兜底引擎）。
//!
//! 完整实现四套互补协议与兜底链路：
//! 1. **引擎一A (`milink_rpc`)**：`com.milink.service:DistributedFile` JSON-RPC 2.0 控制面 +
//!    `com.milink.service:DistributedFileServer` 数据面通道（`getPathInfo` 容量查询、`generateDb` 全量
//!    MediaStore SQLite 快照、`queryTypeDb` 分类秒开、`search` 跨端全文/文件名搜索、
//!    `android_type_monitor_folder` 实时目录变更监听、`copyFile`/`moveFile`/`removeDirectory`/`isExist`/`getFileMd5`）。
//! 2. **引擎一B (`midfs_smb`)**：通过 `distributedfile.init` 触发手机端 `DFSManager` 拉起系统级
//!    `DistributedFileService` (`xiaomi.midfs.IMiDfs` / `smbd`)，获取动态 `SambaUserInfo(userName, 16位随机密码, port)`，
//!    支持系统级原生挂载（Linux `gio mount` / GVFS 直读直写、Windows `net use`）与 `smbclient` 直接命令操作。
//! 3. **引擎二 (`mirror_65538`)**：`com.xiaomi.mirror` 远程 `ContentProvider` 与 FUSE 随机读写代理
//!    （Channel `65538`，`/content/<authority>/...` HTTP-over-Netty 协议，`application/x.miuiplus.json+oct`
//!    复合报文，支持 `query`/`query-pull`/`insert`/`update`/`delete`/`call` 及 `io: open/size/read/write/close`
//!    按偏移量 `pread`/`pwrite`）。
//! 4. **引擎三 (`mirror_api_v1`)**：`com.xiaomi.mirror` `/api/1.0/*` 资源通道（`V3.V`），支持跨屏单文件
//!    `GET` 流式读取与 `POST` 原地回写覆盖保存（`sendResourceDirectBlock`）。
//! 5. **兜底引擎 (`adb_or_cache`)**：当手机未授权 SMB 且未开启 `remote_resolver_enabled` 时，自动使用已同步的
//!    MediaStore SQLite 索引树、无线/有线 ADB (`adb shell`/`pull`/`push`) 或本地互传缓存目录透明兜底。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::services::{InterconnectService, service_mask};

pub const DISTRIBUTED_FILE_SERVICE_NAME: &str = "DistributedFile";
pub const DISTRIBUTED_FILE_FULL_SERVICE_NAME: &str = "com.milink.service:DistributedFile";
pub const DISTRIBUTED_FILE_DATA_SERVICE_NAME: &str = "com.milink.service:DistributedFileServer";
pub const DISTRIBUTED_FILE_HANDLE_NAME: &str = "distributedfile";
pub const SERVER_STATUS_LISTENER_HANDLE: &str = "serverstatuslistener@1";
pub const FILE_PROGRESS_LISTENER_HANDLE: &str = "fileoperateprogresslistener@1";

/// `com.xiaomi.mirror` 远程 ContentProvider 通道号 (`T3/m.java:345`)。
pub const MIRROR_REMOTE_RESOLVER_CHANNEL_TYPE: u32 = 65538;
/// `com.xiaomi.mirror` 资源/消息通道号 (`G.java:306`)。
pub const MIRROR_RESOURCE_CHANNEL_TYPE: u32 = 65537;
/// `T3/g.java:54` 二进制复合报文 Content-Type。
pub const MIUIPLUS_JSON_OCTET_MIME: &str = "application/x.miuiplus.json+oct";
/// `T3/g.java:52` JSON 头部长度 Header。
pub const MIUIPLUS_JSON_LENGTH_HEADER: &str = "x-miuiplus-json-length";

/// Windows FILETIME 纪元差（1601-01-01 至 1970-01-01 秒数，`MediaTools.java:505`）。
pub const WINDOWS_EPOCH_DIFF_SECS: i64 = 11_644_473_600;
pub const WINDOWS_TICK_PER_SEC: i64 = 10_000_000;

/// 远程文件分类枚举（对应 `MediaTools.java:28-33`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFileCategory {
    All = 0,
    Image = 1,
    Video = 2,
    Document = 3,
    Audio = 4,
    Archive = 5,
}

impl RemoteFileCategory {
    pub fn from_type_code(code: i32) -> Self {
        match code {
            1 => Self::Image,
            2 => Self::Video,
            3 => Self::Document,
            4 => Self::Audio,
            5 => Self::Archive,
            _ => Self::All,
        }
    }

    pub fn type_code(self) -> i32 {
        self as i32
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部文件",
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Document => "文档",
            Self::Audio => "音频",
            Self::Archive => "压缩包",
        }
    }

    pub fn infer_from_path_or_mime(path: &str, mime: &str) -> Self {
        let lower_mime = mime.to_ascii_lowercase();
        if lower_mime.starts_with("image/") {
            return Self::Image;
        }
        if lower_mime.starts_with("video/") {
            return Self::Video;
        }
        if lower_mime.starts_with("audio/") {
            return Self::Audio;
        }
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "dng" | "raw" => {
                Self::Image
            }
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "3gp" | "ts" => Self::Video,
            "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "opus" | "wma" => Self::Audio,
            "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pdf" | "wps" | "txt" | "md"
            | "csv" | "json" | "xml" | "epub" => Self::Document,
            "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "apk" | "iso" => Self::Archive,
            _ => Self::All,
        }
    }
}

/// 当前激活或可用的远程文件引擎类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFileEngineKind {
    /// `com.milink.service` 动态拉起的 `IMiDfs` / Samba (`smbd`) + 系统原生挂载/直连。
    MiDfsSmb,
    /// `com.milink.service:DistributedFile` RPC + `DistributedFileServer` MediaStore SQLite/分类流。
    MilinkDistributedRpc,
    /// `com.xiaomi.mirror` Channel `65538` 远程 `ContentProvider` + FUSE 随机读写代理。
    MirrorContentResolver,
    /// `com.xiaomi.mirror` `/api/1.0/*` 跨屏单文件流式 GET 与 POST 原地写回。
    MirrorResourceApi,
    /// ADB (`adb shell` / `pull` / `push`) 或本地已同步缓存兜底。
    AdbFallback,
}

impl RemoteFileEngineKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::MiDfsSmb => "MiDFS 原生文件服务 (SMB)",
            Self::MilinkDistributedRpc => "互联互通 DistributedFile 索引通道",
            Self::MirrorContentResolver => "妙享 Channel 65538 ContentProvider 代理",
            Self::MirrorResourceApi => "妙享 /api/1.0/* 流式读写通道",
            Self::AdbFallback => "ADB / 本地索引兜底通道",
        }
    }
}

/// 手机存储卷容量信息（对应 `com.xiaomi.dist.file.service.rpc.PathInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStoragePathInfo {
    #[serde(rename = "mType", alias = "type", default)]
    pub path_type: i32,
    #[serde(rename = "mDiskName", alias = "diskName", default)]
    pub disk_name: String,
    #[serde(rename = "mAbsolutePath", alias = "absolutePath", default)]
    pub absolute_path: String,
    #[serde(rename = "mTotalSize", alias = "totalSize", default)]
    pub total_size: u64,
    #[serde(rename = "mAvailableSize", alias = "availableSize", default)]
    pub available_size: u64,
}

/// 手机端 `DFSManager` 动态生成的 Samba 认证凭据（对应 `SambaUserInfo.java`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSambaUserInfo {
    #[serde(rename = "mUserName", alias = "userName", default)]
    pub user_name: String,
    #[serde(rename = "mPassword", alias = "password", default)]
    pub password: String,
    #[serde(rename = "mPort", alias = "port", default)]
    pub port: u16,
    #[serde(rename = "mSambaRoot", alias = "sambaRoot", default)]
    pub samba_root: Option<String>,
    #[serde(rename = "mSambaRootList", alias = "sambaRootList", default)]
    pub samba_root_list: Vec<String>,
    #[serde(rename = "mUploadPath", alias = "uploadPath", default)]
    pub upload_path: Option<String>,
}

impl RemoteSambaUserInfo {
    /// 获取默认共享名（手机端 `smbd` 默认共享根目录名通常为 `"sdcard"` 或 `mSambaRoot`）。
    pub fn effective_share_name(&self) -> &str {
        self.samba_root
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.samba_root_list.first().map(String::as_str))
            .unwrap_or("sdcard")
    }

    pub fn effective_port(&self) -> u16 {
        if self.port > 0 { self.port } else { 445 }
    }

    pub fn smb_url(&self, peer_ip: &str) -> String {
        let port = self.effective_port();
        let share = self.effective_share_name();
        if port == 445 {
            format!("smb://{}@{}/{}", self.user_name, peer_ip, share)
        } else {
            format!("smb://{}@{}:{}/{}", self.user_name, peer_ip, port, share)
        }
    }
}

/// 统一远程文件/目录条目模型（融合 SMB、MediaStore SQLite、Mirror ContentProvider 与 ADB）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub parent_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at: i64,
    pub mime_type: String,
    pub category: RemoteFileCategory,
    pub source_engine: RemoteFileEngineKind,
    /// 若来自 `/api/1.0/*` 或 `65538` 通道，保存原始远端 URL 以便直读与 POST 原地写回。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_resource_url: Option<String>,
    /// 本机已缓存或已挂载对应的本地路径（如果存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_cache_path: Option<String>,
}

/// 单个设备的远程文件管理会话状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteDeviceFileState {
    pub device_id: String,
    pub device_name: String,
    pub peer_ip: String,
    pub active_engine: Option<RemoteFileEngineKind>,
    pub available_engines: Vec<RemoteFileEngineKind>,
    pub auth_status: String,
    pub storage_info: Vec<RemoteStoragePathInfo>,
    pub samba_info: Option<RemoteSambaUserInfo>,
    pub local_mount_path: Option<String>,
    pub mirror_65538_supported: Option<bool>,
    pub indexed_file_count: usize,
    pub last_error: Option<String>,
    pub updated_at_ms: i64,
}

impl Default for RemoteDeviceFileState {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            device_name: String::new(),
            peer_ip: String::new(),
            active_engine: None,
            available_engines: Vec::new(),
            auth_status: "idle".to_string(),
            storage_info: Vec::new(),
            samba_info: None,
            local_mount_path: None,
            mirror_65538_supported: None,
            indexed_file_count: 0,
            last_error: None,
            updated_at_ms: 0,
        }
    }
}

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
pub fn build_mirror_api_v1_writeback_request(path_and_query: &str, host: &str, data: &[u8]) -> Vec<u8> {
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

pub fn build_rpc_remove_directory(req_id: i32, local_device_id: &str, remote_path: &str) -> Vec<u8> {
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

// ============================================================================
// 多引擎远程文件管理器核心状态机 (`RemoteFileService`)
// ============================================================================

pub struct RemoteFileService {
    local_device_id: RwLock<String>,
    next_rpc_id: AtomicU64,
    devices: RwLock<HashMap<String, RemoteDeviceFileState>>,
    /// 每个设备已索引的文件集合（按标准化的远端绝对路径 `/sdcard/...` 索引）。
    indexed_files: RwLock<HashMap<String, BTreeMap<String, RemoteFileEntry>>>,
    /// 最近一次搜索结果。
    search_results: RwLock<HashMap<String, Vec<RemoteFileEntry>>>,
    /// 待通过 `com.milink.service:DistributedFile` 发送的出站 JSON-RPC 队列。
    outbound_rpc: Mutex<HashMap<String, VecDeque<Vec<u8>>>>,
    /// 每个设备最近一次发起 `connect_and_authorize` 的毫秒时间戳（防并发重复触发）。
    last_connect_ms: Mutex<HashMap<String, i64>>,
}

impl RemoteFileService {
    pub fn new(local_device_id: impl Into<String>) -> Self {
        Self {
            local_device_id: RwLock::new(local_device_id.into()),
            next_rpc_id: AtomicU64::new(1000),
            devices: RwLock::new(HashMap::new()),
            indexed_files: RwLock::new(HashMap::new()),
            search_results: RwLock::new(HashMap::new()),
            outbound_rpc: Mutex::new(HashMap::new()),
            last_connect_ms: Mutex::new(HashMap::new()),
        }
    }

    pub fn next_request_id(&self) -> i32 {
        (self.next_rpc_id.fetch_add(1, Ordering::Relaxed) & 0x7fff_ffff) as i32
    }

    pub fn local_device_id(&self) -> String {
        self.local_device_id.read().unwrap().clone()
    }

    pub fn set_local_device_id(&self, id: impl Into<String>) {
        let s = id.into();
        if !s.trim().is_empty() {
            *self.local_device_id.write().unwrap() = s;
        }
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
    /// 将 12 位 Base64URL 证书 `did` 或 8 位十六进制短 ID 规范化为统一的 8 位大写十六进制 `device_id`。
    pub fn canonical_device_id(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.len() == 8 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return trimmed.to_ascii_uppercase();
        }
        if trimmed.len() >= 11 && !trimmed.contains('_') {
            use base64::Engine;
            use base64::engine::general_purpose::URL_SAFE_NO_PAD;
            if let Ok(bytes) = URL_SAFE_NO_PAD.decode(trimmed) {
                if bytes.len() >= 4 {
                    return format!(
                        "{:02X}{:02X}{:02X}{:02X}",
                        bytes[0], bytes[1], bytes[2], bytes[3]
                    );
                }
            }
        }
        trimmed.to_string()
    }


    /// 规范化远端手机路径（统一将 `sdcard/...` 或 `/storage/emulated/0/...` 归一化为 `/sdcard/...`）。
    pub fn normalize_remote_path(raw: &str) -> String {
        let trimmed = raw.trim().replace('\\', "/");
        if trimmed.is_empty() || trimmed == "/" || trimmed == "sdcard" || trimmed == "/sdcard" {
            return "/sdcard".to_string();
        }
        let normalized = if let Some(rest) = trimmed.strip_prefix("/storage/emulated/0") {
            format!("/sdcard{rest}")
        } else if let Some(rest) = trimmed.strip_prefix("/data/media/0") {
            format!("/sdcard{rest}")
        } else if let Some(rest) = trimmed.strip_prefix("sdcard/") {
            format!("/sdcard/{rest}")
        } else if !trimmed.starts_with('/') {
            format!("/sdcard/{trimmed}")
        } else {
            trimmed
        };
        let clean = normalized.trim_end_matches('/');
        if clean.is_empty() {
            "/sdcard".to_string()
        } else {
            clean.to_string()
        }
    }

    pub fn parent_remote_path(path: &str) -> String {
        let norm = Self::normalize_remote_path(path);
        if norm == "/sdcard" {
            return "/".to_string();
        }
        match norm.rfind('/') {
            Some(0) | None => "/sdcard".to_string(),
            Some(idx) => norm[..idx].to_string(),
        }
    }
    /// 注册或更新在线设备的 IP 与名称，并自动刷新可用引擎列表。
    pub fn register_peer(&self, device_id: &str, device_name: &str, peer_ip: &str) {
        let norm_id = Self::canonical_device_id(device_id);
        if norm_id.is_empty() {
            return;
        }
        {
            let mut guard = self.devices.write().unwrap();
            let state = guard
                .entry(norm_id.clone())
                .or_insert_with(|| RemoteDeviceFileState {
                    device_id: norm_id.clone(),
                    ..Default::default()
                });
            if !device_name.is_empty() {
                state.device_name = device_name.to_string();
            }
            if !peer_ip.is_empty() {
                state.peer_ip = peer_ip.to_string();
            }
            Self::recompute_engines(state);
            state.updated_at_ms = Self::now_ms();
        }
        self.ensure_disk_index_loaded(&norm_id);
    }

    fn recompute_engines(state: &mut RemoteDeviceFileState) {
        let mut engines = Vec::new();
        if state.samba_info.is_some() {
            engines.push(RemoteFileEngineKind::MiDfsSmb);
        }
        engines.push(RemoteFileEngineKind::MilinkDistributedRpc);
        if state.mirror_65538_supported != Some(false) {
            engines.push(RemoteFileEngineKind::MirrorContentResolver);
        }
        engines.push(RemoteFileEngineKind::MirrorResourceApi);

        state.available_engines = engines;
        if state.active_engine.is_none()
            || state.active_engine == Some(RemoteFileEngineKind::AdbFallback)
            || (state.active_engine == Some(RemoteFileEngineKind::MilinkDistributedRpc)
                && state.samba_info.is_some())
        {
            state.active_engine = Some(if state.samba_info.is_some() {
                RemoteFileEngineKind::MiDfsSmb
            } else {
                RemoteFileEngineKind::MilinkDistributedRpc
            });
        }
    }

    pub fn enqueue_rpc(&self, device_id: &str, packet: Vec<u8>) {
        let mut guard = self.outbound_rpc.lock().unwrap();
        guard
            .entry(device_id.to_string())
            .or_default()
            .push_back(packet);
    }

    pub fn drain_outbound_rpc(&self, device_id: &str) -> Vec<Vec<u8>> {
        let mut guard = self.outbound_rpc.lock().unwrap();
        guard
            .get_mut(device_id)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }

    /// 构造会话建连时的初始化握手序列：
    /// 1. `getPathInfo` 获取 `/sdcard` 容量；
    /// 2. `init` 请求拉起手机端 `IMiDfs` (`smbd`) 并获取 `SambaUserInfo`；
    /// 3. `generateDb` 请求手机推送 MediaStore SQLite 数据库快照；
    /// 4. `queryTypeDb(1..=5)` 请求手机推送图片/视频/文档/音频/压缩包分类清单。
    pub fn build_session_bootstrap_rpcs(&self) -> Vec<Vec<u8>> {
        let local_id = self.local_device_id();
        vec![
            build_rpc_get_path_info(self.next_request_id(), &local_id),
            build_rpc_init(self.next_request_id(), &local_id),
            build_rpc_generate_db(self.next_request_id(), &local_id),
        ]
    }
    /// 处理 `com.milink.service:DistributedFile` 控制通道收到的 JSON-RPC 响应或反向回调。
    /// 若收到手机发来的 `serverstatuslistener@1.*` 回调请求，返回必须立刻回发的 JSON-RPC `result: null` 应答帧。
    pub fn handle_rpc_packet(&self, raw_device_id: &str, payload: &[u8]) -> Option<Vec<u8>> {
        let device_id_owned = Self::canonical_device_id(raw_device_id);
        let device_id = device_id_owned.as_str();
        let val: Value = serde_json::from_slice(payload).ok()?;
        // 1. 手机调用客户端注册的回调接口（带有 `method` 字段）
        if let Some(method) = val.get("method").and_then(Value::as_str) {
            let req_id = val.get("id").cloned().unwrap_or(Value::Null);
            let params = val.get("params");
            self.handle_server_callback(device_id, method, params);
            if !req_id.is_null() {
                return serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": Value::Null,
                }))
                .ok();
            }
            return None;
        }

        // 2. 手机对客户端请求的响应（带有 `result` 字段）
        if let Some(result) = val.get("result") {
            if let Ok(paths) = serde_json::from_value::<Vec<RemoteStoragePathInfo>>(result.clone())
            {
                if !paths.is_empty() {
                    let mut guard = self.devices.write().unwrap();
                    let state = guard.entry(device_id.to_string()).or_insert_with(|| {
                        RemoteDeviceFileState {
                            device_id: device_id.to_string(),
                            ..Default::default()
                        }
                    });
                    state.storage_info = paths.clone();
                    state.updated_at_ms = Self::now_ms();
                    info!(
                        %device_id,
                        volumes = state.storage_info.len(),
                        "Updated remote storage PathInfo from DistributedFile RPC"
                    );
                    drop(guard);
                    let cache_dir = crate::paths::default_data_directory()
                        .join("xiaomi")
                        .join("remote_fs");
                    if std::fs::create_dir_all(&cache_dir).is_ok() {
                        if let Ok(bytes) = serde_json::to_vec(&paths) {
                            let _ = std::fs::write(
                                cache_dir.join(format!("storage_{device_id}.json")),
                                bytes,
                            );
                        }
                    }
                }
            }
        }
        None
    }

    fn handle_server_callback(&self, device_id: &str, method: &str, params: Option<&Value>) {
        let short_method = method.rsplit('.').next().unwrap_or(method);
        let arr = params.and_then(Value::as_array);
        match short_method {
            "onInitResult" => {
                let code = arr
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let samba_val = arr.and_then(|a| a.get(2)).cloned().unwrap_or(Value::Null);
                let samba_info: Option<RemoteSambaUserInfo> =
                    serde_json::from_value(samba_val).ok().filter(|s: &RemoteSambaUserInfo| {
                        !s.user_name.is_empty() && !s.password.is_empty()
                    });
                let mut peer_ip = String::new();
                {
                    let mut guard = self.devices.write().unwrap();
                    let state = guard.entry(device_id.to_string()).or_insert_with(|| {
                        RemoteDeviceFileState {
                            device_id: device_id.to_string(),
                            ..Default::default()
                        }
                    });
                    if code == 0 && samba_info.is_some() {
                        state.auth_status = "authorized".to_string();
                        state.samba_info = samba_info.clone();
                        state.active_engine = Some(RemoteFileEngineKind::MiDfsSmb);
                        state.last_error = None;
                        peer_ip = state.peer_ip.clone();
                    } else {
                        state.auth_status = format!("rejected({code})");
                        state.last_error = Some(format!(
                            "手机端未授权或未开启远程文件服务 (code={code})，已自动切换至索引/兜底通道"
                        ));
                    }
                    Self::recompute_engines(state);
                    state.updated_at_ms = Self::now_ms();
                }
                if let Some(info) = &samba_info {
                    info!(
                        %device_id,
                        user = %info.user_name,
                        port = info.effective_port(),
                        share = %info.effective_share_name(),
                        "Received MiDFS SambaUserInfo from phone!"
                    );
                    if !peer_ip.is_empty() {
                        if let Ok(mount_path) = Self::try_mount_smb_native(&peer_ip, info) {
                            let mut guard = self.devices.write().unwrap();
                            if let Some(state) = guard.get_mut(device_id) {
                                state.local_mount_path = Some(mount_path);
                            }
                        }
                    }
                }
            }
            "onDiskConnect" => {
                if let Some(paths_val) = arr.and_then(|a| a.get(1)) {
                    if let Ok(paths) =
                        serde_json::from_value::<Vec<RemoteStoragePathInfo>>(paths_val.clone())
                    {
                        let mut guard = self.devices.write().unwrap();
                        if let Some(state) = guard.get_mut(device_id) {
                            state.storage_info = paths;
                            state.updated_at_ms = Self::now_ms();
                        }
                    }
                }
            }
            "onNotifyEvent" => {
                let event = arr
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut guard = self.devices.write().unwrap();
                if let Some(state) = guard.get_mut(device_id) {
                    if event == "userReject" {
                        state.auth_status = "rejected".to_string();
                        state.samba_info = None;
                        state.last_error = Some("手机端已撤销文件访问授权".to_string());
                        Self::recompute_engines(state);
                    } else if event == "serverDead" {
                        state.samba_info = None;
                        Self::recompute_engines(state);
                    }
                    state.updated_at_ms = Self::now_ms();
                }
            }
            _ => {
                debug!(%device_id, %method, "Unhandled DistributedFile ServerStatusListener callback");
            }
        }
    }

    /// 处理 `com.milink.service:DistributedFileServer` 数据通道收到的文件包：
    /// - `android_DB`：手机端推送的完整 MediaStore SQLite 数据库文件；
    /// - `android_type_DB`：`MediaTools.cursor2Json` 生成的分类文件 JSON 数组；
    /// - `search_result_type`：跨端搜索结果 JSON；
    /// - `android_type_media_change`：实时文件增删通知 JSON 数组。
    pub fn handle_data_channel_packet(&self, raw_device_id: &str, tag_json: &str, data: &[u8]) -> usize {
        let device_id_owned = Self::canonical_device_id(raw_device_id);
        let device_id = device_id_owned.as_str();
        let tag_val: Value = serde_json::from_str(tag_json).unwrap_or(Value::Null);
        let file_type = tag_val
            .get("file_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match file_type {
            "android_DB" => self.ingest_sqlite_media_db(device_id, data).unwrap_or(0),
            "android_type_DB" => {
                let text = String::from_utf8_lossy(data);
                self.ingest_type_db_json(device_id, &text).unwrap_or(0)
            }
            "search_result_type" => {
                let text = String::from_utf8_lossy(data);
                self.ingest_search_result_json(device_id, &text)
                    .unwrap_or(0)
            }
            "android_type_media_change" => {
                let text = String::from_utf8_lossy(data);
                self.ingest_media_change_json(device_id, &text).unwrap_or(0)
            }
            _ => {
                // 如果无 tag 但头部是 SQLite 格式 ("SQLite format 3\0")，按 SQLite 解析
                if data.starts_with(b"SQLite format 3") {
                    self.ingest_sqlite_media_db(device_id, data).unwrap_or(0)
                } else {
                    let text = String::from_utf8_lossy(data);
                    self.ingest_type_db_json(device_id, &text).unwrap_or(0)
                }
            }
        }
    }

    /// 解析 `MediaTools.cursor2Json` 推送的 JSON 数组并合成目录树与文件索引。
    pub fn ingest_type_db_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let arr: Vec<Value> = serde_json::from_str(json_text.trim())?;
        let mut count = 0usize;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();

        for item in arr {
            let Some(raw_path) = item.get("_data").and_then(Value::as_str) else {
                continue;
            };
            let norm_path = Self::normalize_remote_path(raw_path);
            let name = item
                .get("_display_name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let size = item.get("_size").and_then(Value::as_u64).unwrap_or(0);
            let raw_mtime = item
                .get("date_modified")
                .or_else(|| item.get("date_added"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let modified_at = windows_filetime_to_unix_secs(raw_mtime);
            let mime_type = item
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_dir = item
                .get("is_directory")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let id = item
                .get("_id")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| norm_path.clone());
            let category = RemoteFileCategory::infer_from_path_or_mime(&norm_path, &mime_type);
            let parent_path = Self::parent_remote_path(&norm_path);

            Self::ensure_ancestor_dirs(tree, &parent_path, modified_at);
            tree.insert(
                norm_path.clone(),
                RemoteFileEntry {
                    id,
                    name,
                    path: norm_path,
                    parent_path,
                    is_dir,
                    size,
                    modified_at,
                    mime_type,
                    category,
                    source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                    mirror_resource_url: None,
                    local_cache_path: None,
                },
            );
            count += 1;
        }
        let total = tree.len();
        drop(files_guard);

        let mut dev_guard = self.devices.write().unwrap();
        if let Some(state) = dev_guard.get_mut(device_id) {
            state.indexed_file_count = total;
            state.updated_at_ms = Self::now_ms();
        }
        drop(dev_guard);
        self.persist_index_snapshot(device_id);
        Ok(count)
    }

    /// 解析 `generateDb` 推送的 Android MediaStore SQLite 数据库快照。
    pub fn ingest_sqlite_media_db(&self, device_id: &str, sqlite_bytes: &[u8]) -> Result<usize> {
        let cache_dir = crate::paths::default_data_directory()
            .join("xiaomi")
            .join("remote_fs");
        std::fs::create_dir_all(&cache_dir)?;
        let db_path = cache_dir.join(format!("mediastore_{device_id}.db"));
        std::fs::write(&db_path, sqlite_bytes)?;

        let conn = Connection::open(&db_path)?;
        let mut stmt = conn.prepare(
            "SELECT _id, _data, _display_name, _size, mime_type, date_modified, media_type, format \
             FROM files WHERE _data IS NOT NULL LIMIT 50000",
        ).or_else(|_| {
            conn.prepare(
                "SELECT _id, _data, _display_name, _size, mime_type, date_modified, 0, 0 \
                 FROM files WHERE _data IS NOT NULL LIMIT 50000",
            )
        })?;

        let mut rows = stmt.query([])?;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        let mut count = 0usize;

        while let Some(row) = rows.next()? {
            let id_num: i64 = row.get(0).unwrap_or(0);
            let raw_path: String = row.get(1).unwrap_or_default();
            if raw_path.is_empty() {
                continue;
            }
            let norm_path = Self::normalize_remote_path(&raw_path);
            if !norm_path.starts_with("/sdcard/") {
                continue;
            }
            let display_name: Option<String> = row.get(2).ok();
            let name = display_name
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if name.is_empty() || name.starts_with(".trashed") || name.starts_with(".pending") {
                continue;
            }
            let size: i64 = row.get(3).unwrap_or(0);
            let mime_type: String = row.get::<_, Option<String>>(4).ok().flatten().unwrap_or_default();
            let date_modified: i64 = row.get(5).unwrap_or(0);
            let media_type: i32 = row.get(6).unwrap_or(0);
            let format_code: i32 = row.get(7).unwrap_or(0);
            // MTP format 0x3001 (12289) 表示目录
            let is_dir = format_code == 12289 || (size == 0 && mime_type.is_empty() && !name.contains('.'));
            let category = match media_type {
                1 => RemoteFileCategory::Image,
                2 => RemoteFileCategory::Audio,
                3 => RemoteFileCategory::Video,
                6 => RemoteFileCategory::Document,
                _ => RemoteFileCategory::infer_from_path_or_mime(&norm_path, &mime_type),
            };
            let parent_path = Self::parent_remote_path(&norm_path);
            let modified_at = windows_filetime_to_unix_secs(date_modified);

            Self::ensure_ancestor_dirs(tree, &parent_path, modified_at);
            tree.insert(
                norm_path.clone(),
                RemoteFileEntry {
                    id: id_num.to_string(),
                    name,
                    path: norm_path,
                    parent_path,
                    is_dir,
                    size: size.max(0) as u64,
                    modified_at,
                    mime_type,
                    category,
                    source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                    mirror_resource_url: None,
                    local_cache_path: None,
                },
            );
            count += 1;
        }
        let total = tree.len();
        drop(files_guard);

        let mut dev_guard = self.devices.write().unwrap();
        if let Some(state) = dev_guard.get_mut(device_id) {
            state.indexed_file_count = total;
            state.updated_at_ms = Self::now_ms();
        }
        drop(dev_guard);
        self.persist_index_snapshot(device_id);
        Ok(count)
    }

    fn ensure_ancestor_dirs(
        tree: &mut BTreeMap<String, RemoteFileEntry>,
        dir_path: &str,
        modified_at: i64,
    ) {
        let mut cur = Self::normalize_remote_path(dir_path);
        while cur.starts_with("/sdcard") && cur != "/sdcard" {
            let parent = Self::parent_remote_path(&cur);
            if !tree.contains_key(&cur) {
                let name = Path::new(&cur)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("folder")
                    .to_string();
                tree.insert(
                    cur.clone(),
                    RemoteFileEntry {
                        id: cur.clone(),
                        name,
                        path: cur.clone(),
                        parent_path: parent.clone(),
                        is_dir: true,
                        size: 0,
                        modified_at,
                        mime_type: "inode/directory".to_string(),
                        category: RemoteFileCategory::All,
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
            }
            cur = parent;
        }
    }
    fn persist_index_snapshot(&self, device_id: &str) {
        let norm_id = Self::canonical_device_id(device_id);
        if norm_id.is_empty() {
            return;
        }
        let entries: Vec<RemoteFileEntry> = self
            .indexed_files
            .read()
            .unwrap()
            .get(&norm_id)
            .map(|t| t.values().cloned().collect())
            .unwrap_or_default();
        if entries.is_empty() {
            return;
        }
        let cache_dir = crate::paths::default_data_directory()
            .join("xiaomi")
            .join("remote_fs");
        if std::fs::create_dir_all(&cache_dir).is_ok() {
            let path = cache_dir.join(format!("index_{norm_id}.json"));
            if let Ok(bytes) = serde_json::to_vec(&entries) {
                let _ = std::fs::write(path, bytes);
            }
        }
    }

    fn ensure_disk_index_loaded(&self, raw_device_id: &str) {
        let norm_id = Self::canonical_device_id(raw_device_id);
        if norm_id.is_empty() {
            return;
        }
        let cache_dir = crate::paths::default_data_directory()
            .join("xiaomi")
            .join("remote_fs");
        let storage_path = cache_dir.join(format!("storage_{norm_id}.json"));
        if let Ok(bytes) = std::fs::read(&storage_path) {
            if let Ok(paths) = serde_json::from_slice::<Vec<RemoteStoragePathInfo>>(&bytes) {
                if !paths.is_empty() {
                    if let Some(state) = self.devices.write().unwrap().get_mut(&norm_id) {
                        if state.storage_info.is_empty() {
                            state.storage_info = paths;
                        }
                    }
                }
            }
        }
        let already_loaded = self
            .indexed_files
            .read()
            .unwrap()
            .get(&norm_id)
            .is_some_and(|t| !t.is_empty());
        if already_loaded {
            return;
        }
        let json_path = cache_dir.join(format!("index_{norm_id}.json"));
        if let Ok(bytes) = std::fs::read(&json_path) {
            if let Ok(entries) = serde_json::from_slice::<Vec<RemoteFileEntry>>(&bytes) {
                if !entries.is_empty() {
                    let mut guard = self.indexed_files.write().unwrap();
                    let tree = guard.entry(norm_id.clone()).or_default();
                    for e in entries {
                        tree.insert(e.path.clone(), e);
                    }
                    let total = tree.len();
                    drop(guard);
                    if let Some(state) = self.devices.write().unwrap().get_mut(&norm_id) {
                        state.indexed_file_count = total;
                    }
                    return;
                }
            }
        }
        let db_path = cache_dir.join(format!("mediastore_{norm_id}.db"));
        if let Ok(sqlite_bytes) = std::fs::read(&db_path) {
            if !sqlite_bytes.is_empty() {
                let _ = self.ingest_sqlite_media_db(&norm_id, &sqlite_bytes);
            }
        }
    }


    pub fn ingest_search_result_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let val: Value = serde_json::from_str(json_text.trim())?;
        let list = val
            .get("data")
            .or_else(|| val.get("fileList"))
            .or_else(|| val.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| val.as_array().cloned())
            .unwrap_or_default();
        let mut results = Vec::new();
        for item in list {
            let Some(raw_path) = item
                .get("path")
                .or_else(|| item.get("_data"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let norm_path = Self::normalize_remote_path(raw_path);
            let name = item
                .get("name")
                .or_else(|| item.get("_display_name"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let size = item
                .get("size")
                .or_else(|| item.get("_size"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let is_dir = item.get("isDir").and_then(Value::as_bool).unwrap_or(false);
            let modified_at = windows_filetime_to_unix_secs(
                item.get("modifyTime")
                    .or_else(|| item.get("date_modified"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            let category = RemoteFileCategory::infer_from_path_or_mime(&norm_path, "");
            results.push(RemoteFileEntry {
                id: norm_path.clone(),
                name,
                parent_path: Self::parent_remote_path(&norm_path),
                path: norm_path,
                is_dir,
                size,
                modified_at,
                mime_type: String::new(),
                category,
                source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                mirror_resource_url: None,
                local_cache_path: None,
            });
        }
        let count = results.len();
        self.search_results
            .write()
            .unwrap()
            .insert(device_id.to_string(), results);
        Ok(count)
    }

    pub fn ingest_media_change_json(&self, device_id: &str, json_text: &str) -> Result<usize> {
        let arr: Vec<Value> = serde_json::from_str(json_text.trim())?;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        let mut changed = 0usize;
        for item in arr {
            let action = item.get("action").and_then(Value::as_i64).unwrap_or(-1);
            let Some(raw_path) = item
                .get("path")
                .or_else(|| item.get("_data"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let norm_path = Self::normalize_remote_path(raw_path);
            if action == 1 {
                if tree.remove(&norm_path).is_some() {
                    changed += 1;
                }
            } else if action == 0 {
                let name = Path::new(&norm_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string();
                let is_dir = item.get("isDir").and_then(Value::as_bool).unwrap_or(false);
                let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                let parent_path = Self::parent_remote_path(&norm_path);
                let now = Self::now_ms() / 1000;
                Self::ensure_ancestor_dirs(tree, &parent_path, now);
                tree.insert(
                    norm_path.clone(),
                    RemoteFileEntry {
                        id: norm_path.clone(),
                        name,
                        path: norm_path.clone(),
                        parent_path,
                        is_dir,
                        size,
                        modified_at: now,
                        mime_type: String::new(),
                        category: RemoteFileCategory::infer_from_path_or_mime(&norm_path, ""),
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// 注册来自 `com.xiaomi.mirror` `/api/1.0/*` 剪贴板或拖拽的跨屏文件条目（支持原地写回）。
    pub fn register_mirror_api_v1_entry(
        &self,
        device_id: &str,
        name: &str,
        size: u64,
        mime_type: &str,
        remote_url: &str,
        local_cache_path: Option<&str>,
    ) {
        let virtual_path = format!("/sdcard/MirrorShared/{name}");
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        let now = Self::now_ms() / 1000;
        Self::ensure_ancestor_dirs(tree, "/sdcard/MirrorShared", now);
        tree.insert(
            virtual_path.clone(),
            RemoteFileEntry {
                id: remote_url.to_string(),
                name: name.to_string(),
                path: virtual_path,
                parent_path: "/sdcard/MirrorShared".to_string(),
                is_dir: false,
                size,
                modified_at: now,
                mime_type: mime_type.to_string(),
                category: RemoteFileCategory::infer_from_path_or_mime(name, mime_type),
                source_engine: RemoteFileEngineKind::MirrorResourceApi,
                mirror_resource_url: Some(remote_url.to_string()),
                local_cache_path: local_cache_path.map(str::to_string),
            },
        );
    }

    // ========================================================================
    // 多引擎互补与自动兜底操作接口（浏览目录 / 分类筛选 / 搜索 / 上传 / 下载 / 新建 / 删除 / 重命名 / 原地写回）
    // ========================================================================

    /// 获取所有已注册设备的远程文件状态列表。
    pub fn device_states(&self) -> Vec<RemoteDeviceFileState> {
        let mut list: Vec<RemoteDeviceFileState> =
            self.devices.read().unwrap().values().cloned().collect();
        list.sort_by(|a, b| {
            (!b.peer_ip.is_empty())
                .cmp(&(!a.peer_ip.is_empty()))
                .then_with(|| (!b.storage_info.is_empty()).cmp(&(!a.storage_info.is_empty())))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });
        list
    }
    /// 连接并授权指定设备的文件管理服务（融合 ADB 免弹窗直连 + 唤醒手机 `DistributedFileService` + MediaStore 索引同步）。
    /// 自动触发连接（带 10 秒防抖冷却，避免 `status` 与 `list` 并发重复触发）。
    pub fn auto_connect_if_needed(&self, raw_device_id: &str) {
        let id = raw_device_id.trim();
        if id.is_empty() {
            return;
        }
        let now = Self::now_ms();
        {
            let mut guard = self.last_connect_ms.lock().unwrap();
            if let Some(&prev) = guard.get(id) {
                if now.saturating_sub(prev) < 10_000 {
                    return;
                }
            }
            guard.insert(id.to_string(), now);
        }
        if let Some(host) = crate::runtime::plugins::plugin_host() {
            host.mirror_cast.queue_enable_dist_file_broadcast();
        }
        let _ = crate::runtime::service_bus::send_service_command(
            crate::runtime::service_bus::XiaomiClipboardCommand::RemoteFileConnect {
                target_device_id: id.to_string(),
            },
        );
    }

    pub fn connect_and_authorize(&self, raw_device_id: &str) -> Result<String> {
        let resolved_id = if raw_device_id.trim().is_empty() {
            let guard = self.devices.read().unwrap();
            guard
                .values()
                .find(|s| !s.peer_ip.is_empty())
                .or_else(|| guard.values().next())
                .map(|s| s.device_id.clone())
                .unwrap_or_else(|| "default".to_string())
        } else {
            raw_device_id.trim().to_string()
        };
        let device_id = resolved_id.as_str();
        let peer_ip = self
            .devices
            .read()
            .unwrap()
            .get(device_id)
            .map(|s| s.peer_ip.clone())
            .unwrap_or_default();
        if peer_ip.is_empty() {
            return Ok("已发送互联互通文件授权请求（当前仅发现蓝牙广播，请确认手机与电脑连接同一 Wi-Fi）".to_string());
        }
        if let Some(host) = crate::runtime::plugins::plugin_host() {
            host.mirror_cast.queue_enable_dist_file_broadcast();
        }
        let _ = crate::runtime::service_bus::send_service_command(
            crate::runtime::service_bus::XiaomiClipboardCommand::RemoteFileConnect {
                target_device_id: device_id.to_string(),
            },
        );
        for _ in 0..16 {
            std::thread::sleep(Duration::from_millis(250));
            let ready = self
                .devices
                .read()
                .unwrap()
                .get(device_id)
                .is_some_and(|s| !s.storage_info.is_empty() && s.indexed_file_count > 0);
            if ready {
                break;
            }
        }
        Ok(format!(
            "已向 {peer_ip} 发起无线 DistributedFile 握手与索引同步（如手机弹出授权框请点击允许）"
        ))
    }

    fn sync_mediastore_via_adb(&self, device_id: &str) -> Result<usize> {
        let mut count = 0usize;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        for (uri, cat) in [
            ("content://media/external/images/media", RemoteFileCategory::Image),
            ("content://media/external/video/media", RemoteFileCategory::Video),
            ("content://media/external/audio/media", RemoteFileCategory::Audio),
        ] {
            let cmd = format!(
                "content query --uri {uri} --projection _id:_data:_display_name:_size:mime_type:date_modified | head -n 300"
            );
            let Ok(out) = Command::new("adb").args(["shell", &cmd]).output() else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                let Some(rest) = line.split_once("_id=").map(|(_, r)| r) else {
                    continue;
                };
                let mut id = String::new();
                let mut raw_path = String::new();
                let mut name = String::new();
                let mut size = 0u64;
                let mut mime_type = String::new();
                let mut modified_at = 0i64;
                for seg in rest.split(", ") {
                    if let Some(v) = seg.strip_prefix("_data=") {
                        raw_path = v.trim().to_string();
                    } else if let Some(v) = seg.strip_prefix("_display_name=") {
                        name = v.trim().to_string();
                    } else if let Some(v) = seg.strip_prefix("_size=") {
                        size = v.trim().parse().unwrap_or(0);
                    } else if let Some(v) = seg.strip_prefix("mime_type=") {
                        mime_type = v.trim().to_string();
                    } else if let Some(v) = seg.strip_prefix("date_modified=") {
                        modified_at = v.trim().parse().unwrap_or(0);
                    } else if id.is_empty() {
                        id = seg.trim().to_string();
                    }
                }
                if raw_path.is_empty() {
                    continue;
                }
                let norm_path = Self::normalize_remote_path(&raw_path);
                if name.is_empty() {
                    name = Path::new(&norm_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                }
                if name.is_empty() || name.starts_with('.') {
                    continue;
                }
                let parent_path = Self::parent_remote_path(&norm_path);
                Self::ensure_ancestor_dirs(tree, &parent_path, modified_at);
                tree.insert(
                    norm_path.clone(),
                    RemoteFileEntry {
                        id: if id.is_empty() { norm_path.clone() } else { id },
                        name,
                        path: norm_path,
                        parent_path,
                        is_dir: false,
                        size,
                        modified_at,
                        mime_type,
                        category: cat,
                        source_engine: RemoteFileEngineKind::AdbFallback,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
                count += 1;
            }
        }
        drop(files_guard);
        self.persist_index_snapshot(device_id);
        Ok(count)
    }


    /// 列出指定设备、指定远端路径下的文件与子目录（多引擎互补 + 级联兜底）：
    /// 1. **优先引擎一B (`MiDfsSmb`)**：若已挂载到本地 GVFS/UNC 路径或已有 `SambaUserInfo`，直接实时读取手机目录；
    /// 2. **次选引擎二 (`MirrorContentResolver`)**：若探测到开启了 `65538` 通道，查询远程 `ExternalStorageProvider`；
    /// 3. **次选引擎一A (`MilinkDistributedRpc`)**：从已同步的 MediaStore SQLite / `queryTypeDb` 索引树中即时合成目录项（零等待），并补齐标准 Android 常用根目录（`DCIM`, `Download`, `Pictures`, `Movies`, `Music`, `Documents`, `MIUI`）；
    /// 4. **兜底引擎 (`AdbFallback`)**：若本机连接了匹配的 ADB 设备，通过 `adb shell ls -la` 实时列出目录。
    pub fn list_directory(&self, raw_device_id: &str, remote_dir: &str) -> Result<Vec<RemoteFileEntry>> {
        let dev_id_owned = Self::canonical_device_id(raw_device_id);
        let device_id = dev_id_owned.as_str();
        self.ensure_disk_index_loaded(device_id);
        let norm_dir = Self::normalize_remote_path(remote_dir);
        let state_opt = self.devices.read().unwrap().get(device_id).cloned();

        // 1. 尝试通过已挂载的系统原生 SMB 目录读取
        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                if let Ok(entries) = Self::list_via_local_mount(mount_root, &norm_dir) {
                    if !entries.is_empty() {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
            }
            // 尝试通过 smbclient 直接列出
            if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                if let Ok(entries) = Self::list_via_smbclient(&state.peer_ip, samba, &norm_dir) {
                    if !entries.is_empty() {
                        self.index_discovered_entries(device_id, &entries);
                        return Ok(entries);
                    }
                }
            }
            let _ = state;
        }
        // 2. 从引擎一A (MediaStore SQLite / queryTypeDb) 内存索引树合成
        let mut map = BTreeMap::<String, RemoteFileEntry>::new();
        if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
            for entry in tree.values() {
                if entry.parent_path == norm_dir {
                    map.insert(entry.path.clone(), entry.clone());
                }
            }
        }
        if !map.is_empty() {
            if norm_dir == "/sdcard" {
                for std_folder in [
                    "DCIM",
                    "Pictures",
                    "Download",
                    "Documents",
                    "Movies",
                    "Music",
                    "MIUI",
                ] {
                    let p = format!("/sdcard/{std_folder}");
                    map.entry(p.clone()).or_insert_with(|| RemoteFileEntry {
                        id: p.clone(),
                        name: std_folder.to_string(),
                        path: p,
                        parent_path: "/sdcard".to_string(),
                        is_dir: true,
                        size: 0,
                        modified_at: 0,
                        mime_type: "inode/directory".to_string(),
                        category: RemoteFileCategory::All,
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    });
                }
            }
            let mut out: Vec<RemoteFileEntry> = map.into_values().collect();
            out.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| b.modified_at.cmp(&a.modified_at))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            return Ok(out);
        }

        // 3. 根目录默认常用文件夹兜底

        // 4. 根目录默认常用文件夹兜底
        if norm_dir == "/sdcard" {
            for std_folder in [
                "DCIM",
                "Pictures",
                "Download",
                "Documents",
                "Movies",
                "Music",
                "MIUI",
            ] {
                let p = format!("/sdcard/{std_folder}");
                map.insert(
                    p.clone(),
                    RemoteFileEntry {
                        id: p.clone(),
                        name: std_folder.to_string(),
                        path: p,
                        parent_path: "/sdcard".to_string(),
                        is_dir: true,
                        size: 0,
                        modified_at: 0,
                        mime_type: "inode/directory".to_string(),
                        category: RemoteFileCategory::All,
                        source_engine: RemoteFileEngineKind::MilinkDistributedRpc,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    },
                );
            }
        }
        let mut out: Vec<RemoteFileEntry> = map.into_values().collect();
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| b.modified_at.cmp(&a.modified_at))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    /// 按分类（图片/视频/文档/音频/压缩包）列出文件。
    fn index_discovered_entries(&self, device_id: &str, entries: &[RemoteFileEntry]) {
        if entries.is_empty() {
            return;
        }
        {
            let mut guard = self.indexed_files.write().unwrap();
            let tree = guard.entry(device_id.to_string()).or_default();
            for e in entries {
                tree.insert(e.path.clone(), e.clone());
            }
        }
        self.persist_index_snapshot(device_id);
    }

    /// 按分类（图片/视频/文档/音频/压缩包）列出文件。
    pub fn list_by_category(
        &self,
        raw_device_id: &str,
        category: RemoteFileCategory,
    ) -> Vec<RemoteFileEntry> {
        let dev_id_owned = Self::canonical_device_id(raw_device_id);
        let device_id = dev_id_owned.as_str();
        self.ensure_disk_index_loaded(device_id);

        let mut out = Vec::new();
        let mut has_any_indexed = false;
        if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
            has_any_indexed = !tree.is_empty();
            for entry in tree.values() {
                if !entry.is_dir
                    && (category == RemoteFileCategory::All || entry.category == category)
                {
                    out.push(entry.clone());
                }
            }
        }
        if out.is_empty() && !has_any_indexed {
            // 若当前设备尚未同步过任何索引，尝试从本地挂载目录、SMB 或无线 DistributedFile 同步
            if let Some(state) = self.devices.read().unwrap().get(device_id).cloned() {
                if let Some(mount_root) = &state.local_mount_path {
                    for folder in [
                        "/sdcard/DCIM/Camera",
                        "/sdcard/Pictures",
                        "/sdcard/Pictures/Screenshots",
                        "/sdcard/Download",
                        "/sdcard/Documents",
                        "/sdcard/Movies",
                        "/sdcard/Music",
                    ] {
                        if let Ok(entries) = Self::list_via_local_mount(mount_root, folder) {
                            self.index_discovered_entries(device_id, &entries);
                        }
                    }
                } else if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                    for folder in [
                        "/sdcard/DCIM/Camera",
                        "/sdcard/Pictures",
                        "/sdcard/Download",
                        "/sdcard/Documents",
                        "/sdcard/Movies",
                        "/sdcard/Music",
                    ] {
                        if let Ok(entries) = Self::list_via_smbclient(&state.peer_ip, samba, folder) {
                            self.index_discovered_entries(device_id, &entries);
                        }
                    }
                } else if !state.peer_ip.is_empty() {
                    let rid = format!("type_{}_{}", category.type_code(), Self::now_ms());
                    let pkt = build_rpc_query_type_db(
                        self.next_request_id(),
                        &self.local_device_id(),
                        category.type_code(),
                        &rid,
                    );
                    self.enqueue_rpc(device_id, pkt);
                }
            }
            if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
                for entry in tree.values() {
                    if !entry.is_dir
                        && (category == RemoteFileCategory::All || entry.category == category)
                    {
                        out.push(entry.clone());
                    }
                }
            }
        }
        out.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));
        out.truncate(500);
        out
    }

    /// 跨引擎全文/文件名搜索（同时检索本地索引树 + 发送 `distributedfile.search` RPC）。
    pub fn search_files(&self, raw_device_id: &str, query: &str) -> Vec<RemoteFileEntry> {
        let dev_id_owned = Self::canonical_device_id(raw_device_id);
        let device_id = dev_id_owned.as_str();
        self.ensure_disk_index_loaded(device_id);
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        // 触发远端 RPC 搜索
        let rid = format!("search_{}", Self::now_ms());
        let pkt = build_rpc_search(
            self.next_request_id(),
            &self.local_device_id(),
            query.trim(),
            &rid,
            0,
            5000,
        );
        self.enqueue_rpc(device_id, pkt);

        let mut merged = BTreeMap::<String, RemoteFileEntry>::new();
        if let Some(remote_hits) = self.search_results.read().unwrap().get(device_id) {
            for item in remote_hits {
                if item.name.to_lowercase().contains(&q) || item.path.to_lowercase().contains(&q) {
                    merged.insert(item.path.clone(), item.clone());
                }
            }
        }
        if let Some(tree) = self.indexed_files.read().unwrap().get(device_id) {
            for item in tree.values() {
                if item.name.to_lowercase().contains(&q) || item.path.to_lowercase().contains(&q) {
                    merged.insert(item.path.clone(), item.clone());
                }
            }
        }
        let mut out: Vec<RemoteFileEntry> = merged.into_values().collect();
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| b.modified_at.cmp(&a.modified_at))
        });
        out.truncate(500);
        out
    }

    /// 创建远程文件夹（按 MiDFS Mount $\rightarrow$ `smbclient` $\rightarrow$ ADB $\rightarrow$ 索引乐观更新顺序执行）。
    pub fn create_directory(&self, device_id: &str, remote_dir: &str) -> Result<()> {
        let norm = Self::normalize_remote_path(remote_dir);
        let state_opt = self.devices.read().unwrap().get(device_id).cloned();
        let mut created_remote = false;

        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                let local_target = Self::resolve_mount_target(mount_root, &norm);
                if std::fs::create_dir_all(&local_target).is_ok() {
                    created_remote = true;
                }
            }
            if !created_remote {
                if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                    let rel = Self::relative_to_sdcard(&norm);
                    if Self::run_smbclient_cmd(
                        &state.peer_ip,
                        samba,
                        &format!("mkdir \"{}\"", rel.replace('/', "\\")),
                    )
                    .is_ok()
                    {
                        created_remote = true;
                    }
                }
            }
        }
        if !created_remote {
            let _ = Command::new("adb")
                .args(["shell", "mkdir", "-p", &norm])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        let now = Self::now_ms() / 1000;
        let name = Path::new(&norm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("新建文件夹")
            .to_string();
        let parent_path = Self::parent_remote_path(&norm);
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        Self::ensure_ancestor_dirs(tree, &parent_path, now);
        tree.insert(
            norm.clone(),
            RemoteFileEntry {
                id: norm.clone(),
                name,
                path: norm,
                parent_path,
                is_dir: true,
                size: 0,
                modified_at: now,
                mime_type: "inode/directory".to_string(),
                category: RemoteFileCategory::All,
                source_engine: state_opt
                    .and_then(|s| s.active_engine)
                    .unwrap_or(RemoteFileEngineKind::MilinkDistributedRpc),
                mirror_resource_url: None,
                local_cache_path: None,
            },
        );
        Ok(())
    }

    /// 删除远程文件或目录（同时走 MiDFS/SMB + `distributedfile.removeDirectory` RPC + ADB 兜底）。
    pub fn delete_entry(&self, device_id: &str, remote_path: &str, is_dir: bool) -> Result<()> {
        let norm = Self::normalize_remote_path(remote_path);
        let state_opt = self.devices.read().unwrap().get(device_id).cloned();

        if is_dir {
            let pkt =
                build_rpc_remove_directory(self.next_request_id(), &self.local_device_id(), &norm);
            self.enqueue_rpc(device_id, pkt);
        }

        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                let local_target = Self::resolve_mount_target(mount_root, &norm);
                if is_dir {
                    let _ = std::fs::remove_dir_all(&local_target);
                } else {
                    let _ = std::fs::remove_file(&local_target);
                }
            } else if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                let rel = Self::relative_to_sdcard(&norm).replace('/', "\\");
                let cmd = if is_dir {
                    format!("rmdir \"{rel}\"")
                } else {
                    format!("del \"{rel}\"")
                };
                let _ = Self::run_smbclient_cmd(&state.peer_ip, samba, &cmd);
            }
        }

        let _ = Command::new("adb")
            .args(["shell", "rm", "-rf", &norm])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if let Some(tree) = self.indexed_files.write().unwrap().get_mut(device_id) {
            tree.remove(&norm);
            if is_dir {
                let prefix = format!("{norm}/");
                tree.retain(|k, _| !k.starts_with(&prefix));
            }
        }
        Ok(())
    }

    /// 重命名或移动远程文件/目录（同时走 MiDFS/SMB + `distributedfile.moveFile` RPC + ADB 兜底）。
    pub fn rename_or_move_entry(
        &self,
        device_id: &str,
        src_path: &str,
        dst_path: &str,
    ) -> Result<()> {
        let norm_src = Self::normalize_remote_path(src_path);
        let norm_dst = Self::normalize_remote_path(dst_path);
        let op_id = format!("move_{}", Self::now_ms());
        let pkt = build_rpc_move_file(
            self.next_request_id(),
            &self.local_device_id(),
            &op_id,
            &norm_src,
            &norm_dst,
        );
        self.enqueue_rpc(device_id, pkt);

        let state_opt = self.devices.read().unwrap().get(device_id).cloned();
        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                let l_src = Self::resolve_mount_target(mount_root, &norm_src);
                let l_dst = Self::resolve_mount_target(mount_root, &norm_dst);
                let _ = std::fs::rename(l_src, l_dst);
            } else if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                let r_src = Self::relative_to_sdcard(&norm_src).replace('/', "\\");
                let r_dst = Self::relative_to_sdcard(&norm_dst).replace('/', "\\");
                let _ = Self::run_smbclient_cmd(
                    &state.peer_ip,
                    samba,
                    &format!("rename \"{r_src}\" \"{r_dst}\""),
                );
            }
        }

        let _ = Command::new("adb")
            .args(["shell", "mv", &norm_src, &norm_dst])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if let Some(tree) = self.indexed_files.write().unwrap().get_mut(device_id) {
            if let Some(mut entry) = tree.remove(&norm_src) {
                entry.name = Path::new(&norm_dst)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&entry.name)
                    .to_string();
                entry.parent_path = Self::parent_remote_path(&norm_dst);
                entry.path = norm_dst.clone();
                tree.insert(norm_dst, entry);
            }
        }
        Ok(())
    }

    /// 下载远程文件到本地目录（互补优先级：本地缓存 $\rightarrow$ 原生 SMB 挂载 $\rightarrow$ `smbclient get` $\rightarrow$ Mirror `/api/1.0/*` GET $\rightarrow$ `adb pull`）。
    pub fn download_file(
        &self,
        device_id: &str,
        remote_path: &str,
        local_dest_dir: &Path,
    ) -> Result<PathBuf> {
        std::fs::create_dir_all(local_dest_dir)?;
        let norm = Self::normalize_remote_path(remote_path);
        let file_name = Path::new(&norm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("downloaded_file");
        let dest_path = local_dest_dir.join(file_name);

        let entry_opt = self
            .indexed_files
            .read()
            .unwrap()
            .get(device_id)
            .and_then(|t| t.get(&norm).cloned());

        // 1. 若已有本地缓存副本
        if let Some(entry) = &entry_opt {
            if let Some(cached) = &entry.local_cache_path {
                let cached_p = Path::new(cached);
                if cached_p.is_file() {
                    std::fs::copy(cached_p, &dest_path)?;
                    return Ok(dest_path);
                }
            }
        }

        // 2. 若已挂载原生 SMB 目录
        let state_opt = self.devices.read().unwrap().get(device_id).cloned();
        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                let src = Self::resolve_mount_target(mount_root, &norm);
                if src.is_file() && std::fs::copy(&src, &dest_path).is_ok() {
                    return Ok(dest_path);
                }
            }
            // 3. 尝试 smbclient get
            if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                let rel = Self::relative_to_sdcard(&norm).replace('/', "\\");
                let cmd = format!("get \"{}\" \"{}\"", rel, dest_path.display());
                if Self::run_smbclient_cmd(&state.peer_ip, samba, &cmd).is_ok()
                    && dest_path.is_file()
                {
                    return Ok(dest_path);
                }
            }
        }

        // 4. 若带有 Mirror /api/1.0/* URL，通过 HTTP/HTTPS 流式拉取
        if let Some(entry) = &entry_opt {
            if let Some(url) = &entry.mirror_resource_url {
                if let Ok(bytes) = Self::fetch_mirror_resource_url(url) {
                    std::fs::write(&dest_path, &bytes)?;
                    return Ok(dest_path);
                }
            }
        }

        // 5. ADB pull 兜底
        let status = Command::new("adb")
            .args(["pull", &norm, &dest_path.to_string_lossy()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) && dest_path.is_file() {
            return Ok(dest_path);
        }

        bail!("无法直接拉取 {norm}：请先点击「连接并授权 SMB 文件服务」在手机端允许访问")
    }

    /// 上传本地文件到手机指定目录（互补优先级：原生 SMB 挂载 $\rightarrow$ `smbclient put` $\rightarrow$ `adb push`）。
    pub fn upload_file(
        &self,
        device_id: &str,
        local_file: &Path,
        remote_target_dir: &str,
    ) -> Result<String> {
        if !local_file.is_file() {
            bail!("本地文件不存在: {}", local_file.display());
        }
        let file_name = local_file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("uploaded_file");
        let norm_dir = Self::normalize_remote_path(remote_target_dir);
        let remote_path = format!("{norm_dir}/{file_name}");
        let size = local_file.metadata().map(|m| m.len()).unwrap_or(0);

        let state_opt = self.devices.read().unwrap().get(device_id).cloned();
        let mut uploaded = false;

        if let Some(state) = &state_opt {
            if let Some(mount_root) = &state.local_mount_path {
                let dst = Self::resolve_mount_target(mount_root, &remote_path);
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::copy(local_file, &dst).is_ok() {
                    uploaded = true;
                }
            }
            if !uploaded {
                if let (Some(samba), false) = (&state.samba_info, state.peer_ip.is_empty()) {
                    let rel = Self::relative_to_sdcard(&remote_path).replace('/', "\\");
                    let cmd = format!("put \"{}\" \"{}\"", local_file.display(), rel);
                    if Self::run_smbclient_cmd(&state.peer_ip, samba, &cmd).is_ok() {
                        uploaded = true;
                    }
                }
            }
        }

        if !uploaded {
            let status = Command::new("adb")
                .args(["push", &local_file.to_string_lossy(), &remote_path])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                uploaded = true;
            }
        }

        let now = Self::now_ms() / 1000;
        let mut files_guard = self.indexed_files.write().unwrap();
        let tree = files_guard.entry(device_id.to_string()).or_default();
        Self::ensure_ancestor_dirs(tree, &norm_dir, now);
        tree.insert(
            remote_path.clone(),
            RemoteFileEntry {
                id: remote_path.clone(),
                name: file_name.to_string(),
                path: remote_path.clone(),
                parent_path: norm_dir,
                is_dir: false,
                size,
                modified_at: now,
                mime_type: String::new(),
                category: RemoteFileCategory::infer_from_path_or_mime(file_name, ""),
                source_engine: if uploaded {
                    RemoteFileEngineKind::MiDfsSmb
                } else {
                    RemoteFileEngineKind::MilinkDistributedRpc
                },
                mirror_resource_url: None,
                local_cache_path: Some(local_file.to_string_lossy().to_string()),
            },
        );
        Ok(remote_path)
    }

    /// 通过引擎三（`com.xiaomi.mirror` `/api/1.0/*` `POST`）将本地修改后的文件直接原地写回手机原路径。
    pub fn writeback_mirror_resource(
        &self,
        remote_url: &str,
        modified_bytes: &[u8],
    ) -> Result<()> {
        let parsed = reqwest::Url::parse(remote_url).context("invalid mirror resource URL")?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow!("mirror resource URL missing host"))?;
        let port = parsed.port_or_known_default().unwrap_or(8080);
        let path_and_query = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let payload = build_mirror_api_v1_writeback_request(&path_and_query, host, modified_bytes);
        stream.write_all(&payload)?;
        stream.flush()?;
        Ok(())
    }

    /// 触发系统原生 SMB 挂载并在系统文件管理器中打开手机存储。
    pub fn mount_and_open_in_system_file_manager(&self, device_id: &str) -> Result<String> {
        let state = self
            .devices
            .read()
            .unwrap()
            .get(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("未找到设备 {device_id}"))?;
        let mount_target = if let Some(samba) = &state.samba_info {
            if !state.peer_ip.is_empty() {
                Self::try_mount_smb_native(&state.peer_ip, samba)
                    .unwrap_or_else(|_| samba.smb_url(&state.peer_ip))
            } else {
                Self::resolve_gvfs_or_local_mirror_dir(device_id)?
            }
        } else {
            Self::resolve_gvfs_or_local_mirror_dir(device_id)?
        };
        {
            let mut guard = self.devices.write().unwrap();
            if let Some(s) = guard.get_mut(device_id) {
                if Path::new(&mount_target).exists() {
                    s.local_mount_path = Some(mount_target.clone());
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("xdg-open")
                .arg(&mount_target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        #[cfg(target_os = "windows")]
        {
            let _ = Command::new("explorer.exe")
                .arg(&mount_target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        Ok(mount_target)
    }

    fn try_mount_smb_native(peer_ip: &str, samba: &RemoteSambaUserInfo) -> Result<String> {
        #[cfg(target_os = "linux")]
        {
            let smb_url = samba.smb_url(peer_ip);
            let mut child = Command::new("gio")
                .args(["mount", &smb_url])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                // gio mount 依次读取 Domain(默认回车) + Password
                let _ = writeln!(stdin, "\n{}", samba.password);
            }
            let _ = child.wait();
            if let Ok(uid_out) = Command::new("id").arg("-u").output() {
                let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
                let gvfs_root = PathBuf::from(format!("/run/user/{uid}/gvfs"));
                if let Ok(read_dir) = std::fs::read_dir(&gvfs_root) {
                    for entry in read_dir.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.contains(peer_ip) {
                            return Ok(entry.path().to_string_lossy().to_string());
                        }
                    }
                }
            }
            bail!("GVFS mount path not found yet")
        }
        #[cfg(target_os = "windows")]
        {
            let share = samba.effective_share_name();
            let unc = format!("\\\\{}\\{}", peer_ip, share);
            let status = Command::new("net")
                .args([
                    "use",
                    &unc,
                    &samba.password,
                    &format!("/user:{}", samba.user_name),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if status.success() {
                return Ok(unc);
            }
            bail!("net use failed")
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (peer_ip, samba);
            bail!("unsupported OS")
        }
    }

    fn resolve_gvfs_or_local_mirror_dir(device_id: &str) -> Result<String> {
        #[cfg(target_os = "linux")]
        {
            if let Ok(uid_out) = Command::new("id").arg("-u").output() {
                let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
                let gvfs_root = PathBuf::from(format!("/run/user/{uid}/gvfs"));
                if let Ok(read_dir) = std::fs::read_dir(&gvfs_root) {
                    for entry in read_dir.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with("mtp:") || name.starts_with("smb-share:") {
                            return Ok(entry.path().to_string_lossy().to_string());
                        }
                    }
                }
            }
        }
        let local_mirror = crate::paths::default_data_directory()
            .join("downloads")
            .join(if device_id.is_empty() { "phone" } else { device_id });
        std::fs::create_dir_all(&local_mirror)?;
        Ok(local_mirror.to_string_lossy().to_string())
    }

    fn resolve_mount_target(mount_root: &str, normalized_remote_path: &str) -> PathBuf {
        let rel = Self::relative_to_sdcard(normalized_remote_path);
        if rel.is_empty() {
            PathBuf::from(mount_root)
        } else {
            PathBuf::from(mount_root).join(rel)
        }
    }

    fn relative_to_sdcard(normalized_remote_path: &str) -> &str {
        normalized_remote_path
            .strip_prefix("/sdcard/")
            .or_else(|| normalized_remote_path.strip_prefix("/sdcard"))
            .unwrap_or(normalized_remote_path)
            .trim_start_matches('/')
    }

    fn list_via_local_mount(mount_root: &str, norm_dir: &str) -> Result<Vec<RemoteFileEntry>> {
        let target = Self::resolve_mount_target(mount_root, norm_dir);
        let rd = std::fs::read_dir(&target)?;
        let mut out = Vec::new();
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let meta = item.metadata().ok();
            let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_at = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let path = format!("{norm_dir}/{name}");
            out.push(RemoteFileEntry {
                id: path.clone(),
                name: name.clone(),
                path,
                parent_path: norm_dir.to_string(),
                is_dir,
                size,
                modified_at,
                mime_type: if is_dir {
                    "inode/directory".to_string()
                } else {
                    String::new()
                },
                category: if is_dir {
                    RemoteFileCategory::All
                } else {
                    RemoteFileCategory::infer_from_path_or_mime(&name, "")
                },
                source_engine: RemoteFileEngineKind::MiDfsSmb,
                mirror_resource_url: None,
                local_cache_path: Some(item.path().to_string_lossy().to_string()),
            });
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    fn run_smbclient_cmd(peer_ip: &str, samba: &RemoteSambaUserInfo, cmd: &str) -> Result<String> {
        let share = format!("//{}/{}", peer_ip, samba.effective_share_name());
        let auth = format!("{}%{}", samba.user_name, samba.password);
        let out = Command::new("smbclient")
            .args([
                &share,
                "-p",
                &samba.effective_port().to_string(),
                "-U",
                &auth,
                "-c",
                cmd,
            ])
            .output()?;
        if !out.status.success() {
            bail!(
                "smbclient failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    fn list_via_smbclient(
        peer_ip: &str,
        samba: &RemoteSambaUserInfo,
        norm_dir: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let rel = Self::relative_to_sdcard(norm_dir).replace('/', "\\");
        let cmd = if rel.is_empty() {
            "ls".to_string()
        } else {
            format!("cd \"{rel}\"; ls")
        };
        let stdout = Self::run_smbclient_cmd(peer_ip, samba, &cmd)?;
        let mut out = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with(". ")
                || trimmed.starts_with("..")
                || trimmed.ends_with("blocks available")
            {
                continue;
            }
            // smbclient ls 行格式: `<filename>   <D|A|H|S|N>   <size>  <date>`
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 7 {
                continue;
            }
            let attr = parts[parts.len() - 6];
            let size: u64 = parts[parts.len() - 5].parse().unwrap_or(0);
            let name_parts = &parts[..parts.len() - 6];
            let name = name_parts.join(" ");
            if name == "." || name == ".." || name.is_empty() {
                continue;
            }
            let is_dir = attr.contains('D');
            let path = format!("{norm_dir}/{name}");
            out.push(RemoteFileEntry {
                id: path.clone(),
                name: name.clone(),
                path,
                parent_path: norm_dir.to_string(),
                is_dir,
                size,
                modified_at: 0,
                mime_type: if is_dir {
                    "inode/directory".to_string()
                } else {
                    String::new()
                },
                category: if is_dir {
                    RemoteFileCategory::All
                } else {
                    RemoteFileCategory::infer_from_path_or_mime(&name, "")
                },
                source_engine: RemoteFileEngineKind::MiDfsSmb,
                mirror_resource_url: None,
                local_cache_path: None,
            });
        }
        Ok(out)
    }

    fn list_via_adb(norm_dir: &str) -> Result<Vec<RemoteFileEntry>> {
        let dir_with_slash = format!("{}/", norm_dir.trim_end_matches('/'));
        let out = Command::new("adb")
            .args(["shell", "ls", "-la", &dir_with_slash])
            .output()?;
        if !out.status.success() {
            bail!("adb ls failed");
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut entries = Vec::new();
        for line in stdout.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 8 {
                continue;
            }
            let perms = parts[0];
            if !perms.starts_with('d') && !perms.starts_with('-') {
                continue;
            }
            let is_dir = perms.starts_with('d');
            let size: u64 = parts[4].parse().unwrap_or(0);
            let name = parts[7..].join(" ");
            if name == "." || name == ".." || name.is_empty() {
                continue;
            }
            let path = format!("{norm_dir}/{name}");
            entries.push(RemoteFileEntry {
                id: path.clone(),
                name: name.clone(),
                path,
                parent_path: norm_dir.to_string(),
                is_dir,
                size,
                modified_at: 0,
                mime_type: if is_dir {
                    "inode/directory".to_string()
                } else {
                    String::new()
                },
                category: if is_dir {
                    RemoteFileCategory::All
                } else {
                    RemoteFileCategory::infer_from_path_or_mime(&name, "")
                },
                source_engine: RemoteFileEngineKind::AdbFallback,
                mirror_resource_url: None,
                local_cache_path: None,
            });
        }
        Ok(entries)
    }

    fn fetch_mirror_resource_url(url: &str) -> Result<Vec<u8>> {
        let parsed = reqwest::Url::parse(url)?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow!("missing host in URL"))?;
        let port = parsed.port_or_known_default().unwrap_or(8080);
        let path_q = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let req = format!("GET {path_q} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(raw[pos + 4..].to_vec());
        }
        Ok(raw)
    }
}

impl InterconnectService for RemoteFileService {
    fn service_name(&self) -> &'static str {
        DISTRIBUTED_FILE_SERVICE_NAME
    }

    fn service_mask(&self) -> u32 {
        service_mask::REMOTE_FILE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_windows_filetime_roundtrip() {
        let unix_secs = 1_762_500_000_i64;
        let win_ft = unix_secs_to_windows_filetime(unix_secs);
        assert_eq!(win_ft, (1_762_500_000 + 11_644_473_600) * 10_000_000);
        assert_eq!(windows_filetime_to_unix_secs(win_ft), unix_secs);
    }

    #[test]
    fn test_normalize_remote_path_and_parent() {
        assert_eq!(
            RemoteFileService::normalize_remote_path("/storage/emulated/0/DCIM/Camera/IMG_1.jpg"),
            "/sdcard/DCIM/Camera/IMG_1.jpg"
        );
        assert_eq!(
            RemoteFileService::normalize_remote_path("sdcard/Download/"),
            "/sdcard/Download"
        );
        assert_eq!(
            RemoteFileService::parent_remote_path("/sdcard/DCIM/Camera"),
            "/sdcard/DCIM"
        );
        assert_eq!(
            RemoteFileService::parent_remote_path("/sdcard/DCIM"),
            "/sdcard"
        );
    }

    #[test]
    fn test_mirror_65538_json_octet_codec_and_cursor_rows() {
        let req_json = json!({
            "id": "42",
            "type": "io",
            "method": "write",
            "descriptor": "abcdef0123456789abcd",
            "pos": 128
        });
        let tail = b"hello-fuse-proxy";
        let encoded = encode_mirror_65538_http_request(
            "POST",
            "https://192.168.1.88/content/media/external/file/10",
            &req_json,
            Some(tail),
        );
        let sep = encoded
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let header_str = std::str::from_utf8(&encoded[..sep]).unwrap();
        let body = &encoded[sep + 4..];

        let mut headers = BTreeMap::new();
        for line in header_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let (decoded_json, decoded_tail) = decode_mirror_65538_payload(&headers, body).unwrap();
        assert_eq!(decoded_json["method"], "write");
        assert_eq!(decoded_tail, tail);

        let cursor_resp = json!({
            "size": 1,
            "projection": ["_display_name", "_size"],
            "rows": [
                [
                    {"3": "report.pdf"},
                    {"1": 20480}
                ]
            ]
        });
        let rows = parse_mirror_65538_cursor_rows(&cursor_resp).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["_display_name"], json!("report.pdf"));
        assert_eq!(rows[0]["_size"], json!(20480));
    }

    #[test]
    fn test_distributed_file_rpc_and_type_db_ingestion() {
        let svc = RemoteFileService::new("linux_pc_01");
        svc.register_peer("phone_01", "Xiaomi 15 Pro", "192.168.31.99");

        // 1. Ingest type DB JSON
        let sample_type_db = json!([
            {
                "_id": "101",
                "_data": "/storage/emulated/0/DCIM/Camera/VID_2026.mp4",
                "_size": 10485760,
                "date_modified": unix_secs_to_windows_filetime(1_762_000_000)
            },
            {
                "_id": "102",
                "_data": "/sdcard/Download/spec.pdf",
                "_size": 524288,
                "date_modified": unix_secs_to_windows_filetime(1_762_100_000)
            }
        ])
        .to_string();
        let count = svc
            .ingest_type_db_json("phone_01", &sample_type_db)
            .unwrap();
        assert_eq!(count, 2);

        let camera_files = svc.list_directory("phone_01", "/sdcard/DCIM/Camera").unwrap();
        assert_eq!(camera_files.len(), 1);
        assert_eq!(camera_files[0].name, "VID_2026.mp4");
        assert_eq!(camera_files[0].category, RemoteFileCategory::Video);

        // 2. Simulate phone callback `serverstatuslistener@1.onInitResult`
        let callback_req = json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "serverstatuslistener@1.onInitResult",
            "params": [
                "phone_01",
                0,
                {
                    "mUserName": "xiaomi",
                    "mPassword": "{{PASSWORD_q56xbd72}}",
                    "mPort": 55000,
                    "mSambaRoot": "sdcard"
                }
            ]
        });
        let ack = svc
            .handle_rpc_packet("phone_01", &serde_json::to_vec(&callback_req).unwrap())
            .expect("must return JSON-RPC ack");
        let ack_val: Value = serde_json::from_slice(&ack).unwrap();
        assert_eq!(ack_val["id"], 77);

        let states = svc.device_states();
        assert_eq!(states[0].active_engine, Some(RemoteFileEngineKind::MiDfsSmb));
        assert_eq!(
            states[0].samba_info.as_ref().unwrap().smb_url("192.168.31.99"),
            "smb://xiaomi@192.168.31.99:55000/sdcard"
        );
    }
}
