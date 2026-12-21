//! Legacy PC MiShare HTTP API (`/api/1.0/*`) and the netty push endpoints
//! (`/download`, `/thumbnail`, `/websocket`).
//!
//! Recovered from `com.miui.mishare.connectivity`:
//! * `pc/send/b.java` — `fileinfo`(1), `file`(2), `report`(3),
//!   `taskcomplete`(4), `fileverify`(5). Every request needs `user` + `task`
//!   query parameters that match the active task, otherwise
//!   `NOT_FOUND_TASK(3)`. `file` additionally needs `id`.
//! * `p079n1.a` status codes (`{"status": n, "data": {"reason": …}}`).
//! * `pc/model/{a,b,d,e,g}.java` — response envelope `{status, data}`,
//!   `fileinfo` payload `{version:"1", data:[{name,size,id,md5,type,path}]}`,
//!   `taskcomplete` payload `{action, nexttaskid, nexttaskfilecnt}`.
//! * `D1/l.java` — netty `/download?taskId=…`, `/thumbnail?taskId=…`
//!   (`application/octet-stream`) and `/websocket` progress frames
//!   (`{status, taskId, type, …}`, type 2 = error, 3 = cancel).
//!
//! The WebSocket frame types 0/1/4 for start/progress/finish are inferred from
//! the surrounding JSON builders; the two error types are explicit in the
//! decompiled handler.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;
use tokio::io::AsyncWriteExt;

/// `p079n1.a` status values.
pub mod status {
    pub const NO_ERROR: i32 = 0;
    pub const HTTP_METHOD_ERROR: i32 = 1;
    pub const LACK_NECESSARY_INFO: i32 = 2;
    pub const NOT_FOUND_TASK: i32 = 3;
    pub const PERMISSION_DENY: i32 = 4;
    pub const FILE_ERROR: i32 = 5;
    pub const FILE_NOT_EXIST: i32 = 6;
    pub const SERVER_FILE_ERROR: i32 = 7;
    pub const USER_CANCELED: i32 = 8;
    pub const FILE_VERIFY_FAIL: i32 = 9;
}

/// `report` action codes (`pc/send/g.java:518-538`, `pc/receive/d.java:145, 252, 376, 423, 579`).
pub mod report_action {
    pub const RECEIVER_CANCELED: i32 = 2;
    pub const FILE_START: i32 = 3;
    pub const PROGRESS: i32 = 4;
    pub const FILE_DONE: i32 = 5;
    pub const INSUFFICIENT_STORAGE: i32 = 8;
}

/// `g.java` transfer state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    #[cfg(target_os = "linux")]
    Pending,
    MetaGot,
    Downloading,
    Completed,
    Canceled,
}

/// One file advertised in the `fileinfo` response (`pc/model/a.java`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PcFileEntry {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub md5: String,
    #[serde(default, rename = "type")]
    pub file_type: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Local path backing `id`; not serialized to peers.
    #[serde(skip)]
    pub local_path: Option<PathBuf>,
    /// MIME used as the `/api/1.0/file` content type.
    #[serde(skip)]
    pub mime_type: String,
}

/// Response envelope (`pc/model/e.java`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcEnvelope<T> {
    pub status: i32,
    pub data: T,
}

/// Error payload (`pc/model/f.java`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcErrorData {
    pub reason: String,
}

/// `fileinfo` response (`pc/model/g.java` extends `e<List<a>>`, so `status`,
/// `version` and `data` are siblings).
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcFileInfoEnvelope {
    pub status: i32,
    pub version: String,
    pub data: Vec<PcFileEntry>,
}

/// `taskcomplete` payload (`pc/model/d.java`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcCompleteData {
    pub action: i32,
    pub nexttaskid: String,
    pub nexttaskfilecnt: i32,
}

/// `report`/`fileverify` request body (`pc/model/b.java`).
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct PcReportBody {
    #[serde(default)]
    pub md5: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub code: i32,
    #[serde(default)]
    pub cur: i64,
    #[serde(default)]
    pub total: i64,
}

/// Request envelope (`pc/send/g.java` parses every POST body as
/// `model.e<T>`: `{status, data}`).
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct PcRequestEnvelope<T> {
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub data: Option<T>,
}

/// One active PC push task (`pc/send/g.java`).
#[derive(Debug, Clone)]
pub struct PcTask {
    pub task_id: String,
    pub user: String,
    pub files: Vec<PcFileEntry>,
    pub state: TaskState,
    /// Per-file progress reported by the receiver (`cur`, `total`).
    pub progress: HashMap<String, (i64, i64)>,
    /// `senderId`/`senderName` echoed in the `sendRequest` action.
    pub sender_id: String,
    pub sender_name: String,
    /// Optional thumbnail advertised with `sendRequest` (`k.b(taskId)`).
    pub thumbnail: Vec<u8>,
    pub thumbnail_width: i32,
    pub thumbnail_height: i32,
}

