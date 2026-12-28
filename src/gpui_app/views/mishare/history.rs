//! 传输队列和历史共用快照下标，筛选统一使用分段控件并支持标题栏吸顶复用。

use super::{actions::TransferAction, MiShareView};
use crate::application_api::MiShareTransferView;
use crate::gpui_app::components::{
    ui_clear_history_button_with_scope, ui_section_title, ui_segmented_control, SegmentedOption,
    SegmentedSize, FONT_CAPTION, FONT_TITLE, PAGE_CONTROL_HEIGHT_PX, RECORD_SIDE_PADDING_PX,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, Context, Div, FontWeight, Role};

/// 吸顶及常规「传输记录」标题筛选栏的统一高度（逻辑像素）。
pub(super) const STICKY_HEADER_HEIGHT_PX: f32 = 44.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryFilter {
    All,
    Sent,
    Received,
}

impl HistoryFilter {
    fn matches(self, item: &MiShareTransferView) -> bool {
        match self {
            Self::All => true,
            Self::Sent => !item.is_inbound,
            Self::Received => item.is_inbound,
        }
    }
}

pub(super) struct TransferList {
    pub(super) active: Vec<usize>,
    pub(super) history: Vec<usize>,
}

impl TransferList {
    pub(super) fn new(transfers: &[MiShareTransferView], filter: HistoryFilter) -> Self {
        let mut active = Vec::new();
        let mut history = Vec::new();
        for (idx, item) in transfers.iter().enumerate() {
            if !item.is_complete && !item.failed {
                active.push(idx);
            } else if filter.matches(item) {
                history.push(idx);
            }
        }
        Self { active, history }
    }
}

