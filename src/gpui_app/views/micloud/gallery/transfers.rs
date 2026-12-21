//! 相册传输任务列表。

use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_LG, FONT_BODY_SM, FONT_MD, FONT_TITLE};
use super::CloudGalleryView;
use super::super::{format_bytes, format_timestamp_ms};
use crate::gpui_app::backend::DaemonClient;
use crate::gpui_app::components::{ButtonSize, ButtonVariant, scroll_view, ui_button};
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px,
};

impl CloudGalleryView {
    pub(super) fn render_gallery_transfers_panel(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_tab = self.transfer_subtab;
        let transfers: Vec<_> = self
            .cloud_snapshot(cx)
            .transfers
            .iter()
            .filter(|t| match active_tab {
                0 => !t.is_upload && t.status != "completed",
                1 => t.is_upload && t.status != "completed",
                _ => t.status == "completed",
            })
            .cloned()
            .collect();
        let done_count = self
            .cloud_snapshot(cx)
            .transfers
            .iter()
            .filter(|t| t.status == "completed")
            .count();

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px_7()
                    .pb_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div().flex().items_center().gap_7().children(
                            [
                                (0u8, "正在下载".to_string()),
                                (1u8, "正在上传".to_string()),
                                (
                                    2u8,
                                    if done_count > 0 {
                                        format!("传输完成 ({done_count})")
                                    } else {
                                        "传输完成".to_string()
                                    },
                                ),
                            ]
                            .into_iter()
                            .map(|(idx, label)| {
                                let sel = active_tab == idx;
                                div()
                                    .id(("transfer-tab", idx as usize))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.transfer_subtab = idx;
                                        cx.notify();
                                    }))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(FONT_TITLE))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(if sel {
                                                palette.text_primary
                                            } else {
                                                palette.text_muted
                                            })
                                            .child(label),
                                    )
                                    .child(div().mt_1().w(px(36.0)).h(px(2.0)).rounded_full().bg(
                                        if sel {
                                            palette.accent_solid
                                        } else {
                                            gpui::transparent_black()
                                        },
                                    ))
                            }),
                        ),
                    )
                    .when(!self.cloud_snapshot(cx).transfers.is_empty(), |row| {
                        row.child(
                            ui_button(
                                "gal-transfers-clear-btn",
                                "清空列表",
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_cloud(cx, false, |snapshot| {
                                    snapshot.transfers.clear();
                                });
                                this.persist_cloud(cx);
                                this.show_toast("已清空传输记录", cx);
                                cx.notify();
                            })),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "gal-transfers-scroll",
                        div()
                            .w_full()
                            .px_7()
                            .py_3()
                            .gap_1()
                            .when(transfers.is_empty(), |col| {
                                col.child(
                                    div()
                                        .w_full()
                                        .py_24()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(FONT_MD))
                                        .text_color(palette.text_muted)
                                        .child(match active_tab {
                                            0 => "暂无下载记录",
                                            1 => "暂无上传记录",
                                            _ => "暂无传输记录",
                                        }),
                                )
                            })
                            .children(transfers.into_iter().enumerate().map(|(idx, task)| {
                                let local_file = task.local_path.clone().filter(|p| p.exists());
                                div()
                                    .id(("gal-transfer-row", idx))
                                    .w_full()
                                    .h(px(52.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(FONT_BODY_LG))
                                            .text_color(palette.text_primary)
                                            .child(task.file_name),
                                    )
                                    .child(
                                        div()
                                            .w(px(84.0))
                                            .text_size(px(FONT_BODY_COMPACT))
                                            .text_color(palette.text_muted)
                                            .child(format_bytes(task.size)),
                                    )
                                    .child(
                                        div()
                                            .w(px(76.0))
                                            .text_size(px(FONT_BODY_COMPACT))
                                            .text_color(palette.text_secondary)
                                            .child(if task.is_upload {
                                                "上传完成"
                                            } else {
                                                "下载完成"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .w(px(130.0))
                                            .text_size(px(FONT_BODY_SM))
                                            .text_color(palette.text_muted)
                                            .child(format_timestamp_ms(task.finished_at)),
                                    )
                                    .when_some(local_file, |row, path| {
                                        row.child(
                                            ui_button(
                                                ("gal-transfer-open", idx),
                                                "打开",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Err(err) =
                                                        DaemonClient::open_local_path(&path)
                                                    {
                                                        this.show_toast(
                                                            format!("打开文件失败：{err}"),
                                                            cx,
                                                        );
                                                    }
                                                }),
                                            ),
                                        )
                                    })
                            })),
                    )),
            )
    }
}