impl PcTask {
#[cfg(target_os = "linux")]
    pub fn new(task_id: impl Into<String>, user: impl Into<String>, files: Vec<PcFileEntry>) -> Self {
        Self {
            task_id: task_id.into(),
            user: user.into(),
            files,
            state: TaskState::Pending,
            progress: HashMap::new(),
            sender_id: String::new(),
            sender_name: String::new(),
            thumbnail: Vec::new(),
            thumbnail_width: 0,
            thumbnail_height: 0,
        }
    }

    pub fn file(&self, id: &str) -> Option<&PcFileEntry> {
        self.files.iter().find(|file| file.id == id)
    }

    /// `TaskSession` total bytes.
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

/// Single-task registry matching `b.java`'s `f12713a` field.
#[derive(Debug, Default)]
pub struct PcTaskRegistry {
    task: Option<PcTask>,
}

impl PcTaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn task(&self) -> Option<&PcTask> {
        self.task.as_ref()
    }

    pub fn task_mut(&mut self) -> Option<&mut PcTask> {
        self.task.as_mut()
    }

#[cfg(target_os = "linux")]
    pub fn finish(&mut self, state: TaskState) -> Option<PcTask> {
        let mut task = self.task.take()?;
        task.state = state;
        Some(task)
    }

}

/// Parsed HTTP request from a raw TCP stream.
#[derive(Debug, Clone, Default)]
pub struct PcHttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl PcHttpRequest {
    pub fn query_param(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    /// Parse one request from `buffer`. Returns the request plus the number of
    /// bytes consumed so a keep-alive loop can continue.
    pub fn parse(buffer: &[u8]) -> anyhow::Result<(Self, usize)> {
        let header_end = find_subslice(buffer, b"\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("truncated HTTP header"))?;
        let header_bytes = &buffer[..header_end];
        let header_text = std::str::from_utf8(header_bytes)
            .context("HTTP header is not valid UTF-8")?;
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or("/").to_owned();
        if method.is_empty() {
            bail!("missing HTTP method");
        }
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path.to_owned(), parse_query(query)),
            None => (target, HashMap::new()),
        };
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(
                    name.trim().to_ascii_lowercase(),
                    value.trim().to_owned(),
                );
            }
        }
        let content_length: usize = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        if buffer.len() < body_start + content_length {
            bail!("truncated HTTP body");
        }
        let body = buffer[body_start..body_start + content_length].to_vec();
        Ok((
            Self {
                method,
                path,
                query,
                headers,
                body,
            },
            body_start + content_length,
        ))
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (
                percent_decode(key),
                percent_decode(value),
            ),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    None => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// HTTP response produced by the PC router.
pub enum PcHttpResponse {
    Json {
        status: i32,
        body: Vec<u8>,
    },
    /// Body streamed from disk (`/api/1.0/file`, `/download`).
    File {
        path: PathBuf,
        mime_type: String,
        file_name: String,
    },
    /// Raw octet-stream body (thumbnails).
    Bytes {
        content_type: String,
        body: Vec<u8>,
    },
}

impl PcHttpResponse {
    pub fn json<T: serde::Serialize>(status: i32, data: T) -> Self {
        let body = serde_json::to_vec(&PcEnvelope { status, data }).unwrap_or_default();
        Self::Json { status, body }
    }

    pub fn error(code: i32) -> Self {
        Self::json(code, PcErrorData { reason: reason_for(code).to_owned() })
    }
}

fn reason_for(code: i32) -> &'static str {
    match code {
        status::HTTP_METHOD_ERROR => "HTTP method error",
        status::LACK_NECESSARY_INFO => "lack necessary info",
        status::NOT_FOUND_TASK => "user or task wrong",
        status::PERMISSION_DENY => "permission deny",
        status::FILE_ERROR => "server error,file opened",
        status::FILE_NOT_EXIST => "server error,file not exist",
        status::SERVER_FILE_ERROR => "server error,file operate fail",
        status::USER_CANCELED => "user canceled",
        status::FILE_VERIFY_FAIL => "md5 verify fail",
        _ => "",
    }
}

/// Minimal HTTP server response writer.
pub async fn write_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    response: PcHttpResponse,
) -> anyhow::Result<()> {
    match response {
        PcHttpResponse::Json { status, body } => {
            let code = match status {
                status::NO_ERROR | status::FILE_VERIFY_FAIL => "200 OK",
                status::LACK_NECESSARY_INFO
                | status::HTTP_METHOD_ERROR
                | status::PERMISSION_DENY => "400 Bad Request",
                status::NOT_FOUND_TASK
                | status::FILE_NOT_EXIST
                | status::USER_CANCELED => "404 Not Found",
                _ => "500 Internal Server Error",
            };
            let head = format!(
                "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            writer.write_all(head.as_bytes()).await?;
            writer.write_all(&body).await?;
        }
        PcHttpResponse::File {
            path,
            mime_type,
            file_name,
        } => {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("read {}", path.display()))?;
            let safe_name = file_name.replace(['\r', '\n', '"'], "_");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime_type}\r\nContent-Length: {}\r\ncontent-disposition: attachment;filename={safe_name}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            writer.write_all(head.as_bytes()).await?;
            writer.write_all(&bytes).await?;
        }
        PcHttpResponse::Bytes {
            content_type,
            body,
        } => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            writer.write_all(head.as_bytes()).await?;
            writer.write_all(&body).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}

