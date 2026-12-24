//! 传输浮层只占用实际画出的行；滚动条绘制在面板内部右缘，历史滚动时标题筛选栏吸顶。

use super::{
    drag,
    history::{TransferList, STICKY_HEADER_HEIGHT_PX},
    reveal::{TargetGrid, DEVICE_SCROLL},
    strip::GAP_PX,
    MiShareView,
};
use crate::application_api::AppSnapshot;
use crate::gpui_app::components::{scroll_view, RADIUS_CARD_LG, RECORD_HEIGHT_PX};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page_layout::PageLayout;
use gpui::{
    canvas, div, fill, point, prelude::*, px, Bounds, Context, Div, ListState, MouseButton, Pixels,
    Window,
};
use std::sync::Arc;

const BOTTOM_PX: f32 = 20.0;

impl MiShareView {
    pub(super) fn transfer_layers(
        &mut self,
        snapshot: Arc<AppSnapshot>,
        grid: TargetGrid,
        layout: PageLayout,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut body = PageLayout::body();
        let dragging = self.file_drag.is_some();
        let can_pull = grid.can_pull();
        let collapsed_at_bottom = grid.is_collapsed_at_bottom();
        let strip = grid.strip;
        // 面板两侧的圆角外透明，设备层在面板下方多绘制一个半径，列表占位高度保持不变。
        let layer_height = grid.height + px(RADIUS_CARD_LG);
        if !dragging && !grid.scrollable {
            let devices = self.targets(&snapshot, &grid, window.scale_factor(), palette, cx);
            body = body.child(
                div()
                    .w_full()
                    .h(layer_height)
                    .debug_selector(|| "mishare-device-layer".into())
                    .overflow_hidden()
                    .px(layout.inset)
                    .child(devices),
            );
        }
        let rows = TransferList::new(&snapshot.transfers, self.filter);
        let has_history = rows.active.len() < snapshot.transfers.len();
        let show_history = has_history || snapshot.transfers.is_empty();
        let below_grip = can_pull && rows.active.is_empty();
        let history_count = rows.history.len();

        let list = match &mut self.file_drag {
            Some(drag) => &mut drag.list,
            None => &mut self.list,
        };
        // 第 0 项给设备留位；第 1 项为面板顶部（拉手 + 进行中任务）；
        // 有历史或空态时第 2 项为独立的标题筛选栏，便于滚过顶部后吸顶；后续项为记录行或空态卡片。
        let history_item_count = if show_history {
            history_count.max(1)
        } else {
            0
        };
        let total = 2 + usize::from(show_history) + history_item_count;
        let last = total - 1;
        list.update(total, RECORD_HEIGHT_PX, false);

        let sticky_history = !dragging && show_history && has_history && {
            let top = list.state.logical_scroll_top();
            top.item_ix > 2 || (top.item_ix == 2 && top.offset_in_item > px(0.0))
        };
        let sticky_top_offset = if sticky_history {
            px(STICKY_HEADER_HEIGHT_PX)
        } else {
            px(0.0)
        };

        let state = list.state.clone();
        let surface = move || panel_surface(state.clone(), last, layout.inset, palette);
        let device_track =
            !dragging && grid.scrollable && list.state.logical_scroll_top().item_ix == 0;
        // 独立滚动的设备在列表首行内绘制，面板也要移到该行的设备之后，才能盖住延伸部分。
        if !device_track {
            body = body.child(surface());
        }
        let history_empty = rows.history.is_empty();
        let scrollbar_state = list.state.clone();
        let (items, _outer_track) = list.render_parts(
            "mishare-view-scroll",
            cx.processor(move |this, index: usize, window, cx| {
                let frame = div().w_full().px(layout.inset);
                if index == 0 {
                    let space = if dragging {
                        let targets =
                            this.targets(&snapshot, &grid, window.scale_factor(), palette, cx);
                        div()
                            .relative()
                            .children(this.file_drag.as_ref().map(drag::FileDrag::measure_grid))
                            .child(targets)
                    } else if grid.scrollable {
                        let devices =
                            this.targets(&snapshot, &grid, window.scale_factor(), palette, cx);
                        // 设备视口独立滚动，卡片保持与面板边缘对齐。
                        let content = div()
                            .pr(layout.inset)
                            .pb(px(GAP_PX + RADIUS_CARD_LG))
                            .child(devices);
                        div().relative().h(grid.height).mr(-layout.inset).child(
                            scroll_view(DEVICE_SCROLL, content)
                                .debug_selector(|| "mishare-device-layer".into())
                                .absolute()
                                .top_0()
                                .left_0()
                                .h(layer_height)
                                .occlude(),
                        )
                    } else if let Some(strip) = strip {
                        strip.wheel(div().h(grid.height), cx)
                    } else {
                        div().h(grid.height)
                    };
                    return frame
                        .when(dragging, |f| f.pb(px(GAP_PX)))
                        .child(space)
                        .when(device_track, |f| f.relative().child(surface()))
                        .into_any_element();
                }
                let panel_row = if index == 1 {
                    let top = div()
                        .debug_selector(|| "mishare-sheet-top".into())
                        .w_full()
                        .flex()
                        .flex_col()
                        .when(can_pull, |col| col.child(this.sheet_grip(palette, cx)))
                        .children(this.active_section(
                            &snapshot.transfers,
                            &rows,
                            has_history,
                            can_pull,
                            palette,
                            cx,
                        ))
                        .when(!can_pull && rows.active.is_empty(), |col| {
                            col.child(div().h(px(12.0)))
                        });
                    top
                } else if show_history && index == 2 {
                    this.history_header_section(
                        history_count,
                        has_history,
                        below_grip,
                        collapsed_at_bottom,
                        false,
                        !sticky_history,
                        palette,
                        cx,
                    )
                } else if show_history && history_empty {
                    this.empty_history_section(palette)
                } else {
                    let idx = rows.history[index - 3];
                    div().child(this.transfer_row(
                        idx,
                        &snapshot.transfers[idx],
                        index == 3,
                        index == last,
                        palette,
                        cx,
                    ))
                };
                frame
                    .when(index == last, |item| item.pb(px(BOTTOM_PX)))
                    .child(panel_row.block_mouse_except_scroll())
                    .into_any_element()
            }),
        );
        body = body.child(items.absolute().inset_0());
        if sticky_history {
            body = body.child(
                div()
                    .absolute()
                    .top_0()
                    .left(layout.inset)
                    .right(layout.inset)
                    .child(
                        self.history_header_section(
                            history_count,
                            has_history,
                            false,
                            false,
                            true,
                            true,
                            palette,
                            cx,
                        )
                        .block_mouse_except_scroll(),
                    ),
            );
        }
        if !device_track {
            body = body.children(panel_scrollbar(
                scrollbar_state,
                last,
                layout.inset,
                sticky_top_offset,
                palette,
            ));
        }
        body.when(can_pull, |body| self.pull_gestures(body, cx))
    }
}

