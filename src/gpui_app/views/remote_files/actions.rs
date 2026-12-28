//! 远程目录查询与文件操作的异步任务。

use super::*;
use crate::i18n::{current_locale, tr, Locale};

impl RemoteFilesView {
    pub(crate) fn select_remote_file_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.confirm.clear();
        self.last_upload_report = None;
        self.remote_file_device_id = Some(device_id.clone());
        self.remote_file_entries = Arc::default();
        self.remote_file_search_input
            .update(cx, |i, cx| i.set_text_silent("", cx));
        self.remote_file_current_path = "/sdcard".to_string();
        self.remote_file_category = None;
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn refresh_remote_files(
        &mut self,
        device_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target_dev = device_id
            .or_else(|| self.remote_file_device_id.clone())
            .filter(|id| {
                self.snapshot(cx)
                    .devices
                    .iter()
                    .any(|d| d.id.eq_ignore_ascii_case(id) && d.supports_remote_files())
                    || self
                        .remote_file_states
                        .iter()
                        .any(|s| s.device_id.eq_ignore_ascii_case(id))
            })
            .or_else(|| default_remote_file_device_id(&self.snapshot(cx).devices))
            .unwrap_or_default();
        if !target_dev.is_empty()
            && self.remote_file_device_id.as_deref() != Some(target_dev.as_str())
        {
            self.remote_file_device_id = Some(target_dev.clone());
        }
        let generation = self.begin_request(cx);
        let path = self.remote_file_current_path.clone();
        let cat = self.remote_file_category;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (states_res, entries_res) = cx
                .background_executor()
                .spawn(async move {
                    let mut states = client.remote_file().status().await;
                    let entries = if target_dev.is_empty() {
                        Ok((path, Vec::new()))
                    } else if let Some(c) = cat {
                        client
                            .remote_file()
                            .category(&target_dev, c)
                            .map(|list| (path, list))
                    } else {
                        client.remote_file().list(&target_dev, &path).await
                    };
                    // 多设备时 status 可能优先连接其他设备，而 list 才启动目标设备的连接。
                    if cat.is_none()
                        && states.as_ref().is_ok_and(|list| {
                            list.iter().any(|s| {
                                s.device_id.eq_ignore_ascii_case(&target_dev)
                                    && s.auth_status == "idle"
                            })
                        })
                    {
                        if let Ok(snapshot) = client.remote_file().status_snapshot().await {
                            states = Ok(snapshot);
                        }
                    }
                    (states, entries)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                if let Ok(states) = states_res {
                    this.remote_file_states = states;
                }
                this.watch_connection(cx);
                if let Ok((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = Arc::new(entries);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn connect_remote_file_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        if device_id.trim().is_empty() {
            self.show_toast(
                tr("暂无支持远程文件的设备", "No devices support remote files"),
                cx,
            );
            return;
        }
        if self.remote_file_device_id.is_none() {
            self.remote_file_device_id = Some(device_id.clone());
        }
        self.remote_file_search_input
            .update(cx, |i, cx| i.set_text_silent("", cx));
        let client = self.client.clone();
        let path = self.remote_file_current_path.clone();
        let cat = self.remote_file_category;
        let generation = self.begin_request(cx);
        let account_generation = self.runtime.read(cx).account_generation();
        self.show_toast(
            tr(
                "正在连接手机文件服务并同步目录索引…",
                "Connecting to phone file service and syncing index…",
            ),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let dev_clone = device_id.clone();
            let path_clone = path.clone();
            let client_clone = client.clone();
            let (states_res, refreshed_states, entries_res) = cx
                .background_executor()
                .spawn(async move {
                    let states = client_clone.remote_file().connect(&dev_clone).await;
                    if states.is_err() {
                        let snapshot = client_clone.remote_file().status_snapshot().await.ok();
                        return (states, snapshot, None);
                    }
                    let entries = if let Some(c) = cat {
                        client_clone
                            .remote_file()
                            .category(&dev_clone, c)
                            .map(|list| (path_clone, list))
                    } else {
                        client_clone
                            .remote_file()
                            .list(&dev_clone, &path_clone)
                            .await
                    };
                    (states, None, entries.ok())
                })
                .await;
            let mut need_follow_up = false;
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                let toast_msg = match states_res {
                    Err(error) => {
                        if let Some(states) = refreshed_states {
                            this.remote_file_states = states;
                        }
                        this.watch_connection(cx);
                        if this.remote_file_states.iter().any(|s| {
                            s.device_id.eq_ignore_ascii_case(&device_id)
                                && s.auth_status == "waiting_phone_confirm"
                        }) {
                            this.show_toast(
                                tr(
                                    "请在手机上确认文件访问请求",
                                    "Please confirm the file access request on your phone",
                                ),
                                cx,
                            );
                        } else {
                            this.report_error(
                                tr("连接远程文件", "Connect remote files"),
                                error,
                                cx,
                            );
                        }
                        cx.notify();
                        return;
                    }
                    Ok((msg, states)) => {
                        need_follow_up = states
                            .iter()
                            .find(|s| s.device_id.eq_ignore_ascii_case(&device_id))
                            .is_some_and(|s| {
                                !connection::pending(s)
                                    && s.storage_info.is_empty()
                                    && s.indexed_file_count == 0
                                    && !s.mount_ready
                                    && s.last_error.is_none()
                            });
                        this.remote_file_states = states;
                        this.watch_connection(cx);
                        msg
                    }
                };
                if let Some((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = Arc::new(entries);
                }
                this.show_toast(toast_msg, cx);
                cx.notify();
            });
            // 大体积 MediaStore 数据库或 SMB 初始化可能超过 4 秒，做有界异步跟进刷新。
            if need_follow_up {
                for _ in 0..3 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(2))
                        .await;
                    let dev_poll = device_id.clone();
                    let path_poll = path.clone();
                    let client_poll = client.clone();
                    let (poll_states, poll_entries) = cx
                        .background_executor()
                        .spawn(async move {
                            let states = client_poll.remote_file().status_snapshot().await;
                            let entries = if let Some(c) = cat {
                                client_poll
                                    .remote_file()
                                    .category(&dev_poll, c)
                                    .map(|list| (path_poll, list))
                            } else {
                                client_poll.remote_file().list(&dev_poll, &path_poll).await
                            };
                            (states, entries)
                        })
                        .await;
                    let mut should_continue = true;
                    let _ = this.update(cx, |this, cx| {
                        if this.request_generation != generation
                            || this.runtime.read(cx).account_generation() != account_generation
                        {
                            should_continue = false;
                            return;
                        }
                        if let Ok(states) = poll_states {
                            let done = states
                                .iter()
                                .find(|s| s.device_id.eq_ignore_ascii_case(&device_id))
                                .is_some_and(|s| {
                                    !s.storage_info.is_empty()
                                        || s.indexed_file_count > 0
                                        || s.mount_ready
                                        || s.last_error.is_some()
                                });
                            this.remote_file_states = states;
                            if done {
                                should_continue = false;
                            }
                        }
                        if let Ok((resolved_path, entries)) = poll_entries {
                            if this.remote_file_category.is_none() {
                                this.remote_file_current_path = resolved_path;
                            }
                            this.remote_file_entries = Arc::new(entries);
                        }
                        cx.notify();
                    });
                    if !should_continue {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    pub(crate) fn set_remote_file_category(
        &mut self,
        category: Option<crate::application_api::RemoteFileCategory>,
        cx: &mut Context<Self>,
    ) {
        self.confirm.clear();
        self.remote_file_search_input
            .update(cx, |i, cx| i.set_text_silent("", cx));
        self.remote_file_category = category;
        reset_scroll("remote-files-virtual-list");
        let dev_id = self.remote_file_device_id.clone();
        self.refresh_remote_files(dev_id, cx);
    }

    pub(crate) fn open_remote_directory(
        &mut self,
        device_id: String,
        dir_path: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm.clear();
        self.remote_file_search_input
            .update(cx, |i, cx| i.set_text_silent("", cx));
        self.remote_file_category = None;
        self.remote_file_current_path = dir_path;
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn navigate_remote_parent_dir(&mut self, device_id: String, cx: &mut Context<Self>) {
        let parent = crate::application_api::parent_remote_path(&self.remote_file_current_path);
        self.confirm.clear();
        self.remote_file_search_input
            .update(cx, |i, cx| i.set_text_silent("", cx));
        self.remote_file_current_path = if parent == "/" {
            "/sdcard".to_string()
        } else {
            parent
        };
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn search_remote_files(&mut self, query: String, cx: &mut Context<Self>) {
        let trimmed = query.trim().to_string();
        let dev_id = self
            .remote_file_device_id
            .clone()
            .filter(|id| {
                self.snapshot(cx)
                    .devices
                    .iter()
                    .any(|d| d.id.eq_ignore_ascii_case(id) && d.supports_remote_files())
                    || self
                        .remote_file_states
                        .iter()
                        .any(|s| s.device_id.eq_ignore_ascii_case(id))
            })
            .or_else(|| default_remote_file_device_id(&self.snapshot(cx).devices))
            .unwrap_or_default();
        if !dev_id.is_empty() && self.remote_file_device_id.is_none() {
            self.remote_file_device_id = Some(dev_id.clone());
        }
        reset_scroll("remote-files-virtual-list");
        if trimmed.is_empty() {
            self.refresh_remote_files(Some(dev_id), cx);
            return;
        }
        if dev_id.is_empty() {
            self.remote_file_entries = Arc::default();
            cx.notify();
            return;
        }
        let generation = self.begin_request(cx);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file().search(dev_id, trimmed).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                if let Ok(entries) = res {
                    this.remote_file_entries = Arc::new(entries);
                }
                this.watch_connection(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_remote_entry(
        &mut self,
        device_id: String,
        remote_path: String,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let dev_clone = device_id.clone();
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client
                        .remote_file()
                        .delete(dev_clone, remote_path, is_dir)
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(()) => this.show_toast(tr("已删除远程条目", "Remote item deleted"), cx),
                    Err(e) => this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("删除失败：{e}"),
                            Locale::EnUs => format!("Delete failed: {e}"),
                        },
                        cx,
                    ),
                }
                this.refresh_if_current(device_id, cx);
            });
        })
        .detach();
    }

    pub(crate) fn download_remote_file(
        &mut self,
        device_id: String,
        remote_path: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        self.show_toast(
            tr("正在从手机拉取文件…", "Downloading file from phone…"),
            cx,
        );
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client
                        .remote_file()
                        .download(device_id, remote_path, None)
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(saved) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("已下载至 {}", saved.display()),
                                Locale::EnUs => format!("Downloaded to {}", saved.display()),
                            },
                            cx,
                        );
                    }
                    Err(e) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("下载失败：{e}"),
                                Locale::EnUs => format!("Download failed: {e}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn resolve_device_name(&self, device_id: &str, cx: &App) -> String {
        self.snapshot(cx)
            .devices
            .iter()
            .find(|d| d.id.eq_ignore_ascii_case(device_id))
            .map(|d| d.name.clone())
            .or_else(|| {
                self.remote_file_states
                    .iter()
                    .find(|s| s.device_id.eq_ignore_ascii_case(device_id))
                    .map(|s| s.device_name.clone())
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| device_id.to_string())
    }

    /// 汇总批量上传结果：全部成功时清理报告；部分或全部失败时保留结果条与失败项重试入口。
    pub(super) fn apply_upload_batch_result(
        &mut self,
        device_id: String,
        device_name: String,
        remote_dir: String,
        succeeded: usize,
        failures: Vec<(PathBuf, String)>,
        cx: &mut Context<Self>,
    ) {
        if failures.is_empty() {
            self.last_upload_report = None;
            self.show_toast(
                match current_locale() {
                    Locale::ZhCn => format!("已上传 {succeeded} 个文件至 {remote_dir}"),
                    Locale::EnUs => format!("Uploaded {succeeded} file(s) to {remote_dir}"),
                },
                cx,
            );
        } else {
            let failed = failures.len();
            let first_reason = failures
                .first()
                .map(|(_, reason)| reason.clone())
                .unwrap_or_default();
            self.last_upload_report = Some(UploadBatchReport {
                device_id: device_id.clone(),
                device_name,
                remote_dir: remote_dir.clone(),
                succeeded,
                failures,
            });
            if succeeded == 0 {
                self.show_toast(
                    match current_locale() {
                        Locale::ZhCn => format!("上传失败（共 {failed} 个文件）：{first_reason}"),
                        Locale::EnUs => format!("Upload failed ({failed} file(s)): {first_reason}"),
                    },
                    cx,
                );
            } else {
                self.show_toast(
                    match current_locale() {
                        Locale::ZhCn => {
                            format!("已上传 {succeeded} 个文件，{failed} 个失败：{first_reason}")
                        }
                        Locale::EnUs => {
                            format!("Uploaded {succeeded} file(s), {failed} failed: {first_reason}")
                        }
                    },
                    cx,
                );
            }
        }
        if succeeded > 0 {
            self.refresh_if_current(device_id, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn retry_failed_uploads(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.last_upload_report.take() else {
            return;
        };
        let paths: Vec<PathBuf> = report.failures.into_iter().map(|(path, _)| path).collect();
        self.upload_remote_files_to_dir(report.device_id, report.remote_dir, paths, cx);
    }

    pub(crate) fn upload_remote_files_paths(
        &mut self,
        device_id: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let remote_dir = self.remote_file_current_path.clone();
        self.upload_remote_files_to_dir(device_id, remote_dir, paths, cx);
    }

    fn upload_remote_files_to_dir(
        &mut self,
        device_id: String,
        remote_dir: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() || device_id.is_empty() {
            return;
        }
        let device_name = self.resolve_device_name(&device_id, cx);
        let client = self.client.clone();
        self.set_busy_message(
            Some(match current_locale() {
                Locale::ZhCn => format!("正在上传 {} 个文件至手机目录…", files.len()),
                Locale::EnUs => format!("Uploading {} file(s) to phone…", files.len()),
            }),
            cx,
        );
        cx.notify();
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let dev_clone = device_id.clone();
            let dir_clone = remote_dir.clone();
            let (succeeded, failures) = cx
                .background_executor()
                .spawn(async move {
                    let mut ok_count = 0usize;
                    let mut failures = Vec::new();
                    for p in files {
                        match client.remote_file().upload(&dev_clone, &p, &dir_clone).await {
                            Ok(_) => ok_count += 1,
                            Err(err) => failures.push((p, err.to_string())),
                        }
                    }
                    (ok_count, failures)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                this.set_busy_message(None, cx);
                this.apply_upload_batch_result(
                    device_id,
                    device_name,
                    remote_dir,
                    succeeded,
                    failures,
                    cx,
                );
            });
        })
        .detach();
    }

    pub(crate) fn pick_and_upload_remote_file(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(
                tr(
                    "选择要上传到当前手机目录的文件",
                    "Choose files to upload to this phone folder",
                )
                .into(),
            ),
        });
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if !paths.is_empty() {
                    let _ = this.update(cx, |this, cx| {
                        if this.runtime.read(cx).account_generation() != account_generation {
                            return;
                        }
                        this.upload_remote_files_paths(device_id, paths, cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn mount_and_open_remote_files(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        if device_id.trim().is_empty() {
            self.show_toast(
                tr("暂无支持远程文件的设备", "No devices support remote files"),
                cx,
            );
            return;
        }
        let client = self.client.clone();
        let account_generation = self.runtime.read(cx).account_generation();
        self.set_busy_message(
            Some(tr("正在连接并挂载手机存储…", "Connecting and mounting phone storage…").to_string()),
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (res, states_res) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.remote_file().mount_open(device_id).await;
                    let states_res = client.remote_file().status().await;
                    (res, states_res)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                this.set_busy_message(None, cx);
                if let Ok(states) = states_res {
                    this.remote_file_states = states;
                }
                match res {
                    Ok(target) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("已在系统文件管理器中打开 ({target})"),
                                Locale::EnUs => format!("Opened in file manager ({target})"),
                            },
                            cx,
                        );
                    }
                    Err(e) => {
                        this.show_toast(format!("{e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn writeback_remote_file(
        &mut self,
        remote_url: String,
        local_path: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file().writeback(remote_url, local_path).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(_) => this.show_toast(
                        tr("已将本地修改写回手机", "Saved local changes back to phone"),
                        cx,
                    ),
                    Err(e) => this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("写回手机失败：{e}"),
                            Locale::EnUs => format!("Writeback to phone failed: {e}"),
                        },
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