/// Route a PC push request. `thumbnails` maps `task_id` to thumbnail bytes
/// (`D1/l.java` `/thumbnail`).
pub fn route(
    request: &PcHttpRequest,
    tasks: &mut PcTaskRegistry,
    thumbnails: &HashMap<String, Vec<u8>>,
) -> PcHttpResponse {
    match request.path.as_str() {
        "/api/1.0/fileinfo" => api_fileinfo(request, tasks),
        "/api/1.0/file" => api_file(request, tasks),
        "/api/1.0/report" => api_report(request, tasks),
        "/api/1.0/taskcomplete" => api_taskcomplete(request, tasks),
        "/api/1.0/fileverify" => api_fileverify(request, tasks),
        "/download" => netty_download(request, tasks),
        "/thumbnail" => netty_thumbnail(request, thumbnails),
        _ => PcHttpResponse::error(status::LACK_NECESSARY_INFO),
    }
}

fn require_task_mut<'a>(
    request: &PcHttpRequest,
    tasks: &'a mut PcTaskRegistry,
) -> Result<&'a mut PcTask, PcHttpResponse> {
    let (Some(user), Some(task)) = (
        request.query_param("user"),
        request.query_param("task"),
    ) else {
        return Err(PcHttpResponse::error(status::NOT_FOUND_TASK));
    };
    let task_id = task.to_owned();
    let user = user.to_owned();
    let matches = tasks
        .task()
        .map(|active| active.task_id == task_id && active.user == user)
        .unwrap_or(false);
    if !matches {
        return Err(PcHttpResponse::error(status::NOT_FOUND_TASK));
    }
    Ok(tasks.task_mut().expect("matched task exists"))
}

fn api_fileinfo(request: &PcHttpRequest, tasks: &mut PcTaskRegistry) -> PcHttpResponse {
    if request.method != "GET" {
        return PcHttpResponse::error(status::HTTP_METHOD_ERROR);
    }
    let task = match require_task_mut(request, tasks) {
        Ok(task) => task,
        Err(response) => return response,
    };
    if task.files.is_empty() {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    }
    task.state = TaskState::MetaGot;
    let body = serde_json::to_vec(&PcFileInfoEnvelope {
        status: status::NO_ERROR,
        version: "1".to_owned(),
        data: task
            .files
            .iter()
            .map(|file| PcFileEntry {
                local_path: None,
                ..file.clone()
            })
            .collect(),
    })
    .unwrap_or_default();
    PcHttpResponse::Json {
        status: status::NO_ERROR,
        body,
    }
}

fn api_file(request: &PcHttpRequest, tasks: &mut PcTaskRegistry) -> PcHttpResponse {
    if request.method != "GET" {
        return PcHttpResponse::error(status::HTTP_METHOD_ERROR);
    }
    let Some(id) = request.query_param("id") else {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    };
    let task = match require_task_mut(request, tasks) {
        Ok(task) => task,
        Err(response) => return response,
    };
    if matches!(task.state, TaskState::Canceled) {
        return PcHttpResponse::error(status::USER_CANCELED);
    }
    let Some(file) = task.file(id) else {
        return PcHttpResponse::error(status::FILE_NOT_EXIST);
    };
    let Some(path) = file.local_path.clone() else {
        return PcHttpResponse::error(status::FILE_NOT_EXIST);
    };
    if !path.exists() {
        return PcHttpResponse::error(status::FILE_NOT_EXIST);
    }
    let mime_type = if file.mime_type.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        file.mime_type.clone()
    };
    let file_name = file.name.clone();
    task.state = TaskState::Downloading;
    PcHttpResponse::File {
        path,
        mime_type,
        file_name,
    }
}

