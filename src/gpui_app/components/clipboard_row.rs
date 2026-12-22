//! 剪贴板摘要行：通过动作回调供历史列表和设备详情共同使用，不持有页面状态。

use crate::gpui_app::components::tokens::{FONT_CAPTION, FONT_MD, RADIUS_MD, RADIUS_SM};
use super::ui_detail_icon_button;
use crate::application_api::ClipboardItemView;
use crate::gpui_app::{assets::resolve_clipboard_item_icon, theme::ThemePalette};
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, svg,
};

/// 剪贴板单行：整行点击直接复制（核心高频动作），右侧合并来源时间与星标/详情图标。
pub(crate) fn render_clipboard_row<T: 'static>(
    item: ClipboardItemView,
    palette: ThemePalette,
    cx: &mut Context<T>,
    copy: fn(&mut T, ClipboardItemView, &mut Context<T>),
    favorite: fn(&mut T, i64, &mut Context<T>),
    detail: fn(&mut T, ClipboardItemView, &mut Context<T>),
) -> impl IntoElement {
    let id = item.id;
    let item_for_copy = item.clone();
    let item_for_detail = item.clone();

    let type_icon_path = resolve_clipboard_item_icon(&item);
    let single_line_preview = item.single_line_preview.clone();
    let meta_text = if item.source_short.trim().is_empty() {
        item.relative_time()
    } else {
        format!("{} · {}", item.source_short, item.relative_time())
    };

    div()
        .id(("res-clip-row", id as usize))
        .w_full()
        .h(px(40.0))
        .px_3()
        .rounded(px(RADIUS_MD))
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| s.bg(palette.surface_hover))
        .on_click(cx.listener(move |this, _, _, cx| {
            copy(this, item_for_copy.clone(), cx);
        }))
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap_2p5()
                .child(
                    img(type_icon_path)
                        .w(px(22.0))
                        .h(px(22.0))
                        .flex_shrink_0()
                        .object_fit(gpui::ObjectFit::Contain),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .line_clamp(1)
                        .text_size(px(FONT_MD))
                        .text_color(palette.text_primary)
                        .child(single_line_preview),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .max_w(px(150.0))
                        .truncate()
                        .pr_1()
                        .text_size(px(FONT_CAPTION))
                        .text_color(palette.text_muted)
                        .child(meta_text),
                )
                .child(
                    div()
                        .id(("fav-star", id as usize))
                        .w(px(24.0))
                        .h(px(24.0))
                        .flex_shrink_0()
                        .rounded(px(RADIUS_SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.surface_subtle))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            favorite(this, id, cx);
                        }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(if item.is_favorite {
                                    "icons/star_filled.svg"
                                } else {
                                    "icons/star.svg"
                                })
                                .size(px(14.5))
                                .text_color(if item.is_favorite {
                                    palette.favorite_star
                                } else {
                                    palette.text_muted.opacity(0.65).into()
                                }),
                        ),
                )
                .child(
                    ui_detail_icon_button(("clip-row-detail-btn", id as usize), palette)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            detail(this, item_for_detail.clone(), cx);
                        })),
                ),
        )
}
