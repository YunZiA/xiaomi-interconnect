//! 目录创建与重命名共用一个编辑框。搜索和分类页中的条目可能来自不同的父目录。

use super::*;
use crate::gpui_app::components::record_surface;
use crate::i18n::{current_locale, tr, Locale};

#[derive(Clone)]
pub(super) enum NameEdit {
    Create { device: String, parent: String },
    Rename { device: String, source: String },
}

impl NameEdit {
    fn device(&self) -> &str {
        match self {
            Self::Create { device, .. } | Self::Rename { device, .. } => device,
        }
    }

    fn destination(&self, input: &str) -> Result<String, &'static str> {
        let name = input.trim();
        if name.is_empty() || matches!(name, "." | "..") {
            return Err(tr("请输入有效名称", "Please enter a valid name"));
        }
        if input
            .chars()
            .any(|c| c.is_control() || r#"/\:*?"<>|;"#.contains(c))
        {
            return Err(tr(
                "名称不能包含路径分隔符、控制字符或特殊符号",
                "Name cannot contain path separators, control characters, or special symbols",
            ));
        }
        let parent = match self {
            Self::Create { parent, .. } => parent.clone(),
            Self::Rename { source, .. } => {
                if source.contains('\\') || source.trim_end() != source {
                    return Err(tr(
                        "原文件路径包含无法安全处理的字符",
                        "Original file path contains unsupported characters",
                    ));
                }
                crate::application_api::parent_remote_path(source)
            }
        };
        let path = format!("{parent}/{name}");
        if matches!(self, Self::Rename { source, .. } if source == &path) {
            return Err(tr("请输入不同的名称", "Please enter a different name"));
        }
        Ok(path)
    }
}

impl RemoteFilesView {
    pub(super) fn edit_name(
        &mut self,
        edit: NameEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if edit.device().is_empty() || self.remote_file_device_id.as_deref() != Some(edit.device())
        {
            self.show_toast(tr("请先选择设备", "Please select a device first"), cx);
            return;
        }
        self.confirm.clear();
        let initial = match &edit {
            NameEdit::Create { .. } => "",
            NameEdit::Rename { source, .. } => source.rsplit('/').next().unwrap_or_default(),
        };
        self.name_input
            .update(cx, |i, cx| i.set_text_silent(initial.to_string(), cx));
        self.name_edit = Some(edit);
        window.focus(&self.name_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn name_editor(
        &self,
        edit: &NameEdit,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let label = match edit {
            NameEdit::Create { .. } => tr("创建文件夹", "Create Folder"),
            NameEdit::Rename { .. } => tr("确认重命名", "Rename"),
        };
        record_surface(palette).px_4().py_2().child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w_0().child(self.name_input.clone()))
                .child(
                    ui_button(
                        "rf-name-confirm",
                        label,
                        ButtonVariant::Primary,
                        ButtonSize::Sm,
                        palette,
                    )
                    .rounded_full()
                    .on_click(cx.listener(|this, _, _, cx| this.submit_name(cx))),
                )
                .child(
                    ui_button(
                        "rf-name-cancel",
                        tr("取消", "Cancel"),
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        palette,
                    )
                    .rounded_full()
                    .debug_selector(|| "rf-name-cancel".into())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.name_edit = None;
                        cx.notify();
                    })),
                ),
        )
    }

    pub(super) fn submit_name(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.name_edit.as_ref() else {
            return;
        };
        let device = edit.device().to_string();
        let account = self.account_generation;
        if self.remote_file_device_id.as_ref() != Some(&device)
            || self.runtime.read(cx).account_generation() != account
        {
            self.name_edit = None;
            cx.notify();
            return;
        }
        let destination = match edit.destination(&self.name_input.read(cx).text()) {
            Ok(path) => path,
            Err(message) => return self.show_toast(message, cx),
        };
        if self
            .remote_file_entries
            .iter()
            .any(|e| e.path == destination)
        {
            self.show_toast(
                tr("目标已存在，请换一个名称", "Target already exists; choose another name"),
                cx,
            );
            return;
        }
        let action = match edit {
            NameEdit::Create { .. } => tr("创建文件夹", "Create folder"),
            NameEdit::Rename { .. } => tr("重命名", "Rename"),
        };
        let edit = edit.clone();
        let generation = self.begin_request(cx);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = match &edit {
                NameEdit::Create { .. } => {
                    client
                        .remote_file()
                        .mkdir(device.clone(), destination)
                        .await
                }
                NameEdit::Rename { source, .. } => {
                    client
                        .remote_file()
                        .rename(device.clone(), source.clone(), destination)
                        .await
                }
            };
            let _ = this.update(cx, |this, cx| {
                if !this.finish_request(generation, cx) {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("{action}成功"),
                                Locale::EnUs => format!("{action} succeeded"),
                            },
                            cx,
                        );
                        this.refresh_if_current(device, cx);
                    }
                    Err(error) => {
                        if this.name_edit.is_none() {
                            this.name_edit = Some(edit);
                        }
                        this.report_error(action, error, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_api::AppSnapshot;
    use crate::gpui_app::store::test_support::TestBackend;

    #[gpui::test]
    fn clicking_directory_rename_focuses_editor_without_opening_directory(
        cx: &mut gpui::TestAppContext,
    ) {
        let backend = TestBackend::new();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            let mut view = RemoteFilesView::new(services, cx);
            view.remote_file_device_id = Some("fixture-peer".into());
            view.remote_file_entries = Arc::new(vec![crate::application_api::RemoteFileEntry {
                name: "测试目录".into(),
                path: "/sdcard/测试目录".into(),
                parent_path: "/sdcard".into(),
                is_dir: true,
                size: 0,
                category: RemoteFileCategory::All,
                mirror_resource_url: None,
                local_cache_path: None,
            }]);
            view
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("rf-rename-0").unwrap();
        cx.simulate_click(button.center(), Default::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert!(matches!(view.name_edit, Some(NameEdit::Rename { .. })));
            assert_eq!(view.remote_file_current_path, "/sdcard");
            assert_eq!(view.name_input.read(cx).text(), "测试目录");
            assert!(view.name_input.read(cx).focus_handle(cx).is_focused(window));
        });
        let cancel = cx.debug_bounds("rf-name-cancel").unwrap();
        cx.simulate_click(cancel.center(), Default::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.name_edit.is_none()));
    }

    #[gpui::test]
    fn rename_uses_row_parent_and_cancels_on_navigation(cx: &mut gpui::TestAppContext) {
        let backend = TestBackend::new();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            RemoteFilesView::new(services, cx)
        });
        view.update_in(cx, |view, window, cx| {
            view.remote_file_device_id = Some("fixture-peer".into());
            let edit = NameEdit::Rename {
                device: "fixture-peer".into(),
                source: "/sdcard/示例/旧.txt".into(),
            };
            assert_eq!(edit.destination("新.txt").unwrap(), "/sdcard/示例/新.txt");
            for invalid in [" ", ".", "..", "旧.txt", "a/b", r"a\b", "a;b", "a\n", "*"] {
                assert!(edit.destination(invalid).is_err());
            }
            view.edit_name(edit.clone(), window, cx);
            assert_eq!(view.name_input.read(cx).text(), "旧.txt");
            assert!(view.handle_escape(window, cx));
            assert!(view.name_edit.is_none());
            view.edit_name(edit, window, cx);
            view.begin_request(cx);
            assert!(view.name_edit.is_none());
        });
    }
}
