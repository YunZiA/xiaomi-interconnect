//! 相册传输任务列表。

use super::super::{format_bytes, format_timestamp_ms};
use super::{CloudGalleryView, PageLayout};
use crate::application_api::SystemApi;
use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_LG, FONT_BODY_SM};
use crate::gpui_app::components::{
    scroll_view, ui_button, ui_empty_state_card, ui_segmented_control, ButtonSize, ButtonVariant,
    SegmentedOption, SegmentedSize,
};
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    div, prelude::*, px, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled,
};

impl CloudGalleryView {
    pub(super) fn render_gallery_transfers_panel(
        &self,
        palette: ThemePalette,
        layout: PageLayout,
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
                layout.filters()
                    .justify_between()
                    .child(ui_segmented_control(
                            SegmentedSize::Sm,
                            false,
                            palette,
                            [
                                (0u8, tr!(gallery::downloading_status).to_string()),
                                (1u8, tr!(gallery::uploading).to_string()),
                                (
                                    2u8,
                                    if done_count > 0 {
                                        tr!(gallery::completed_count, done_count)
                                    } else {
                                        tr!(gallery::completed).to_string()
                                    },
                                ),
                            ]
                            .into_iter()
                            .map(|(idx, label)| SegmentedOption {
                                id: ("transfer-tab", idx as usize).into(),
                                label: label.into(),
                                selected: active_tab == idx,
                                on_click: Box::new(cx.listener(move |this, _, _, cx| {
                                    this.transfer_subtab = idx;
                                    cx.notify();
                                })),
                            })
                            .collect(),
                    ))
                    .when(!self.cloud_snapshot(cx).transfers.is_empty(), |row| {
                        row.child(
                            ui_button(
                                "gal-transfers-clear-btn",
                                tr!(gallery::clear_list),
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_cloud(cx, false, |snapshot| {
                                    snapshot.transfers.clear();
                                });
                                this.persist_cloud(cx);
                                this.show_toast(
                                    tr!(gallery::transfer_list_cleared),
                                    cx,
                                );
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
                            .px(layout.inset)
                            .pb_3()
                            .gap_1()
                            .when(transfers.is_empty(), |col| {
                                let title = match active_tab {
                                    0 => tr!(gallery::no_downloads),
                                    1 => tr!(gallery::no_uploads),
                                    _ => tr!(gallery::no_transfers),
                                };
                                col.child(ui_empty_state_card(title, "", true, palette))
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
                                                tr!(gallery::uploaded)
                                            } else {
                                                tr!(gallery::downloaded)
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
                                                tr!(common::open),
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Err(err) =
                                                        SystemApi::open_local_path(&path)
                                                    {
                                                        this.show_toast(
                                                            tr!(gallery::open_file_failed, err),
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
