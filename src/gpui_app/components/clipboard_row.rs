//! 剪贴板摘要行：通过动作回调供历史列表和设备详情共同使用，不持有页面状态。

use super::{
    record_meta, record_row, record_text, record_title, ui_file_icon_box, ui_icon_button,
    FONT_BODY_COMPACT, FONT_CAPTION, RADIUS_MD, RECORD_HEIGHT_PX,
};
use crate::application_api::ClipboardItemView;
use crate::gpui_app::{assets::resolve_clipboard_item_icon, theme::ThemePalette};
use gpui::{div, img, prelude::*, px, Context, IntoElement, MouseButton, Role};

/// 设备详情已经限定了来源，仅在跨设备列表中显示来源名称。
pub(crate) enum ClipboardRowScope {
    AllDevices,
    SingleDevice,
}

impl ClipboardRowScope {
    /// 实际可点击的高度，不含主列表中卡片之间的间距。
    pub(crate) fn row_height(&self) -> gpui::Pixels {
        match self {
            Self::AllDevices => px(RECORD_HEIGHT_PX),
            Self::SingleDevice => px(36.0),
        }
    }
}

/// 点击整行复制，星标与详情单独处理点击，不触发复制。
pub(crate) fn render_clipboard_row<T: 'static>(
    item: ClipboardItemView,
    scope: ClipboardRowScope,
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
    let single_device = matches!(scope, ClipboardRowScope::SingleDevice);
    let meta_color = if single_device && palette.is_dark {
        palette.text_secondary
    } else {
        palette.text_muted
    };
    let meta_text = if single_device || item.source_short.trim().is_empty() {
        item.relative_time()
    } else {
        format!("{} · {}", item.localized_source_short(), item.relative_time())
    };
    let row_id = ("res-clip-row", id as usize);
    let preview = item.single_line_preview;
    let row = match scope {
        ClipboardRowScope::AllDevices => record_row(row_id, palette)
            .child(
                ui_file_icon_box(type_icon_path).debug_selector(|| format!("clipboard-icon-{id}")),
            )
            .child(
                record_text()
                    .child(
                        record_title(palette)
                            .debug_selector(|| format!("clipboard-content-{id}"))
                            .child(preview),
                    )
                    .child(
                        record_meta(palette)
                            .debug_selector(|| format!("clipboard-meta-{id}"))
                            .truncate()
                            .child(meta_text),
                    ),
            ),
        ClipboardRowScope::SingleDevice => div()
            .id(row_id)
            .w_full()
            .px_4()
            .rounded(px(RADIUS_MD))
            .hover(move |s| s.bg(palette.surface_hover))
            .flex()
            .items_center()
            .gap_3()
            .child(
                img(type_icon_path)
                    .size(px(18.0))
                    .flex_shrink_0()
                    .object_fit(gpui::ObjectFit::Contain),
            )
            .child(
                div()
                    .debug_selector(|| format!("clipboard-content-{id}"))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(palette.text_primary)
                    .child(preview),
            )
            .child(
                div()
                    .debug_selector(|| format!("clipboard-meta-{id}"))
                    .flex_shrink_0()
                    .max_w(px(150.0))
                    .truncate()
                    .text_size(px(FONT_CAPTION))
                    .text_color(meta_color)
                    .child(meta_text),
            ),
    };
    let (star_icon, star_color, star_label) = if item.is_favorite {
        (
            "icons/star_filled.svg",
            palette.favorite_star,
            crate::i18n::tr("取消收藏", "Remove Favorite"),
        )
    } else {
        ("icons/star.svg", meta_color, crate::i18n::tr("收藏", "Favorite"))
    };
    row.debug_selector(|| format!("clipboard-row-{id}"))
        .h(scope.row_height())
        .overflow_hidden()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            copy(this, item_for_copy.clone(), cx);
        }))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    ui_icon_button(("fav-star", id as usize), star_icon, star_color, palette)
                        .debug_selector(|| format!("clipboard-favorite-{id}"))
                        .role(Role::Button)
                        .aria_label(star_label)
                        .when(single_device, |button| button.size(px(24.0)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            favorite(this, id, cx);
                        })),
                )
                .child(
                    ui_icon_button(
                        ("clip-row-detail-btn", id as usize),
                        "icons/info.svg",
                        meta_color,
                        palette,
                    )
                    .debug_selector(|| format!("clipboard-detail-{id}"))
                    .role(Role::Button)
                    .aria_label(crate::i18n::tr("查看详情", "View Details"))
                    .when(single_device, |button| button.size(px(24.0)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        detail(this, item_for_detail.clone(), cx);
                    })),
                ),
        )
}
