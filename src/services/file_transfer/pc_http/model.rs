//! 旧版 PC 互传控制模型、状态码，以及单任务状态注册表。

use std::{collections::HashMap, path::PathBuf};

/// `p079n1.a` 状态码定义。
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

/// `report` 操作码（`pc/send/g.java:518-538`，`pc/receive/d.java:145, 252, 376, 423, 579`）。
pub mod report_action {
    pub const RECEIVER_CANCELED: i32 = 2;
    pub const FILE_START: i32 = 3;
    pub const PROGRESS: i32 = 4;
    pub const FILE_DONE: i32 = 5;
    pub const INSUFFICIENT_STORAGE: i32 = 8;
}

/// `g.java` 传输状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    #[cfg(target_os = "linux")]
    Pending,
    MetaGot,
    Downloading,
    Completed,
    Canceled,
}

/// `fileinfo` 响应中通告的单个文件条目（`pc/model/a.java`）。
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
    /// `id` 对应的本地文件路径；不序列化给对端。
    #[serde(skip)]
    pub local_path: Option<PathBuf>,
    /// 作为 `/api/1.0/file` Content-Type 的 MIME 类型。
    #[serde(skip)]
    pub mime_type: String,
}

/// 响应信封（`pc/model/e.java`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcEnvelope<T> {
    pub status: i32,
    pub data: T,
}

/// 错误载荷（`pc/model/f.java`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcErrorData {
    pub reason: String,
}

/// `fileinfo` 响应（`pc/model/g.java` 继承自 `e<List<a>>`，因此 `status`、
/// `version` 与 `data` 为同级字段）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcFileInfoEnvelope {
    pub status: i32,
    pub version: String,
    pub data: Vec<PcFileEntry>,
}

/// `taskcomplete` 载荷（`pc/model/d.java`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct PcCompleteData {
    pub action: i32,
    pub nexttaskid: String,
    pub nexttaskfilecnt: i32,
}

/// `report`/`fileverify` 请求体（`pc/model/b.java`）。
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

/// 请求信封（`pc/send/g.java` 将所有 POST 请求体解析为 `model.e<T>`：`{status, data}`）。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct PcRequestEnvelope<T> {
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub data: Option<T>,
}

/// 单个活跃的 PC 推送任务（`pc/send/g.java`）。
#[derive(Debug, Clone)]
pub struct PcTask {
    pub task_id: String,
    pub user: String,
    pub files: Vec<PcFileEntry>,
    pub state: TaskState,
    /// 接收端上报的按文件进度 `(cur, total)`。
    pub progress: HashMap<String, (i64, i64)>,
    /// 在 `sendRequest` 动作中回传的 `senderId`/`senderName`。
    pub sender_id: String,
    pub sender_name: String,
    /// 随 `sendRequest` 通告的可选缩略图（`k.b(taskId)`）。
    pub thumbnail: Vec<u8>,
    pub thumbnail_width: i32,
    pub thumbnail_height: i32,
}

impl PcTask {
    #[cfg(target_os = "linux")]
    pub fn new(
        task_id: impl Into<String>,
        user: impl Into<String>,
        files: Vec<PcFileEntry>,
    ) -> Self {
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

    /// `TaskSession` 总字节数。
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

/// 单任务注册表，对应 `b.java` 的 `f12713a` 字段。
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

/// PC 拉取成功后的结果。
#[derive(Debug, Clone)]
pub struct PcPulledFile {
    pub file_name: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

/// 五步拉取客户端：`fileinfo → file → report → fileverify → taskcomplete`。
#[cfg(target_os = "linux")]
pub struct PcHttpClient {
    base_addr: std::net::SocketAddr,
    user: String,
    task: String,
}

#[cfg(target_os = "linux")]
impl PcHttpClient {
    #[cfg(target_os = "linux")]
    pub fn new(
        base_addr: std::net::SocketAddr,
        user: impl Into<String>,
        task: impl Into<String>,
    ) -> Self {
        Self {
            base_addr,
            user: user.into(),
            task: task.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PcHttpRequest, PcHttpResponse, route};
    use super::*;

    #[test]
    fn fileinfo_report_and_complete_update_one_task() {
        let mut registry = PcTaskRegistry {
            task: Some(PcTask {
                task_id: "example-task".to_owned(),
                user: "example-user".to_owned(),
                files: vec![PcFileEntry {
                    name: "example.txt".to_owned(),
                    size: 20,
                    id: "example-file".to_owned(),
                    md5: String::new(),
                    file_type: 0,
                    path: String::new(),
                    local_path: None,
                    mime_type: "text/plain".to_owned(),
                }],
                state: TaskState::Downloading,
                progress: HashMap::new(),
                sender_id: String::new(),
                sender_name: String::new(),
                thumbnail: Vec::new(),
                thumbnail_width: 0,
                thumbnail_height: 0,
            }),
        };
        let thumbnails = HashMap::new();
        let mut request = PcHttpRequest {
            method: "GET".to_owned(),
            path: "/api/1.0/fileinfo".to_owned(),
            query: HashMap::from([
                ("user".to_owned(), "example-user".to_owned()),
                ("task".to_owned(), "example-task".to_owned()),
            ]),
            ..Default::default()
        };
        let PcHttpResponse::Json { status, body } = route(&request, &mut registry, &thumbnails)
        else {
            panic!("expected fileinfo JSON");
        };
        assert_eq!(status, status::NO_ERROR);
        let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(info["version"], "1");
        assert_eq!(info["data"][0]["id"], "example-file");
        assert_eq!(registry.task().unwrap().state, TaskState::MetaGot);

        request.method = "POST".to_owned();
        request.path = "/api/1.0/report".to_owned();
        request.body = serde_json::to_vec(&serde_json::json!({
            "status": 0,
            "data": {"code": report_action::FILE_START, "id": "example-file", "cur": 3, "total": 20}
        }))
        .unwrap();
        assert!(matches!(
            route(&request, &mut registry, &thumbnails),
            PcHttpResponse::Json {
                status: status::NO_ERROR,
                ..
            }
        ));
        let task = registry.task().unwrap();
        assert_eq!(task.state, TaskState::Downloading);
        assert_eq!(task.progress["example-file"], (3, 20));

        request.path = "/api/1.0/taskcomplete".to_owned();
        request.body = br#"{"status":0}"#.to_vec();
        assert!(matches!(
            route(&request, &mut registry, &thumbnails),
            PcHttpResponse::Json {
                status: status::NO_ERROR,
                ..
            }
        ));
        assert_eq!(registry.task().unwrap().state, TaskState::Completed);
    }
}
