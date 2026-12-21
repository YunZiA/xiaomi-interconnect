//! 远程目录查询与文件操作的异步任务。

use super::*;

impl RemoteFilesView {
    pub(crate) fn select_remote_file_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.confirm.clear();
        self.remote_file_device_id = Some(device_id.clone());
        self.remote_file_entries.clear();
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
            .or_else(|| {
                self.snapshot(cx)
                    .devices
                    .iter()
                    .find(|d| !d.ip_addresses.is_empty())
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.snapshot(cx).devices.first().map(|d| d.id.clone()))
            .unwrap_or_default();
        if !target_dev.is_empty() && self.remote_file_device_id.is_none() {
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
                    let states = client.remote_file_status();
                    let entries = if let Some(c) = cat {
                        client
                            .remote_file_category(&target_dev, c)
                            .map(|list| (path, list))
                    } else {
                        client.remote_file_list(&target_dev, &path)
                    };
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
                if let Ok((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = entries;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn connect_remote_file_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let path = self.remote_file_current_path.clone();
        let cat = self.remote_file_category;
        let generation = self.begin_request(cx);
        let account_generation = self.runtime.read(cx).account_generation();
        self.show_toast("正在连接手机文件服务并同步目录索引…", cx);
        cx.spawn(async move |this, cx| {
            let dev_clone = device_id.clone();
            let path_clone = path.clone();
            let client_clone = client.clone();
            let (states_res, entries_res) = cx
                .background_executor()
                .spawn(async move {
                    let states = client_clone.remote_file_connect(&dev_clone);
                    let entries = if let Some(c) = cat {
                        client_clone
                            .remote_file_category(&dev_clone, c)
                            .map(|list| (path_clone, list))
                    } else {
                        client_clone.remote_file_list(&dev_clone, &path_clone)
                    };
                    (states, entries)
                })
                .await;
            let mut need_follow_up = false;
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                let mut toast_msg = "已发起手机文件服务连接，正在同步目录索引…".to_string();
                if let Ok((msg, states)) = states_res {
                    toast_msg = msg;
                    need_follow_up = states
                        .iter()
                        .find(|s| s.device_id.eq_ignore_ascii_case(&device_id))
                        .is_some_and(|s| {
                            s.storage_info.is_empty()
                                && s.indexed_file_count == 0
                                && s.samba_info.is_none()
                                && s.last_error.is_none()
                        });
                    this.remote_file_states = states;
                }
                if let Ok((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = entries;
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
                            let states = client_poll.remote_file_status();
                            let entries = if let Some(c) = cat {
                                client_poll
                                    .remote_file_category(&dev_poll, c)
                                    .map(|list| (path_poll, list))
                            } else {
                                client_poll.remote_file_list(&dev_poll, &path_poll)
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
                                        || s.samba_info.is_some()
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
                            this.remote_file_entries = entries;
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
        category: Option<crate::gpui_app::backend::RemoteFileCategory>,
        cx: &mut Context<Self>,
    ) {
        self.confirm.clear();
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
        self.remote_file_category = None;
        self.remote_file_current_path = dir_path;
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn navigate_remote_parent_dir(&mut self, device_id: String, cx: &mut Context<Self>) {
        let parent = crate::gpui_app::backend::parent_remote_path(
            &self.remote_file_current_path,
        );
        self.confirm.clear();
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
            .or_else(|| self.snapshot(cx).devices.first().map(|d| d.id.clone()))
            .unwrap_or_default();
        reset_scroll("remote-files-virtual-list");
        if trimmed.is_empty() {
            self.refresh_remote_files(Some(dev_id), cx);
            return;
        }
        let generation = self.begin_request(cx);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_search(&dev_id, &trimmed) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                if let Ok(entries) = res {
                    this.remote_file_entries = entries;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_remote_mkdir(&mut self, device_id: String, cx: &mut Context<Self>) {
        let folder_name = self
            .remote_file_mkdir_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        if folder_name.is_empty() {
            self.show_toast("请输入新文件夹名称", cx);
            return;
        }
        let new_path = format!("{}/{}", self.remote_file_current_path, folder_name);
        self.remote_file_mkdir_open = false;
        self.remote_file_mkdir_input.update(cx, |i, cx| i.clear(cx));
        let client = self.client.clone();
        let dev_clone = device_id.clone();
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_mkdir(&dev_clone, &new_path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(()) => this.show_toast("已创建文件夹", cx),
                    Err(e) => this.show_toast(format!("创建文件夹失败：{e}"), cx),
                }
                this.refresh_if_current(device_id, cx);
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
                .spawn(async move { client.remote_file_delete(&dev_clone, &remote_path, is_dir) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(()) => this.show_toast("已删除远程条目", cx),
                    Err(e) => this.show_toast(format!("删除失败：{e}"), cx),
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
        self.show_toast("正在从手机拉取文件…", cx);
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_download(&device_id, &remote_path, None) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(saved) => {
                        this.show_toast(format!("已下载至 {}", saved.display()), cx);
                    }
                    Err(e) => {
                        this.show_toast(format!("下载失败：{e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn upload_remote_files_paths(
        &mut self,
        device_id: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() || device_id.is_empty() {
            return;
        }
        let remote_dir = self.remote_file_current_path.clone();
        let client = self.client.clone();
        self.set_busy_message(
            Some(format!("正在上传 {} 个文件至手机目录…", files.len())),
            cx,
        );
        cx.notify();
        let account_generation = self.runtime.read(cx).account_generation();
        cx.spawn(async move |this, cx| {
            let dev_clone = device_id.clone();
            let dir_clone = remote_dir.clone();
            let uploaded = cx
                .background_executor()
                .spawn(async move {
                    let mut ok_count = 0usize;
                    for p in &files {
                        if client.remote_file_upload(&dev_clone, p, &dir_clone).is_ok() {
                            ok_count += 1;
                        }
                    }
                    ok_count
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                this.set_busy_message(None, cx);
                this.show_toast(format!("已上传 {uploaded} 个文件至 {remote_dir}"), cx);
                this.refresh_if_current(device_id, cx);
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
            prompt: Some("选择要上传到当前手机目录的文件".into()),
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
        let client = self.client.clone();
        let account_generation = self.runtime.read(cx).account_generation();
        self.set_busy_message(Some("正在连接并挂载手机存储…".to_string()), cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (res, states_res) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.remote_file_mount_open(&device_id);
                    let states_res = client.remote_file_status();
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
                        this.show_toast(format!("已在系统文件管理器中打开 ({target})"), cx);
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
                .spawn(async move {
                    client.remote_file_writeback(&remote_url, &local_path)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.runtime.read(cx).account_generation() != account_generation {
                    return;
                }
                match res {
                    Ok(_) => this.show_toast("已将本地修改写回手机", cx),
                    Err(e) => this.show_toast(format!("写回手机失败：{e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
