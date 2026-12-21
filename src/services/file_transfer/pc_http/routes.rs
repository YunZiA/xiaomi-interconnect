//! 旧版 PC 五步拉取与 netty 下载、缩略图请求的业务路由。

use super::archive::build_ustar_tar;
use super::http::{PcHttpRequest, PcHttpResponse};
use super::model::{
    PcCompleteData, PcErrorData, PcFileEntry, PcFileInfoEnvelope, PcReportBody, PcRequestEnvelope,
    PcTask, PcTaskRegistry, TaskState, report_action, status,
};
use std::collections::HashMap;

/// 路由 PC 推送请求；`thumbnails` 将 `task_id` 映射到缩略图字节（`D1/l.java` `/thumbnail`）。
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
    let (Some(user), Some(task)) = (request.query_param("user"), request.query_param("task"))
    else {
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
        report_action::FILE_START | report_action::PROGRESS | report_action::FILE_DONE => {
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
    PcHttpResponse::json(
        status::NO_ERROR,
        PcCompleteData {
            action: 0,
            nexttaskid: String::new(),
            nexttaskfilecnt: 0,
        },
    )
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
    // `g.l` 检查信封状态；非零表示接收端失败，会话内部记为 201 但仍返回 `status: 0`。
    if envelope.status == 0 {
        task.state = TaskState::Completed;
    } else {
        task.state = TaskState::Canceled;
    }
    PcHttpResponse::json(
        status::NO_ERROR,
        PcCompleteData {
            action: 0,
            nexttaskid: String::new(),
            nexttaskfilecnt: 0,
        },
    )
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
    if !file.md5.is_empty() && body.md5.eq_ignore_ascii_case(&file.md5) {
        PcHttpResponse::json(
            status::NO_ERROR,
            PcErrorData {
                reason: String::new(),
            },
        )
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
    let matches = tasks
        .task()
        .map(|task| task.task_id == task_id)
        .unwrap_or(false);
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
        // 未请求 TAR 时的单文件回退分支。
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