/// 绘制阶段才有本帧虚拟行的准确位置。整块面板只绘一次背景，避免逐行滚动时出现接缝。
fn panel_surface(
    state: ListState,
    last: usize,
    inset: Pixels,
    palette: ThemePalette,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            let bounds = state.viewport_bounds();
            let radius = px(RADIUS_CARD_LG);
            let top = state
                .bounds_for_item(1)
                .map(|row| row.top())
                .unwrap_or_else(|| {
                    state
                        .bounds_for_item(0)
                        .map_or(bounds.top() - radius, |row| row.bottom())
                });
            if top >= bounds.bottom() {
                return;
            }
            let bottom = state
                .bounds_for_item(last)
                .map_or(bounds.bottom() + radius, |row| row.bottom() - px(BOTTOM_PX));
            let panel = Bounds::from_corners(
                point(bounds.left() + inset, top),
                point(bounds.right() - inset, bottom),
            );
            window.paint_quad(fill(panel, palette.elevated_bg).corner_radii(radius));
        },
    )
    .absolute()
    .inset_0()
}

fn panel_track_bounds(
    state: &ListState,
    last: usize,
    inset: Pixels,
    sticky_top_offset: Pixels,
) -> Option<Bounds<Pixels>> {
    let viewport = state.viewport_bounds();
    if viewport.size.height <= px(16.0) {
        return None;
    }
    let panel_top = state
        .bounds_for_item(1)
        .map(|row| row.top())
        .unwrap_or_else(|| {
            state
                .bounds_for_item(0)
                .map_or(viewport.top(), |row| row.bottom())
        })
        .max(viewport.top());
    let panel_bottom = state
        .bounds_for_item(last)
        .map_or(viewport.bottom(), |row| {
            (row.bottom() - px(BOTTOM_PX)).min(viewport.bottom())
        });
    let track_top = if sticky_top_offset > px(0.0) {
        viewport.top() + sticky_top_offset + px(6.0)
    } else {
        panel_top + px(12.0)
    };
    let track_bottom = panel_bottom - px(10.0);
    if track_bottom - track_top <= px(40.0) {
        return None;
    }
    let right = viewport.right() - inset - px(2.0);
    Some(Bounds::from_corners(
        point(right - px(8.0), track_top),
        point(right, track_bottom),
    ))
}

