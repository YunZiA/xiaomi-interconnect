//! 笔记和待办共享的双栏布局。切换页面时保留相同的列表宽度与编辑区起点。

use gpui::{div, prelude::*, px, Context, Div, EventEmitter, MouseButton, Stateful};

use crate::gpui_app::components::{ui_button, ButtonSize, ButtonVariant, ToolHint, RADIUS_CONTROL};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{PageEvent, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::tr;

/// 两页的标题、搜索与列表共用同一宽度（逻辑像素），让长文件夹名给切换入口让位。
pub(super) fn list_width(layout: PageLayout) -> f32 {
    (layout.content_width * 0.32).round().clamp(206.0, 260.0)
}

pub(super) fn divider(layout: PageLayout, palette: ThemePalette) -> Div {
    div()
        .debug_selector(|| "editor-divider".into())
        .absolute()
        .top_0()
        .bottom_0()
        .left(layout.inset + px(list_width(layout)) + layout.inset * 0.6)
        .w(px(1.0))
        .bg(if palette.is_dark {
            palette.selection_overlay
        } else {
            palette.border
        })
}

/// 切换仍经过工作台导航，以便笔记的离开钩子处理未保存的编辑。
pub(super) fn heading<T: WorkspacePage + EventEmitter<PageEvent> + 'static>(
    layout: PageLayout,
    title: Div,
    target: SidebarNavItem,
    syncing: bool,
    palette: ThemePalette,
    cx: &Context<T>,
) -> Div {
    div()
        .w(px(list_width(layout)))
        .flex()
        .items_center()
        .gap_1()
        .child(title.min_w_0().flex_1())
        .child(
            ui_button(
                "editor-switch-page",
                target.label(),
                ButtonVariant::Subtle,
                ButtonSize::Sm,
                palette,
            )
            .px_2p5()
            .rounded_full()
            .debug_selector(|| "editor-switch-page".into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(PageEvent::Navigate(target)))),
        )
        .child(
            tool(
                "editor-sync",
                "notes/sync.svg",
                if syncing {
                    tr("正在同步", "Syncing")
                } else {
                    tr("同步云服务", "Sync Xiaomi Cloud")
                },
                if syncing {
                    palette.accent
                } else {
                    palette.text_secondary
                },
                palette,
            )
            .mr(px(-4.0))
            .on_click(cx.listener(|page, _, _, cx| page.refresh(cx))),
        )
}

/// GPUI 的 SVG 只绘制显式设置了前景色的图标，按钮自身负责提示与点击区域。
pub(super) fn tool(
    id: &'static str,
    icon: &'static str,
    hint: &'static str,
    tint: gpui::Hsla,
    palette: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .role(gpui::Role::Button)
        .aria_label(hint)
        .size(px(28.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(RADIUS_CONTROL))
        .cursor_pointer()
        .hover(move |s| s.bg(palette.surface_hover))
        .active(move |s| s.bg(palette.selection_overlay))
        .tooltip(move |_, cx| cx.new(|_| ToolHint(hint.into(), palette)).into())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(super::icon_svg(icon, 20.0, tint))
}

pub(super) fn body(layout: PageLayout, list: Div, editor: Div) -> Div {
    PageLayout::body()
        .px(layout.inset)
        .pb(layout.inset)
        .flex()
        .gap(layout.inset * 1.2)
        .child(
            list.debug_selector(|| "editor-list".into())
                .w(px(list_width(layout)))
                .flex_shrink_0()
                .h_full()
                .flex()
                .flex_col(),
        )
        .child(
            editor
                .debug_selector(|| "editor-content".into())
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col(),
        )
}
