//! 传输行。文件名与设备名可以截断，进度、结果和操作始终为独立区域。

use super::{actions::TransferAction, MiShareView};
use crate::application_api::{format_bytes, MiShareTransferView, TransferPhase};
use crate::gpui_app::assets::resolve_file_name_icon;
use crate::gpui_app::components::{
    record_delete_button, record_meta, record_text, record_title, ui_button, ui_danger_pill,
    ui_file_icon_box, ui_icon_button, ui_progress_bar, ButtonSize, ButtonVariant, FONT_CAPTION,
    RADIUS_CARD_LG, RECORD_CONTENT_GAP_PX, RECORD_HEIGHT_PX, RECORD_SIDE_PADDING_PX,
    RECORD_TITLE_OFFSET_PX,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, Context, Div, FontWeight, Role};

fn direction(item: &MiShareTransferView) -> String {
    match (item.is_inbound, item.peer_device_name.as_str()) {
        (true, "") => tr("接收", "Received").into(),
        (false, "") => tr("发送", "Sent").into(),
        (true, name) => match current_locale() {
            Locale::ZhCn => format!("来自 {name}"),
            Locale::EnUs => format!("From {name}"),
        },
        (false, name) => match current_locale() {
            Locale::ZhCn => format!("发往 {name}"),
            Locale::EnUs => format!("To {name}"),
        },
    }
}

fn details(item: &MiShareTransferView) -> String {
    let total = format_bytes(item.total_bytes);
    if item.is_complete || item.failed {
        return if item.time_label.is_empty() {
            total
        } else {
            format!("{total}  ·  {}", item.time_label)
        };
    }
    if item.transferred_bytes == 0 {
        return total;
    }
    let size = format!("{} / {total}", format_bytes(item.transferred_bytes));
    let speed = MiShareTransferView::format_speed(item.speed_bps);
    if speed.is_empty() {
        size
    } else {
        format!("{size}  ·  {speed}")
    }
}

fn metadata(item: &MiShareTransferView, palette: ThemePalette) -> Div {
    record_meta(palette)
        .w_full()
        .flex()
        .items_center()
        .gap_1()
        .child(div().min_w_0().truncate().child(direction(item)))
        .when(!item.transport_channel.is_empty(), |row| {
            row.child(div().min_w_0().truncate().child(format!(" ·  {}", item.transport_channel)))
        })
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .child(format!(" ·  {}", details(item))),
        )
}

fn status(label: impl Into<gpui::SharedString>, color: gpui::Hsla) -> Div {
    div()
        .whitespace_nowrap()
        .text_size(px(FONT_CAPTION))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(label.into())
}

impl MiShareView {
    pub(super) fn transfer_row(
        &self,
        idx: usize,
        item: &MiShareTransferView,
        first: bool,
        last: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let active = !item.is_complete && !item.failed;
        let summary = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(RECORD_CONTENT_GAP_PX))
            .child(
                ui_file_icon_box(resolve_file_name_icon(&item.file_name))
                    .debug_selector(|| format!("mishare-icon-{idx}")),
            )
            .child(
                record_text()
                    .child(
                        record_title(palette)
                            .debug_selector(|| format!("mishare-filename-{idx}"))
                            .child(item.file_name.clone()),
                    )
                    .child(metadata(item, palette)),
            )
            .child(self.row_actions(idx, item, palette, cx));

        div()
            .id(("mishare-transfer-row", idx))
            .group("record-row")
            .debug_selector(|| format!("mishare-transfer-{idx}"))
            .w_full()
            .relative()
            .h(px(if active { 84.0 } else { RECORD_HEIGHT_PX }))
            .px(px(RECORD_SIDE_PADDING_PX))
            .flex()
            .flex_col()
            .justify_center()
            .gap_2()
            .hover(move |style| style.bg(palette.surface_hover))
            .when(first && active, |row| row.rounded_t(px(RADIUS_CARD_LG)))
            .when(last, |row| row.rounded_b(px(RADIUS_CARD_LG)))
            .when(!first, |row| {
                row.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(RECORD_TITLE_OFFSET_PX))
                        .right_5()
                        .h(px(1.0))
                        .bg(palette.border.opacity(0.5)),
                )
            })
            .child(summary)
            .when(active, |row| {
                row.child(
                    div()
                        .debug_selector(|| format!("mishare-progress-{idx}"))
                        .pl(px(RECORD_TITLE_OFFSET_PX - RECORD_SIDE_PADDING_PX))
                        .w_full()
                        .child(ui_progress_bar(item.pct(), palette)),
                )
            })
    }

    fn row_actions(
        &self,
        idx: usize,
        item: &MiShareTransferView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let actions = div()
            .debug_selector(|| format!("mishare-actions-{idx}"))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2();
        let id = item.transfer_id.clone();
        if !item.is_complete && !item.failed {
            let label = if item.phase == TransferPhase::Transferring {
                format!("{}%", item.pct())
            } else {
                item.phase_label().to_string()
            };
            return actions.child(status(label, palette.text_secondary)).child(
                ui_icon_button(
                    ("mishare-row-cancel", idx),
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .role(Role::Button)
                .aria_label(tr("取消传输", "Cancel transfer"))
                .rounded_full()
                .bg(palette.subtle_btn_bg)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_action(TransferAction::Cancel(id.clone()), cx);
                })),
            );
        }

        // 预留次要操作的位置，悬停显示图标时文件名、主操作和状态均不移动。
        let actions = actions.flex_row_reverse();
        let actions = if item.failed {
            let label = item.phase_label();
            actions.child(match item.phase {
                TransferPhase::Cancelled => status(label, palette.device_connection),
                TransferPhase::OutcomeUnknown => status(label, palette.warning),
                _ => ui_danger_pill(label, palette).bg(palette.danger_bg.opacity(0.55)),
            })
        } else if let Some(path) = item.file_path.as_ref().filter(|path| path.is_file()) {
            // 旧记录可能没有本地路径，不能用接收目录中的同名文件替代。
            let file = path.clone();
            let parent = path.parent().map(|dir| dir.to_path_buf());
            actions
                .child(
                    ui_button(
                        ("mishare-row-open-file", idx),
                        tr("打开", "Open"),
                        ButtonVariant::Subtle,
                        ButtonSize::Sm,
                        palette,
                    )
                    .debug_selector(|| format!("mishare-open-{idx}"))
                    .text_color(palette.text_primary)
                    .rounded_full()
                    .px_4()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_path(&file, tr("文件", "file"), cx);
                    })),
                )
                .when_some(parent, |row, dir| {
                    row.child(
                        ui_icon_button(
                            ("mishare-row-open-dir", idx),
                            "icons/nav_files.svg",
                            palette.text_muted,
                            palette,
                        )
                        .role(Role::Button)
                        .debug_selector(|| format!("mishare-directory-{idx}"))
                        .aria_label(tr("打开所在目录", "Show in folder"))
                        .rounded_full()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_path(&dir, tr("目录", "folder"), cx);
                        })),
                    )
                })
        } else {
            actions.child(status(tr("文件不可用", "Unavailable"), palette.text_secondary))
        };
        actions.child(
            record_delete_button(
                ("mishare-row-delete", idx),
                tr("删除记录", "Delete transfer"),
                palette,
            )
                .debug_selector(|| format!("mishare-delete-{idx}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_action(TransferAction::Remove(id.clone()), cx);
                })),
        )
    }
}