fn api_report(request: &PcHttpRequest, tasks: &mut PcTaskRegistry) -> PcHttpResponse {
    if request.method != "POST" {
        return PcHttpResponse::error(status::HTTP_METHOD_ERROR);
    }
    let envelope: PcRequestEnvelope<PcReportBody> = match serde_json::from_slice(&request.body) {
        Ok(envelope) => envelope,
        Err(_) => return PcHttpResponse::error(status::LACK_NECESSARY_INFO),
    };
    let Some(body) = envelope.data else {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    };
    let task = match require_task_mut(request, tasks) {
        Ok(task) => task,
        Err(response) => return response,
    };
    if matches!(task.state, TaskState::Canceled) {
        return PcHttpResponse::error(status::USER_CANCELED);
    }
    match body.code {
        report_action::FILE_START
        | report_action::PROGRESS
        | report_action::FILE_DONE => {
            if !body.id.is_empty() {
                task.progress
                    .insert(body.id.clone(), (body.cur, body.total));
            }
            if body.code == report_action::FILE_START || body.code == report_action::FILE_DONE {
                task.state = TaskState::Downloading;
            }
        }
        report_action::RECEIVER_CANCELED | report_action::INSUFFICIENT_STORAGE => {
            task.state = TaskState::Canceled;
        }
        _ => {}
    }
    PcHttpResponse::json(status::NO_ERROR, PcCompleteData {
        action: 0,
        nexttaskid: String::new(),
        nexttaskfilecnt: 0,
    })
}

fn api_taskcomplete(request: &PcHttpRequest, tasks: &mut PcTaskRegistry) -> PcHttpResponse {
    if request.method != "POST" {
        return PcHttpResponse::error(status::HTTP_METHOD_ERROR);
    }
    let envelope: PcRequestEnvelope<PcReportBody> =
        serde_json::from_slice(&request.body).unwrap_or_default();
    let task = match require_task_mut(request, tasks) {
        Ok(task) => task,
        Err(response) => return response,
    };
    // `g.l` checks the envelope status; non-zero means the receiver failed and
    // the session reports 201 but still answers `status:0`.
    if envelope.status == 0 {
        task.state = TaskState::Completed;
    } else {
        task.state = TaskState::Canceled;
    }
    PcHttpResponse::json(status::NO_ERROR, PcCompleteData {
        action: 0,
        nexttaskid: String::new(),
        nexttaskfilecnt: 0,
    })
}

fn api_fileverify(request: &PcHttpRequest, tasks: &mut PcTaskRegistry) -> PcHttpResponse {
    if request.method != "POST" {
        return PcHttpResponse::error(status::HTTP_METHOD_ERROR);
    }
    let envelope: PcRequestEnvelope<PcReportBody> = match serde_json::from_slice(&request.body) {
        Ok(envelope) => envelope,
        Err(_) => return PcHttpResponse::error(status::LACK_NECESSARY_INFO),
    };
    let Some(body) = envelope.data else {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    };
    let task = match require_task_mut(request, tasks) {
        Ok(task) => task,
        Err(response) => return response,
    };
    if matches!(task.state, TaskState::Canceled) {
        return PcHttpResponse::error(status::USER_CANCELED);
    }
    let Some(file) = task.file(&body.id) else {
        return PcHttpResponse::error(status::FILE_NOT_EXIST);
    };
    if !file.md5.is_empty()
        && body.md5.eq_ignore_ascii_case(&file.md5)
    {
        PcHttpResponse::json(status::NO_ERROR, PcErrorData { reason: String::new() })
    } else {
        PcHttpResponse::error(status::FILE_VERIFY_FAIL)
    }
}

fn netty_download(request: &PcHttpRequest, tasks: &mut PcTaskRegistry) -> PcHttpResponse {
    if request.method != "GET" {
        return PcHttpResponse::error(status::HTTP_METHOD_ERROR);
    }
    let Some(task_id) = request.query_param("taskId") else {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    };
    let matches = tasks.task().map(|task| task.task_id == task_id).unwrap_or(false);
    if !matches {
        return PcHttpResponse::error(status::NOT_FOUND_TASK);
    }
    let task = tasks.task_mut().expect("matched task exists");
    let want_tar = task.files.len() > 1
        || request
            .header("content-type")
            .map(|ct| ct.to_ascii_lowercase().contains("application/x-tar"))
            .unwrap_or(false);
    if want_tar {
        match build_ustar_tar(&task.files) {
            Ok(tar_bytes) => PcHttpResponse::Bytes {
                content_type: "application/x-tar".to_owned(),
                body: tar_bytes,
            },
            Err(_) => PcHttpResponse::error(status::FILE_NOT_EXIST),
        }
    } else {
        // Single-file fallback when TAR was not requested.
        match task.files.first() {
            Some(file) => match file.local_path.clone() {
                Some(path) if path.exists() => PcHttpResponse::File {
                    path,
                    mime_type: if file.mime_type.is_empty() {
                        "application/octet-stream".to_owned()
                    } else {
                        file.mime_type.clone()
                    },
                    file_name: file.name.clone(),
                },
                _ => PcHttpResponse::error(status::FILE_NOT_EXIST),
            },
            None => PcHttpResponse::error(status::FILE_NOT_EXIST),
        }
    }
}

