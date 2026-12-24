//! 滚动视口、等高和可变行高虚拟列表与共用滚动条。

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

#[derive(Clone)]
enum ScrollTarget {
    View(ScrollHandle),
    List(gpui::ListState),
}

impl ScrollTarget {
    fn bounds(&self) -> gpui::Bounds<gpui::Pixels> {
        match self {
            Self::View(handle) => handle.bounds(),
            Self::List(state) => state.viewport_bounds(),
        }
    }

    fn max_offset(&self) -> gpui::Point<gpui::Pixels> {
        match self {
            Self::View(handle) => handle.max_offset(),
            Self::List(state) => state.max_offset_for_scrollbar(),
        }
    }

    fn offset(&self) -> gpui::Point<gpui::Pixels> {
        match self {
            Self::View(handle) => handle.offset(),
            Self::List(state) => state.scroll_px_offset_for_scrollbar(),
        }
    }

    fn set_offset(&self, offset: gpui::Point<gpui::Pixels>) {
        match self {
            Self::View(handle) => handle.set_offset(offset),
            Self::List(state) => state.set_offset_from_scrollbar(offset),
        }
    }
}

fn render_scrollbar_track(id: &'static str, handle: ScrollTarget) -> Stateful<Div> {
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

/// 让内部编辑器在光标越出可视区域时定位到同一滚动视口。
pub(crate) fn scroll_view_handle(id: &'static str) -> ScrollHandle {
    SCROLL_HANDLES.with(|map| {
        map.borrow_mut()
            .entry(id)
            .or_insert_with(ScrollHandle::new)
            .clone()
    })
}

/// 自适应高度列布局的垂直滚动视口，右侧附带自绘滚动条滑块。
pub fn scroll_view(id: &'static str, inner: Div) -> Stateful<Div> {
    let handle = scroll_view_handle(id);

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
        .child(render_scrollbar_track(id, ScrollTarget::View(handle)))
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
    let (list, track) = virtual_scroll_list_parts(id, item_count, render_range);
    list.child(track)
}

/// 需要单独定位或按悬停状态显示滚动条时，将返回的滑轨挂回同一个列表容器。
pub(crate) fn virtual_scroll_list_parts<R: IntoElement>(
    id: &'static str,
    item_count: usize,
    render_range: impl 'static + Fn(Range<usize>, &mut Window, &mut App) -> Vec<R>,
) -> (Stateful<Div>, Stateful<Div>) {
    let uhandle = UNIFORM_SCROLL_HANDLES.with(|map| {
        map.borrow_mut()
            .entry(id)
            .or_insert_with(UniformListScrollHandle::new)
            .clone()
    });
    let base_handle = uhandle.0.borrow().base_handle.clone();

    let list = div()
        .id((id, 1usize))
        .relative()
        .size_full()
        .child(
            uniform_list(id, item_count, render_range)
                .size_full()
                .track_scroll(&uhandle),
        );
    (list, render_scrollbar_track(id, ScrollTarget::View(base_handle)))
}

/// 页面持有测量结果。仅在数据或尺寸变化时重建高度估计，保留续页前的行内偏移。
pub(crate) struct MeasuredList {
    pub(crate) state: gpui::ListState,
    estimate: gpui::Pixels,
}

impl Default for MeasuredList {
    fn default() -> Self {
        Self {
            state: gpui::ListState::new(0, gpui::ListAlignment::Top, px(80.0)),
            estimate: px(0.0),
        }
    }
}

impl MeasuredList {
    pub(crate) fn top(&self) {
        self.state.scroll_to(Default::default());
    }

    pub(crate) fn update(&mut self, count: usize, estimate: f32, changed: bool) {
        self.estimate = px(estimate);
        if changed || count != self.state.item_count() {
            let mut anchor = self.state.logical_scroll_top();
            anchor.item_ix = anchor.item_ix.min(count.saturating_sub(1));
            self.state.reset_with_uniform_height(count, self.estimate);
            self.state.scroll_to(anchor);
        }
    }

    pub(crate) fn render(
        &self,
        id: &'static str,
        render: impl FnMut(usize, &mut Window, &mut App) -> gpui::AnyElement + 'static,
    ) -> Stateful<Div> {
        let (list, track) = self.render_parts(id, render);
        list.child(track)
    }

    /// 内嵌视口自带滚动条时，调用方可按当前可见行决定是否挂载外层滑轨。
    pub(crate) fn render_parts(
        &self,
        id: &'static str,
        render: impl FnMut(usize, &mut Window, &mut App) -> gpui::AnyElement + 'static,
    ) -> (Stateful<Div>, Stateful<Div>) {
        let state = self.state.clone();
        let previous_width = state.viewport_bounds().size.width;
        let estimate = self.estimate;
        // gpui-pre 0.3.14 的 List::prepaint 在首帧和宽度变化时清空行高提示。
        // 在滚动条读取总高度前补回屏外行的估值，保留刚测出的可见行高度。
        let restore_estimates = gpui::canvas(
            move |_, _, _| {
                if previous_width != state.viewport_bounds().size.width {
                    state.with_uniform_item_height(estimate);
                }
            },
            |_, _, _, _| {},
        );
        let list = div()
            .id(id)
            .relative()
            .size_full()
            .child(gpui::list(self.state.clone(), render).size_full())
            .child(restore_estimates.absolute().size(px(0.0)));
        let track = render_scrollbar_track(id, ScrollTarget::List(self.state.clone()));
        (list, track)
    }
}