/// 滚动条仅覆盖白色传输面板内部右侧，不悬浮在静止的设备卡片旁边。
fn panel_scrollbar(
    state: ListState,
    last: usize,
    inset: Pixels,
    sticky_top_offset: Pixels,
    palette: ThemePalette,
) -> Option<impl IntoElement> {
    let max_y = f32::from(state.max_offset_for_scrollbar().y);
    if max_y <= 1.0 {
        return None;
    }
    let viewport = state.viewport_bounds();
    let top_rel = if sticky_top_offset > px(0.0) {
        sticky_top_offset + px(6.0)
    } else if let Some(row1) = state.bounds_for_item(1) {
        (row1.top() - viewport.top()).max(px(0.0)) + px(12.0)
    } else {
        px(12.0)
    };
    let click_state = state.clone();
    let move_state = state.clone();
    let paint_state = state;
    let thumb_color = palette.scrollbar_thumb;
    Some(
        div()
            .id("mishare-panel-scrollbar")
            .debug_selector(|| "mishare-panel-scrollbar".into())
            .absolute()
            .top(top_rel)
            .bottom(px(10.0))
            .right(inset + px(2.0))
            .w(px(8.0))
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                if let Some(live) = panel_track_bounds(&click_state, last, inset, sticky_top_offset)
                {
                    let live_max = f32::from(click_state.max_offset_for_scrollbar().y);
                    let track_h = f32::from(live.size.height);
                    if live_max > 1.0 && track_h > 16.0 {
                        let rel_y = (f32::from(event.position.y) - f32::from(live.top()))
                            .clamp(0.0, track_h);
                        let ratio = (rel_y / track_h).clamp(0.0, 1.0);
                        click_state
                            .set_offset_from_scrollbar(point(px(0.0), px(-ratio * live_max)));
                        cx.stop_propagation();
                        window.refresh();
                    }
                }
            })
            .on_mouse_move(move |event, window, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    if let Some(live) =
                        panel_track_bounds(&move_state, last, inset, sticky_top_offset)
                    {
                        let live_max = f32::from(move_state.max_offset_for_scrollbar().y);
                        let track_h = f32::from(live.size.height);
                        if live_max > 1.0 && track_h > 16.0 {
                            let rel_y = (f32::from(event.position.y) - f32::from(live.top()))
                                .clamp(0.0, track_h);
                            let ratio = (rel_y / track_h).clamp(0.0, 1.0);
                            move_state
                                .set_offset_from_scrollbar(point(px(0.0), px(-ratio * live_max)));
                            cx.stop_propagation();
                            window.refresh();
                        }
                    }
                }
            })
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let live_max = f32::from(paint_state.max_offset_for_scrollbar().y);
                        let viewport_h = f32::from(paint_state.viewport_bounds().size.height);
                        let Some(live) =
                            panel_track_bounds(&paint_state, last, inset, sticky_top_offset)
                        else {
                            return;
                        };
                        let track_h = f32::from(live.size.height);
                        if live_max <= 1.0 || track_h <= 16.0 {
                            return;
                        }
                        let content_h = viewport_h + live_max;
                        let thumb_h = (track_h * (viewport_h / content_h)).clamp(28.0, track_h);
                        let scroll_y = (-f32::from(paint_state.scroll_px_offset_for_scrollbar().y))
                            .clamp(0.0, live_max);
                        let progress = (scroll_y / live_max).clamp(0.0, 1.0);
                        let thumb_top = f32::from(live.top()) + progress * (track_h - thumb_h);
                        let thumb_bounds = Bounds::new(
                            point(bounds.origin.x + px(1.5), px(thumb_top)),
                            gpui::size(px(5.0), px(thumb_h)),
                        );
                        window.paint_quad(fill(thumb_bounds, thumb_color).corner_radii(px(2.5)));
                    },
                )
                .size_full(),
            ),
    )
}