fn netty_thumbnail(
    request: &PcHttpRequest,
    thumbnails: &HashMap<String, Vec<u8>>,
) -> PcHttpResponse {
    if request.method != "GET" {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    }
    let Some(task_id) = request.query_param("taskId") else {
        return PcHttpResponse::error(status::LACK_NECESSARY_INFO);
    };
    match thumbnails.get(task_id) {
        Some(bytes) => PcHttpResponse::Bytes {
            content_type: "application/octet-stream".to_owned(),
            body: bytes.clone(),
        },
        None => PcHttpResponse::error(status::LACK_NECESSARY_INFO),
    }
}

// ── WebSocket control channel (`D1/f.java`, `D1/l.java`) ───────────────────

/// WebSocket control protocol (`D1/f`): text frames are
/// `action:<seq>:<name>?<json>` from the sender and
/// `ack:<seq>:<name>?<json>` from the receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsMessage {
    pub ack: bool,
    pub seq: u32,
    pub name: String,
    pub json: Option<serde_json::Value>,
}

/// Action names used by the server.
pub mod ws_name {
    pub const VERSION_NEGOTIATION: &str = "versionNegotiation";
    pub const SEND_REQUEST: &str = "sendRequest";
    pub const STATUS: &str = "status";
}

/// Client action `status.type` values (`D1/l.java` `handleAction`).
pub mod ws_status_type {
    /// Transfer finished successfully.
    pub const COMPLETED: i32 = 1;
    /// Transfer error.
    pub const ERROR: i32 = 2;
    /// Transfer canceled.
    pub const CANCELED: i32 = 3;
}

/// Build `action:<seq>:<name>?<json>` (or the `ack:` form).
pub fn ws_format(ack: bool, seq: u32, name: &str, json: Option<&serde_json::Value>) -> Vec<u8> {
    let mut text = format!("{}:{seq}:{name}", if ack { "ack" } else { "action" });
    if let Some(json) = json {
        text.push('?');
        text.push_str(&json.to_string());
    }
    text.into_bytes()
}

/// Parse `action:`/`ack:` frames (`D1/f.f` pattern
/// `^(\w+):(\d+):(\w+)(\?(.*))?$`).
pub fn ws_parse(text: &str) -> Option<WsMessage> {
    let (prefix, rest) = text.split_once(':')?;
    let ack = match prefix {
        "action" => false,
        "ack" => true,
        _ => return None,
    };
    let (seq, rest) = rest.split_once(':')?;
    let seq: u32 = seq.parse().ok()?;
    let (name, json) = match rest.split_once('?') {
        Some((name, json)) => (name, Some(json)),
        None => (rest, None),
    };
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let json = match json {
        Some(raw) if !raw.is_empty() => Some(serde_json::from_str(raw).ok()?),
        _ => None,
    };
    Some(WsMessage { ack, seq, name: name.to_owned(), json })
}

/// Server `versionNegotiation` action (sent immediately after the handshake,
/// `D1/l.java:1245-1246`, `D1/k.java:25-29`).
pub fn ws_version_negotiation() -> Vec<u8> {
    ws_format(
        false,
        0,
        ws_name::VERSION_NEGOTIATION,
        Some(&serde_json::json!({ "version": 1, "versions": [1] })),
    )
}

/// Server `sendRequest` action listing the task the PC should pull.
pub fn ws_send_request(task: &PcTask, sender_id: &str, sender_name: &str) -> Vec<u8> {
    let file_urls: Vec<String> = task
        .files
        .iter()
        .map(|file| {
            if file.path.is_empty() {
                format!("content://xiaomi.mishare/{}", file.id)
            } else {
                file.path.clone()
            }
        })
        .collect();
    let mut json = serde_json::json!({
        "taskId": task.task_id,
        "id": task.task_id,
        "senderId": sender_id,
        "senderName": sender_name,
        "fileName": task.files.first().map(|file| file.name.clone()).unwrap_or_default(),
        "mimeType": task.files.first().map(|file| file.mime_type.clone()).unwrap_or_default(),
        "fileCount": task.files.len(),
        "totalSize": task.total_bytes(),
        "fileUrl": file_urls.join("##"),
    });
    if let Some(object) = json.as_object_mut() {
        if !task.thumbnail.is_empty() {
            object.insert(
                "thumbnail".into(),
                serde_json::json!(format!("/thumbnail?taskId={}", task.task_id)),
            );
            object.insert("thumbnail_width".into(), serde_json::json!(task.thumbnail_width));
            object.insert("thumbnail_height".into(), serde_json::json!(task.thumbnail_height));
        }
    }
    ws_format(false, 1, ws_name::SEND_REQUEST, Some(&json))
}

/// Server ACK for a client action (no payload, matching `a(i5, str)`).
pub fn ws_ack(seq: u32, name: &str) -> Vec<u8> {
    ws_format(true, seq, name, None)
}

