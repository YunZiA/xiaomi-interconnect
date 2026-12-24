//! 剪贴板、互传、通知与文件管理共用的记录排版。虚拟列表的间距由行外层承担。

use super::{FONT_BODY_LG, FONT_CAPTION, RADIUS_CARD_LG};
use crate::gpui_app::theme::ThemePalette;
use gpui::{div, prelude::*, px, svg, Div, ElementId, FontWeight, Role, Stateful};

/// 两行文字的卡片高度下限及相邻卡片间距，单位为逻辑像素。
pub(crate) const RECORD_HEIGHT_PX: f32 = 64.0;
pub(crate) const RECORD_GAP_PX: f32 = 8.0;
/// 应用图标和文件图标共用的占位宽度（逻辑像素）。
pub(crate) const RECORD_ICON_PX: f32 = 36.0;
/// 卡片水平内边距（逻辑像素）。页标题、分组标题和首列图标从这里开始。
pub(crate) const RECORD_SIDE_PADDING_PX: f32 = 16.0;
pub(crate) const RECORD_CONTENT_GAP_PX: f32 = 12.0;
/// 图标后的行内文字相对卡片左缘的偏移（逻辑像素），供分隔线和进度条对齐。
pub(crate) const RECORD_TITLE_OFFSET_PX: f32 =
    RECORD_SIDE_PADDING_PX + RECORD_ICON_PX + RECORD_CONTENT_GAP_PX;

pub(crate) fn record_surface(palette: ThemePalette) -> Div {
    div()
        .w_full()
        .min_w_0()
        .rounded(px(RADIUS_CARD_LG))
        .bg(palette.elevated_bg)
}

/// 固定行高的列表可在外层约束高度，通知内容和验证码则允许向下撑开。
pub(crate) fn record_row(id: impl Into<ElementId>, palette: ThemePalette) -> Stateful<Div> {
    record_surface(palette)
        .id(id)
        .group("record-row")
        .min_h(px(RECORD_HEIGHT_PX))
        .px(px(RECORD_SIDE_PADDING_PX))
        .flex()
        .items_center()
        .gap(px(RECORD_CONTENT_GAP_PX))
        .hover(move |s| s.bg(palette.elevated_bg.blend(palette.surface_hover)))
        .active(move |s| s.bg(palette.elevated_bg.blend(palette.accent.opacity(0.08))))
}

pub(crate) fn record_text() -> Div {
    div().flex_1().min_w_0().flex().flex_col().gap_0p5()
}

pub(crate) fn record_title(palette: ThemePalette) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(px(FONT_BODY_LG))
        .line_height(px(20.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text_primary)
}

pub(crate) fn record_meta(palette: ThemePalette) -> Div {
    div()
        .min_w_0()
        .text_size(px(FONT_CAPTION))
        .line_height(px(18.0))
        .text_color(palette.text_muted.blend(palette.text_primary.opacity(0.24)))
}

/// 删除入口始终占位，只有悬停在所属记录上时才显示，避免其他操作横向移动。
pub(crate) fn record_delete_button(
    id: impl Into<ElementId>,
    label: &'static str,
    palette: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .group("record-delete")
        .size(px(28.0))
        .flex_shrink_0()
        .rounded_full()
        .cursor_pointer()
        .invisible()
        .group_hover("record-row", |s| s.visible())
        .hover(move |s| s.bg(palette.danger_bg))
        .flex()
        .items_center()
        .justify_center()
        .child(
            svg()
                .path("icons/trash.svg")
                .size(px(16.0))
                .text_color(palette.text_muted)
                .group_hover("record-delete", move |s| s.text_color(palette.danger)),
        )
}
