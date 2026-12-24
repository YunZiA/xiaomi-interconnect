//! 文件拖入时使用独立的列表视口，从设备区开始浏览。取消时直接恢复原来的记录位置。

use super::MiShareView;
use crate::gpui_app::components::MeasuredList;
use gpui::{
    canvas, prelude::*, px, Context, Div, DragMoveEvent, ExternalPaths, MouseButton, Pixels, Task,
};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
}

#[derive(Default)]
pub(super) struct FileDrag {
    pub(super) list: MeasuredList,
    grid_height: Rc<Cell<Pixels>>,
    /// 指针离开边缘或拖拽结束时丢弃任务，停止自动滚动。
    scroll: Option<(Edge, Task<()>)>,
}

impl FileDrag {
    /// 列表首帧补全屏外行的高度估计后，首行可能暂时没有可查询的边界。直接记录设备区的实际高度。
    pub(super) fn measure_grid(&self) -> impl IntoElement {
        let height = self.grid_height.clone();
        canvas(
            move |bounds, _, _| height.set(bounds.size.height),
            |_, _, _, _| (),
        )
        .absolute()
        .size_full()
    }

    fn scroll_step(&self, edge: Edge) -> bool {
        let state = &self.list.state;
        let offset = state.scroll_px_offset_for_scrollbar().y;
        let step = px(8.0);
        let delta = match edge {
            Edge::Top => offset.max(-step),
            Edge::Bottom => (self.grid_height.get() - state.viewport_bounds().size.height + offset)
                .clamp(px(0.0), step),
        };
        if delta == px(0.0) {
            return false;
        }
        state.scroll_by(delta);
        true
    }

    fn move_file(&mut self, event: &DragMoveEvent<ExternalPaths>, cx: &mut Context<MiShareView>) {
        let position = event.event.position;
        let bounds = event.bounds;
        let edge = if !bounds.contains(&position) {
            None
        } else if position.y < bounds.top() + px(28.0) {
            Some(Edge::Top)
        } else if position.y > bounds.bottom() - px(28.0) {
            Some(Edge::Bottom)
        } else {
            None
        };
        if self.scroll.as_ref().map(|(active, _)| *active) == edge {
            return;
        }
        self.scroll = edge.map(|edge| {
            let task = cx.spawn(async move |this, cx| {
                // 等待短暂停留，避免文件刚从窗口底部进入就带动设备列表。
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                loop {
                    let moved = this.update(cx, |this, cx| {
                        let moved = cx.has_active_drag()
                            && this
                                .file_drag
                                .as_ref()
                                .is_some_and(|drag| drag.scroll_step(edge));
                        if moved {
                            cx.notify();
                        }
                        moved
                    });
                    if !matches!(moved, Ok(true)) {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                }
            });
            (edge, task)
        });
    }
}

impl MiShareView {
    pub(super) fn drop_area(&self, body: Div, cx: &mut Context<Self>) -> Div {
        body.on_drag_move(
            cx.listener(|this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                let drag = this.file_drag.get_or_insert_with(|| {
                    cx.notify();
                    FileDrag::default()
                });
                drag.move_file(event, cx);
            }),
        )
        .on_file_drop_exit(cx.listener(|this, _, _, cx| this.end_drag(cx)))
        .capture_any_mouse_up(cx.listener(|this, _, _, cx| this.end_drag(cx)))
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.end_drag(cx)),
        )
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        if self.file_drag.take().is_some() {
            cx.notify();
        }
    }
}