/// Encode one unmasked server text frame.
pub fn ws_encode_text(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x81); // FIN + text
    match payload.len() {
        len if len < 126 => frame.push(len as u8),
        len if len <= u16::MAX as usize => {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

/// Decode one client frame (masked). Returns `(opcode, payload, consumed)`.
pub fn ws_decode_frame(bytes: &[u8]) -> anyhow::Result<Option<(u8, Vec<u8>, usize)>> {
    if bytes.len() < 2 {
        return Ok(None);
    }
    let opcode = bytes[0] & 0x0F;
    let masked = bytes[1] & 0x80 != 0;
    let mut length = (bytes[1] & 0x7F) as usize;
    let mut offset = 2;
    if length == 126 {
        if bytes.len() < 4 {
            return Ok(None);
        }
        length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        offset = 4;
    } else if length == 127 {
        if bytes.len() < 10 {
            return Ok(None);
        }
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&bytes[2..10]);
        length = u64::from_be_bytes(raw) as usize;
        offset = 10;
    }
    let mask: [u8; 4] = if masked {
        if bytes.len() < offset + 4 {
            return Ok(None);
        }
        let mut mask = [0u8; 4];
        mask.copy_from_slice(&bytes[offset..offset + 4]);
        offset += 4;
        mask
    } else {
        [0; 4]
    };
    if bytes.len() < offset + length {
        return Ok(None);
    }
    let mut payload = bytes[offset..offset + length].to_vec();
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(Some((opcode, payload, offset + length)))
}

/// `Sec-WebSocket-Accept` value for a client key.
pub fn ws_accept_key(client_key: &str) -> String {
    use base64::Engine;
    let mut hasher = Sha1::new();
    hasher.update(client_key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

/// Upgrade handshake response for `/websocket`.
pub fn ws_handshake_response(client_key: &str) -> String {
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        ws_accept_key(client_key)
    )
}

// ── Push receiver (phone-hosted netty server → PC client) ──────────────────

/// One task announced by the phone's `sendRequest` action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcIncomingTask {
    pub task_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub file_count: usize,
    pub total_size: u64,
    /// `fileUrl` entries separated by `##` (content URIs on Android).
    pub file_urls: Vec<String>,
    pub sender_id: String,
    pub sender_name: String,
}

impl PcIncomingTask {
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let task_id = value.get("taskId")?.as_str()?.to_owned();
        let urls: Vec<String> = value
            .get("fileUrl")
            .and_then(serde_json::Value::as_str)
            .map(|raw| {
                raw.split("##")
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            task_id,
            file_name: value
                .get("fileName")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("received_file")
                .to_owned(),
            mime_type: value
                .get("mimeType")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned(),
            file_count: value
                .get("fileCount")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(urls.len() as u64) as usize,
            total_size: value
                .get("totalSize")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            file_urls: urls,
            sender_id: value
                .get("senderId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            sender_name: value
                .get("senderName")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
}

/// Encode one masked client text frame (RFC 6455 requires masking).
pub fn ws_encode_client_text(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81);
    match payload.len() {
        len if len < 126 => frame.push(0x80 | len as u8),
        len if len <= u16::MAX as usize => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    let mask: [u8; 4] = rand::random();
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    frame
}

/// Minimal WebSocket client for the phone-hosted `/websocket` push channel.
pub struct PcPushClient {
    stream: tokio::net::TcpStream,
    pending: Vec<u8>,
    next_action_seq: u32,
}

impl PcPushClient {
    /// Connect and complete the RFC 6455 handshake.
    pub async fn connect(addr: std::net::SocketAddr) -> anyhow::Result<Self> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .context("PC push connect timeout")?
        .context("PC push connect failed")?;
        let key = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>())
        };
        let request = format!(
            "GET /websocket HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut header = Vec::new();
        let mut buffer = [0u8; 1024];
        while find_subslice(&header, b"\r\n\r\n").is_none() {
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                stream.read(&mut buffer),
            )
            .await
            .context("PC push handshake timeout")??;
            if read == 0 {
                bail!("PC push handshake closed early");
            }
            header.extend_from_slice(&buffer[..read]);
            if header.len() > 16 * 1024 {
                bail!("PC push handshake header too large");
            }
        }
        let split = find_subslice(&header, b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&header[..split]);
        if !head.starts_with("HTTP/1.1 101") {
            bail!("PC push handshake rejected: {}", head.lines().next().unwrap_or(""));
        }
        let pending = header[split + 4..].to_vec();
        Ok(Self {
            stream,
            pending,
            next_action_seq: 1,
        })
    }

    async fn read_frame(&mut self) -> anyhow::Result<Option<(u8, Vec<u8>)>> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some((opcode, payload, consumed)) = ws_decode_frame(&self.pending)? {
                self.pending.drain(..consumed);
                return Ok(Some((opcode, payload)));
            }
            let mut buffer = [0u8; 4096];
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.stream.read(&mut buffer),
            )
            .await
            .context("PC push read timeout")??;
            if read == 0 {
                return Ok(None);
            }
            self.pending.extend_from_slice(&buffer[..read]);
        }
    }

    async fn send_text(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.stream.write_all(&ws_encode_client_text(payload)).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// Wait for the phone's `sendRequest` action.
    pub async fn next_send_request(&mut self) -> anyhow::Result<PcIncomingTask> {
        loop {
            let Some((opcode, payload)) = self.read_frame().await? else {
                bail!("PC push channel closed before sendRequest");
            };
            match opcode {
                0x8 => bail!("PC push channel closed"),
                0x9 => {
                    // Pong with the same payload.
                    use tokio::io::AsyncWriteExt;
                    let mut pong = vec![0x8A, payload.len() as u8];
                    pong.extend_from_slice(&payload);
                    self.stream.write_all(&pong).await?;
                }
                0x1 => {
                    let text = String::from_utf8_lossy(&payload);
                    let Some(message) = ws_parse(&text) else {
                        continue;
                    };
                    if message.ack {
                        continue;
                    }
                    match message.name.as_str() {
                        ws_name::VERSION_NEGOTIATION => {
                            let ack = format!(
                                "ack:{}:{}?{{\"version\":1,\"threadLimit\":5}}",
                                message.seq, ws_name::VERSION_NEGOTIATION
                            );
                            self.send_text(ack.as_bytes()).await?;
                        }
                        ws_name::SEND_REQUEST => {
                            let Some(json) = message.json.as_ref() else {
                                bail!("sendRequest without payload");
                            };
                            let task = PcIncomingTask::from_json(json)
                                .ok_or_else(|| anyhow::anyhow!("sendRequest is missing taskId"))?;
                            // ACK the action before pulling bytes (`d()`).
                            let ack = format!("ack:{}:{}", message.seq, ws_name::SEND_REQUEST);
                            self.send_text(ack.as_bytes()).await?;
                            return Ok(task);
                        }
                        ws_name::STATUS => {
                            // Phone-side status (error/cancel) before a task.
                            let ack = format!("ack:{}:{}", message.seq, ws_name::STATUS);
                            self.send_text(ack.as_bytes()).await?;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    /// Pull the announced file via `GET /download?taskId=…` and report
    /// completion with a `status` action.
    pub async fn download(
        &mut self,
        addr: std::net::SocketAddr,
        task: &PcIncomingTask,
        dest_dir: &Path,
    ) -> anyhow::Result<PcPulledFile> {
        let request = format!(
            "GET /download?taskId={} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-tar\r\nConnection: close\r\n\r\n",
            percent_encode(&task.task_id)
        );
        let bytes = self.simple_exchange(addr, request.as_bytes()).await?;
        std::fs::create_dir_all(dest_dir).ok();
        let fallback_name = safe_file_name(&task.file_name, &task.task_id);
        let pulled = if is_ustar_tar(&bytes) {
            let extracted = extract_ustar_tar(&bytes, dest_dir, &fallback_name)?;
            extracted
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("TAR stream contained no files"))?
        } else if bytes.starts_with(b"PK\x03\x04") {
            let extracted = extract_stored_zip(&bytes, dest_dir, &fallback_name)?;
            extracted
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("ZIP stream contained no files"))?
        } else {
            let path = dest_dir.join(&fallback_name);
            std::fs::write(&path, &bytes)?;
            let sha256 = hex::encode(Sha256::digest(&bytes));
            PcPulledFile {
                file_name: fallback_name,
                path,
                size: bytes.len() as u64,
                sha256,
            }
        };
        // Report success (`status.type = 1`).
        let seq = self.next_action_seq;
        self.next_action_seq += 1;
        let action = serde_json::json!({
            "taskId": task.task_id,
            "type": ws_status_type::COMPLETED,
        });
        let text = format!("action:{seq}:{}?{action}", ws_name::STATUS);
        self.send_text(text.as_bytes()).await?;
        Ok(pulled)
    }

    async fn simple_exchange(
        &self,
        addr: std::net::SocketAddr,
        request: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream.write_all(request).await?;
        stream.flush().await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        let header_end = find_subslice(&response, b"\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("truncated PC push download response"))?;
        let head = String::from_utf8_lossy(&response[..header_end]).to_ascii_lowercase();
        if !head.starts_with("http/1.1 200") {
            bail!(
                "PC push download failed: {}",
                head.lines().next().unwrap_or("")
            );
        }
        Ok(response[header_end + 4..].to_vec())
    }
}

impl PcPushClient {
    /// Convenience: wait for one task and pull its file.
    pub async fn receive_one(
        addr: std::net::SocketAddr,
        dest_dir: &Path,
    ) -> anyhow::Result<PcPulledFile> {
        let mut client = Self::connect(addr).await?;
        let task = client.next_send_request().await?;
        client.download(addr, &task, dest_dir).await
    }
}

// ── Pull client (`pc/receive/e.java`) ───────────────────────────────────────

/// Result of a successful PC pull.
#[derive(Debug, Clone)]
pub struct PcPulledFile {
    pub file_name: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

/// Five-step pull client: `fileinfo → file → report → fileverify → taskcomplete`.
#[cfg(target_os = "linux")]
pub struct PcHttpClient {
    base_addr: std::net::SocketAddr,
    user: String,
    task: String,
}

#[cfg(target_os = "linux")]
impl PcHttpClient {
#[cfg(target_os = "linux")]
    pub fn new(base_addr: std::net::SocketAddr, user: impl Into<String>, task: impl Into<String>) -> Self {
        Self {
            base_addr,
            user: user.into(),
            task: task.into(),
        }
    }

}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn safe_file_name(name: &str, fallback: &str) -> String {
    let candidate = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && *value != "." && *value != "..")
        .unwrap_or(fallback);
    candidate.replace(['/', '\\', '\0'], "_")
}


/// Build a POSIX UStar TAR archive in memory for `files` (`D1/a.java`).
pub fn build_ustar_tar(files: &[PcFileEntry]) -> anyhow::Result<Vec<u8>> {
    if files.is_empty() {
        bail!("cannot build TAR for empty file list");
    }
    let mut out = Vec::new();
    for file in files {
        let path = file
            .local_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing local_path for {}", file.name))?;
        let data = std::fs::read(path)
            .with_context(|| format!("failed to read {} for TAR", path.display()))?;
        let mut header = [0u8; 512];
        let name_str = safe_file_name(&file.name, &file.id);
        let name_bytes = name_str.as_bytes();
        let copy_len = name_bytes.len().min(99);
        header[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_octal = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let chk_octal = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(chk_octal.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&data);
        let pad = (512 - (data.len() % 512)) % 512;
        if pad > 0 {
            out.resize(out.len() + pad, 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn is_ustar_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 512 && &bytes[257..262] == b"ustar"
}

fn extract_ustar_tar(
    bytes: &[u8],
    dest_dir: &Path,
    fallback_name: &str,
) -> anyhow::Result<Vec<PcPulledFile>> {
    let mut offset = 0usize;
    let mut files = Vec::new();
    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let raw_name = std::str::from_utf8(&header[..name_end]).unwrap_or(fallback_name);
        let size_str = std::str::from_utf8(&header[124..136])
            .unwrap_or("0")
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = usize::from_str_radix(size_str, 8).unwrap_or(0);
        let typeflag = header[156];
        offset += 512;
        if offset + size > bytes.len() {
            bail!("truncated TAR entry {}", raw_name);
        }
        let data = &bytes[offset..offset + size];
        if typeflag == 0 || typeflag == b'0' {
            let file_name = safe_file_name(raw_name, fallback_name);
            let path = dest_dir.join(&file_name);
            std::fs::write(&path, data)?;
            let sha256 = hex::encode(Sha256::digest(data));
            files.push(PcPulledFile {
                file_name,
                path,
                size: data.len() as u64,
                sha256,
            });
        }
        offset += (size + 511) & !511;
    }
    Ok(files)
}

fn extract_stored_zip(
    bytes: &[u8],
    dest_dir: &Path,
    fallback_name: &str,
) -> anyhow::Result<Vec<PcPulledFile>> {
    let mut offset = 0usize;
    let mut files = Vec::new();
    while offset + 30 <= bytes.len() && &bytes[offset..offset + 4] == b"PK\x03\x04" {
        let compression = u16::from_le_bytes([bytes[offset + 8], bytes[offset + 9]]);
        let comp_size = u32::from_le_bytes([
            bytes[offset + 18],
            bytes[offset + 19],
            bytes[offset + 20],
            bytes[offset + 21],
        ]) as usize;
        let name_len = u16::from_le_bytes([bytes[offset + 26], bytes[offset + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[offset + 28], bytes[offset + 29]]) as usize;
        let data_start = offset + 30 + name_len + extra_len;
        if compression != 0 || data_start + comp_size > bytes.len() {
            bail!("unsupported or truncated ZIP entry in PC push stream");
        }
        let raw_name =
            std::str::from_utf8(&bytes[offset + 30..offset + 30 + name_len]).unwrap_or(fallback_name);
        let data = &bytes[data_start..data_start + comp_size];
        if !raw_name.ends_with('/') {
            let file_name = safe_file_name(raw_name, fallback_name);
            let path = dest_dir.join(&file_name);
            std::fs::write(&path, data)?;
            let sha256 = hex::encode(Sha256::digest(data));
            files.push(PcPulledFile {
                file_name,
                path,
                size: data.len() as u64,
                sha256,
            });
        }
        offset = data_start + comp_size;
    }
    Ok(files)
}

