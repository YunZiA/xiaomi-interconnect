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
                    let snapshot = if states.is_err() {
                        client_clone.remote_file().status_snapshot().await.ok()
                    } else {
                        None
                    };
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
                    (states, snapshot, entries.ok())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                if let Some((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = Arc::new(entries);
                }
                match states_res {
                    Err(error) => {
                        if let Some(states) = refreshed_states {
                            this.remote_file_states = states;
                        }
                        this.watch_connection(cx);
                        let target_state = this
                            .remote_file_states
                            .iter()
                            .find(|s| s.device_id.eq_ignore_ascii_case(&device_id));
                        if target_state.is_some_and(|s| s.auth_status == "waiting_phone_confirm") {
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
                        let should_follow_up_index = this.remote_file_entries.is_empty()
                            && target_state.is_some_and(|s| {
                                connection::smb_init_failed(s) && s.indexed_file_count == 0
                            });
                        if should_follow_up_index {
                            this.spawn_index_follow_up(
                                device_id.clone(),
                                path.clone(),
                                cat,
                                generation,
                                account_generation,
                                true,
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    Ok((msg, states)) => {
                        let need_follow_up = states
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
                        if need_follow_up {
                            this.spawn_index_follow_up(
                                device_id.clone(),
                                path.clone(),
                                cat,
                                generation,
                                account_generation,
                                false,
                                cx,
                            );
                        }
                        this.show_toast(msg, cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 大体积 MediaStore 数据库或 SMB 初始化可能晚于连接返回，按代次做有界异步跟进刷新。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_index_follow_up(
        &self,
        device_id: String,
        path: String,
        cat: Option<RemoteFileCategory>,
        generation: u64,
        account_generation: u64,
        awaiting_index_after_smb_fail: bool,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let max_polls = if awaiting_index_after_smb_fail { 5 } else { 3 };
        cx.spawn(async move |this, cx| {
            for _ in 0..max_polls {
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
                    let mut loaded_non_empty = false;
                    if let Ok((resolved_path, entries)) = poll_entries {
                        loaded_non_empty = !entries.is_empty();
                        if this.remote_file_category.is_none() {
                            this.remote_file_current_path = resolved_path;
                        }
                        this.remote_file_entries = Arc::new(entries);
                    }
                    if let Ok(states) = poll_states {
                        let done = states
                            .iter()
                            .find(|s| s.device_id.eq_ignore_ascii_case(&device_id))
                            .map_or(true, |s| {
                                if awaiting_index_after_smb_fail {
                                    loaded_non_empty
                                        || s.indexed_file_count > 0
                                        || s.mount_ready
                                        || !connection::smb_init_failed(s)
                                } else {
                                    !s.storage_info.is_empty()
                                        || s.indexed_file_count > 0
                                        || s.mount_ready
                                        || s.last_error.is_some()
                                }
                            });
                        this.remote_file_states = states;
                        if done {
                            should_continue = false;
                        }
                    } else if awaiting_index_after_smb_fail && loaded_non_empty {
                        should_continue = false;
                    }
                    cx.notify();
                });
                if !should_continue {
                    break;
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

    /// 连续输入搜索词时按 `SEARCH_DEBOUNCE` 防抖；清空输入时立即取消待发任务并恢复目录视图。
    pub(crate) fn schedule_search_remote_files(
        &mut self,
        query: String,
        cx: &mut Context<Self>,
    ) {
        self.pending_search_task = None;
        if query.trim().is_empty() {
            self.search_remote_files(query, cx);
            return;
        }
        let account_generation = self.account_generation;
        let revision = Arc::downgrade(&self.remote_revision);
        let device_id = self.remote_file_device_id.clone();
        let request_generation = self.request_generation;
        self.pending_search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.pending_search_task = None;
                if !this.remote_callback_current(&revision, cx)
                    || this.account_generation != account_generation
                    || this.remote_file_device_id != device_id
                    || this.request_generation != request_generation
                {
                    return;
                }
                this.search_remote_files(query, cx);
            });
        }));
    }

    pub(crate) fn search_remote_files(&mut self, query: String, cx: &mut Context<Self>) {
        self.pending_search_task = None;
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
        #[cfg(test)]
        self.dispatched_searches
            .push((dev_id.clone(), trimmed.clone()));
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
        let revision = Arc::downgrade(&self.remote_revision);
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
                if !this.remote_callback_current(&revision, cx) {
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
        let revision = Arc::downgrade(&self.remote_revision);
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
                if !this.remote_callback_current(&revision, cx) {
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

    pub(super) fn resolve_device_name(&self, device_id: &str, cx: &App) -> String {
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
        let revision = Arc::downgrade(&self.remote_revision);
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
                if !this.remote_callback_current(&revision, cx) {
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
        let revision = Arc::downgrade(&self.remote_revision);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file().writeback(remote_url, local_path).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.remote_callback_current(&revision, cx) {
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
