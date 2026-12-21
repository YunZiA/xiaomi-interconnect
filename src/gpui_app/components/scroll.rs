//! 滚动视口、固定行高虚拟滚动列表与滚动位置复位辅助。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;

use gpui::{
    App, Div, InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle, Stateful,
    StatefulInteractiveElement, Styled, UniformListScrollHandle, Window, div, point, px,
    uniform_list,
};
use crate::gpui_app::theme::{ThemePalette, current_theme_mode};

thread_local! {
    static SCROLL_HANDLES: RefCell<BTreeMap<&'static str, ScrollHandle>> =
        const { RefCell::new(BTreeMap::new()) };
    static UNIFORM_SCROLL_HANDLES: RefCell<BTreeMap<&'static str, UniformListScrollHandle>> =
        const { RefCell::new(BTreeMap::new()) };
}

/// 将指定 ID 的滚动容器（普通 `scroll_view` 或虚拟列表 `virtual_scroll_list`）滚动偏移复位至顶部。
pub fn reset_scroll(id: &'static str) {
    SCROLL_HANDLES.with(|map| {
        if let Some(handle) = map.borrow().get(id) {
            handle.set_offset(point(px(0.0), px(0.0)));
        }
    });
    UNIFORM_SCROLL_HANDLES.with(|map| {
        if let Some(uhandle) = map.borrow().get(id) {
            let mut state = uhandle.0.borrow_mut();
            state.deferred_scroll_to_item = None;
            state.base_handle.set_offset(point(px(0.0), px(0.0)));
        }
    });
}

fn render_scrollbar_track(id: &'static str, handle: ScrollHandle) -> Stateful<Div> {
    div()
        .id((id, 2usize))
        .absolute()
        .top_0()
        .bottom_0()
        .right(px(2.0))
        .w(px(8.0))
        .on_mouse_down(MouseButton::Left, {
            let handle = handle.clone();
            move |event: &gpui::MouseDownEvent, window, _cx| {
                let bounds = handle.bounds();
                let max_y = f32::from(handle.max_offset().y);
                let viewport_h = f32::from(bounds.size.height);
                if max_y > 1.0 && viewport_h > 16.0 {
                    let rel_y = (f32::from(event.position.y) - f32::from(bounds.origin.y))
                        .clamp(0.0, viewport_h);
                    let ratio = (rel_y / viewport_h).clamp(0.0, 1.0);
                    handle.set_offset(point(px(0.0), px(-ratio * max_y)));
                    window.refresh();
                }
            }
        })
        .on_mouse_move({
            let handle = handle.clone();
            move |event: &gpui::MouseMoveEvent, window, _cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    let bounds = handle.bounds();
                    let max_y = f32::from(handle.max_offset().y);
                    let viewport_h = f32::from(bounds.size.height);
                    if max_y > 1.0 && viewport_h > 16.0 {
                        let rel_y = (f32::from(event.position.y) - f32::from(bounds.origin.y))
                            .clamp(0.0, viewport_h);
                        let ratio = (rel_y / viewport_h).clamp(0.0, 1.0);
                        handle.set_offset(point(px(0.0), px(-ratio * max_y)));
                        window.refresh();
                    }
                }
            }
        })
        .child(
            gpui::canvas(
                |_bounds, _window, _cx| (),
                move |bounds, (), window, _cx| {
                    let max_y = f32::from(handle.max_offset().y);
                    let viewport_h = f32::from(bounds.size.height);
                    if max_y <= 1.0 || viewport_h <= 16.0 {
                        return;
                    }
                    let content_h = viewport_h + max_y;
                    let track_h = viewport_h.max(20.0);
                    let thumb_h = (track_h * (viewport_h / content_h)).clamp(28.0, track_h);
                    let scroll_y = (-f32::from(handle.offset().y)).clamp(0.0, max_y);
                    let progress = (scroll_y / max_y).clamp(0.0, 1.0);
                    let thumb_top = f32::from(bounds.origin.y) + progress * (track_h - thumb_h);
                    let thumb_bounds = gpui::Bounds::new(
                        point(bounds.origin.x + px(1.5), px(thumb_top)),
                        gpui::size(px(5.0), px(thumb_h)),
                    );
                    let thumb_col =
                        ThemePalette::resolve(current_theme_mode(), window.appearance())
                            .scrollbar_thumb;
                    window.paint_quad(
                        gpui::fill(thumb_bounds, thumb_col).corner_radii(px(2.5)),
                    );
                },
            )
            .size_full(),
        )
}

/// 自适应高度列布局的垂直滚动视口，右侧附带自绘滚动条滑块。
pub fn scroll_view(id: &'static str, inner: Div) -> Stateful<Div> {
    let handle = SCROLL_HANDLES.with(|map| {
        map.borrow_mut()
            .entry(id)
            .or_insert_with(ScrollHandle::new)
            .clone()
    });

    div()
        .id((id, 1usize))
        .relative()
        .size_full()
        .child(
            div()
                .id(id)
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(inner.w_full().flex().flex_col()),
        )
        .child(render_scrollbar_track(id, handle))
}

/// 等高列表项的虚拟滚动视口（基于 `gpui::uniform_list` 按可视区域惰性渲染，右侧共用自绘滚动条）。
pub fn virtual_scroll_list<R>(
    id: &'static str,
    item_count: usize,
    render_range: impl 'static + Fn(Range<usize>, &mut Window, &mut App) -> Vec<R>,
) -> Stateful<Div>
where
    R: IntoElement,
{
    let uhandle = UNIFORM_SCROLL_HANDLES.with(|map| {
        map.borrow_mut()
            .entry(id)
            .or_insert_with(UniformListScrollHandle::new)
            .clone()
    });
    let base_handle = uhandle.0.borrow().base_handle.clone();

    div()
        .id((id, 1usize))
        .relative()
        .size_full()
        .child(
            uniform_list(id, item_count, render_range)
                .size_full()
                .track_scroll(&uhandle),
        )
        .child(render_scrollbar_track(id, base_handle))
}
