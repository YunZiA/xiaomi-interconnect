//! 文件行保存绘制时的设备与路径。列表索引只用于控件标识，行内操作不会打开所在目录。

use super::{NameEdit, RemoteFilesView};
use crate::application_api::{format_bytes, RemoteFileCategory, RemoteFileEntry};
use crate::gpui_app::assets::{file_type_icon, resolve_file_name_icon_opt};
use crate::gpui_app::components::{
    record_delete_button, record_meta, record_row, record_text, record_title, ui_button,
    ui_file_icon_box, ui_icon_button, ButtonSize, ButtonVariant, IconButtonExt,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::tr;
use gpui::{div, prelude::*, Context, Div, MouseButton, SharedString, Stateful};

fn icon(entry: &RemoteFileEntry) -> SharedString {
    if entry.is_dir {
        return file_type_icon("folder.png");
    }
    resolve_file_name_icon_opt(&entry.name).unwrap_or_else(|| {
        file_type_icon(match entry.category {
            RemoteFileCategory::Image => "image.png",
            RemoteFileCategory::Video => "video.png",
            RemoteFileCategory::Audio => "audio.png",
            RemoteFileCategory::Document => "word.png",
            RemoteFileCategory::Archive => "archive.png",
            RemoteFileCategory::All => "default.png",
        })
    })
}

fn metadata(entry: &RemoteFileEntry, show_parent: bool) -> String {
    let summary = if entry.is_dir {
        tr("文件夹", "Folder").to_owned()
    } else {
        format_bytes(entry.size)
    };
    if show_parent && !entry.parent_path.is_empty() {
        format!("{summary} · {}", entry.parent_path)
    } else {
        summary
    }
}

impl RemoteFilesView {
    pub(super) fn file_row(
        &self,
        idx: usize,
        entry: &RemoteFileEntry,
        device_id: &str,
        show_parent: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        record_row(("rf-entry-row", idx), palette)
            .debug_selector(|| format!("rf-row-{idx}"))
            .h_full()
            .when(entry.is_dir, |row| {
                let device = device_id.to_owned();
                let path = entry.path.clone();
                row.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_remote_directory(device.clone(), path.clone(), cx);
                    }))
            })
            .child(ui_file_icon_box(icon(entry)).debug_selector(|| format!("rf-icon-{idx}")))
            .child(
                record_text()
                    .child(
                        record_title(palette)
                            .debug_selector(|| format!("rf-name-{idx}"))
                            .child(entry.name.clone()),
                    )
                    .child(
                        record_meta(palette)
                            .debug_selector(|| format!("rf-meta-{idx}"))
                            .truncate()
                            .child(metadata(entry, show_parent)),
                    ),
            )
            .child(self.file_actions(idx, entry, device_id, palette, cx))
    }

    fn file_actions(
        &self,
        idx: usize,
        entry: &RemoteFileEntry,
        device_id: &str,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let writeback = entry
            .mirror_resource_url
            .as_ref()
            .zip(entry.local_cache_path.as_ref());
        let rename = NameEdit::Rename {
            device: device_id.to_owned(),
            source: entry.path.clone(),
        };
        let key = format!("rf_del:{}", entry.path);
        let delete_id = ("rf-del-entry-btn", idx);
        let delete = if self.confirm.is_confirming(&key) {
            ui_button(
                delete_id,
                tr("确认删除", "Confirm Delete"),
                ButtonVariant::DangerTint,
                ButtonSize::Sm,
                palette,
            )
            .rounded_full()
            .debug_selector(|| format!("rf-confirm-delete-{idx}"))
        } else {
            record_delete_button(delete_id, tr("删除", "Delete"), palette)
                .with_hint(tr("删除", "Delete"), palette)
                .debug_selector(|| format!("rf-delete-{idx}"))
        };
        let device = device_id.to_owned();
        let path = entry.path.clone();
        let is_dir = entry.is_dir;
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when_some(writeback, |row, (url, cache)| {
                let url = url.clone();
                let cache = cache.clone();
                row.child(
                    ui_button(
                        ("rf-wb-file-btn", idx),
                        tr("写回", "Save Back"),
                        ButtonVariant::Subtle,
                        ButtonSize::Sm,
                        palette,
                    )
                    .rounded_full()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.writeback_remote_file(url.clone(), cache.clone(), cx);
                    })),
                )
            })
            .when(!is_dir, |row| {
                let device = device.clone();
                let path = path.clone();
                row.child(
                    ui_icon_button(
                        ("rf-dl-file-btn", idx),
                        "icons/download.svg",
                        palette.text_secondary,
                        palette,
                    )
                    .with_hint(tr("下载文件", "Download file"), palette)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.download_remote_file(device.clone(), path.clone(), cx);
                    })),
                )
            })
            .child(
                ui_button(
                    ("rf-rename-entry-btn", idx),
                    tr("重命名", "Rename"),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    palette,
                )
                .debug_selector(|| format!("rf-rename-{idx}"))
                .rounded_full()
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.edit_name(rename.clone(), window, cx);
                })),
            )
            .child(delete.on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if this.request_confirm(key.clone(), cx) {
                    this.delete_remote_entry(device.clone(), path.clone(), is_dir, cx);
                }
            })))
    }
}