impl MiShareView {
    fn history_filters(
        &self,
        sticky: bool,
        expose_selectors: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let ids = if sticky {
            [
                (HistoryFilter::All, tr("全部", "All"), "mishare-sticky-all"),
                (HistoryFilter::Sent, tr("发送", "Sent"), "mishare-sticky-sent"),
                (
                    HistoryFilter::Received,
                    tr("接收", "Received"),
                    "mishare-sticky-received",
                ),
            ]
        } else {
            [
                (HistoryFilter::All, tr("全部", "All"), "mishare-all"),
                (HistoryFilter::Sent, tr("发送", "Sent"), "mishare-sent"),
                (HistoryFilter::Received, tr("接收", "Received"), "mishare-received"),
            ]
        };
        let options = ids
            .into_iter()
            .map(|(filter, label, id)| {
                let weak = cx.weak_entity();
                SegmentedOption {
                    id: id.into(),
                    label: label.into(),
                    selected: self.filter == filter,
                    on_click: Box::new(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if this.filter != filter {
                                this.filter = filter;
                                this.confirm.clear();
                                this.list.top();
                                cx.notify();
                            }
                        });
                    }),
                }
            })
            .collect();
        div()
            .when(expose_selectors, |el| {
                el.debug_selector(|| "mishare-filters".into())
            })
            .flex_shrink_0()
            .child(ui_segmented_control(
                SegmentedSize::PageInline,
                false,
                palette,
                options,
            ))
    }

    #[allow(clippy::too_many_arguments)]
    fn history_bar(
        &self,
        count: usize,
        has_history: bool,
        collapsed_at_bottom: bool,
        sticky: bool,
        expose_selectors: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let confirming = self.confirm.is_confirming("clear_mishare");
        let left = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .gap_2()
            .child(
                ui_section_title(tr("传输记录", "Transfers"), palette)
                    .when(expose_selectors, |title| {
                        title.debug_selector(|| "mishare-history-title".into())
                    })
                    .text_size(px(FONT_TITLE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary),
            )
            .when(has_history, |bar| {
                bar.child(
                    div()
                        .text_size(px(FONT_CAPTION))
                        .text_color(palette.text_muted)
                        .child(count.to_string()),
                )
            });
        let left = if collapsed_at_bottom && !sticky {
            left.id("mishare-expand-history")
                .role(Role::Button)
                .aria_label(tr("回到传输记录", "Back to transfers"))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.set_expanded(false, cx)))
                .into_any_element()
        } else {
            left.into_any_element()
        };

        let right = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .when(has_history, |actions| {
                actions.child(self.history_filters(sticky, expose_selectors, palette, cx))
            })
            // 服务的清空命令作用于所有历史，避免在筛选视图误删未显示的记录。
            .when(count > 0 && self.filter == HistoryFilter::All, |actions| {
                let clear_id = if sticky {
                    "mishare-sticky-clear-transfers-btn"
                } else {
                    "mishare-clear-transfers-btn"
                };
                let confirm_label = match current_locale() {
                    Locale::ZhCn => format!("确认清空全部 {count} 条记录"),
                    Locale::EnUs => format!("Clear All {count} Transfers"),
                };
                actions.child(
                    ui_clear_history_button_with_scope(
                        clear_id,
                        tr("清空传输记录", "Clear transfer history"),
                        confirm_label,
                        confirming,
                        palette,
                    )
                    .when(expose_selectors, |btn| {
                        btn.debug_selector(|| "mishare-clear".into())
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.run_action(TransferAction::ClearHistory, cx);
                    })),
                )
            });

        div()
            .when(expose_selectors, |bar| {
                bar.debug_selector(|| "mishare-history-header".into())
            })
            .w_full()
            .h(px(PAGE_CONTROL_HEIGHT_PX))
            .flex()
            .items_center()
            .gap_3()
            .child(left)
            .child(right)
    }

    pub(super) fn active_section(
        &self,
        transfers: &[MiShareTransferView],
        rows: &TransferList,
        has_history: bool,
        has_grip: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if rows.active.is_empty() {
            return None;
        }
        let section = div()
            .w_full()
            .flex()
            .flex_col()
            .children(rows.active.iter().enumerate().map(|(position, &idx)| {
                self.transfer_row(
                    idx,
                    &transfers[idx],
                    position == 0 && !has_grip,
                    !has_history && position + 1 == rows.active.len(),
                    palette,
                    cx,
                )
            }))
            .when(has_history, |col| {
                col.child(
                    div()
                        .w_full()
                        .px_5()
                        .child(div().w_full().h(px(1.0)).bg(palette.border.opacity(0.6))),
                )
            });
        Some(section)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn history_header_section(
        &self,
        count: usize,
        has_history: bool,
        below_grip: bool,
        collapsed_at_bottom: bool,
        sticky: bool,
        expose_selectors: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .w_full()
            .px(px(RECORD_SIDE_PADDING_PX))
            .when(sticky, |el| {
                el.h(px(STICKY_HEADER_HEIGHT_PX))
                    .bg(palette.elevated_bg)
                    .border_b_1()
                    .border_color(palette.border.opacity(0.7))
                    .flex()
                    .items_center()
            })
            .when(!sticky && below_grip, |el| el.pb_2())
            .when(!sticky && !below_grip, |el| el.py_2())
            .child(self.history_bar(
                count,
                has_history,
                collapsed_at_bottom,
                sticky,
                expose_selectors,
                palette,
                cx,
            ))
    }

    pub(super) fn empty_history_section(&self, palette: ThemePalette) -> Div {
        let label = match self.filter {
            HistoryFilter::All => tr("暂无传输记录", "No transfers yet"),
            HistoryFilter::Sent => tr("暂无发送记录", "No sent files"),
            HistoryFilter::Received => tr("暂无接收记录", "No received files"),
        };
        let hint = if self.filter == HistoryFilter::All {
            tr(
                "点击上方设备，或将文件拖到设备上即可发送",
                "Click a device above or drop files onto it to send",
            )
        } else {
            ""
        };
        PageLayout::empty_state(SidebarNavItem::MiShare, label, hint, palette)
            .debug_selector(|| "mishare-empty-history".into())
    }
}
