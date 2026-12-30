//! 文件选择、拖入和重试都在发起时绑定身份。后台逐个提交，不随设置变化续用新身份。

use super::*;
use crate::application_api::AppError;

impl RemoteFilesView {
    pub(super) fn upload_remote_files_to_dir(
        &mut self,
        device_id: String,
        remote_dir: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.remote_owner.is_none() || device_id.is_empty() {
            return;
        }
        let files: Vec<_> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return;
        }
        let device_name = self.resolve_device_name(&device_id, cx);
        let client = self.client.clone();
        let revision = *self.remote_revision;
        let active = Arc::downgrade(&self.remote_revision);
        self.set_busy_message(
            Some(match current_locale() {
                Locale::ZhCn => format!("正在上传 {} 个文件至手机目录…", files.len()),
                Locale::EnUs => format!("Uploading {} file(s) to phone…", files.len()),
            }),
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut succeeded = 0;
            let mut failures = Vec::new();
            for path in files {
                if active.upgrade().is_none() {
                    return;
                }
                // 慢速 I/O 由 RemoteFileApi 在后台执行。服务端可能先于设置快照发现代次失效。
                match client.remote_file().upload(&device_id, &path, &remote_dir, revision).await {
                    Ok(_) => succeeded += 1,
                    Err(AppError::Cancelled) => {
                        let _ = this.update(cx, |view, cx| {
                            if view.remote_callback_current(&active, cx) {
                                view.set_busy_message(None, cx);
                            }
                        });
                        return;
                    }
                    Err(error) => failures.push((path, error.to_string())),
                }
            }
            let _ = this.update(cx, |view, cx| {
                if !view.remote_callback_current(&active, cx) {
                    return;
                }
                view.set_busy_message(None, cx);
                view.apply_upload_batch_result(
                    device_id, device_name, remote_dir, succeeded, failures, cx,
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
        let active = Arc::downgrade(&self.remote_revision);
        let remote_dir = self.remote_file_current_path.clone();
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
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |view, cx| {
                    if view.remote_callback_current(&active, cx) {
                        view.upload_remote_files_to_dir(device_id, remote_dir, paths, cx);
                    }
                });
            }
        })
        .detach();
    }
}
