//! 收起时单排浏览，展开时展示全部网格。取消滚轮自动弹开/收起，统一通过显式按钮或面板拉手切换。

use super::motion::Snap;
use super::strip::{columns_for_width, DeviceStrip, StripLayout, GAP_PX};
use super::{device_card, MiShareView};
use crate::application_api::DeviceInfo;
use crate::gpui_app::components::{
    reset_scroll, scroll_view_handle, FONT_BODY_COMPACT, FONT_CAPTION, PAGE_CONTROL_HEIGHT_PX,
    PAGE_HEADER_HEIGHT_PX,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{
    div, point, prelude::*, px, svg, App, Context, CursorStyle, Div, FontWeight, MouseButton,
    Pixels, Role, Window,
};
use std::time::Duration;

pub(super) const DEVICE_SCROLL: &str = "mishare-expanded-devices";
const PULL_THRESHOLD: f32 = 32.0;
/// 展开大量设备时，底部至少保留拉手、完整的「传输记录」筛选栏和下方留白。
const MIN_SHEET_HEIGHT_PX: f32 = 24.0 + PAGE_CONTROL_HEIGHT_PX + 10.0;

#[derive(Default)]
pub(super) struct DeviceReveal {
    pub(super) strip: DeviceStrip,
    scrollable: bool,
    /// 展开是吸附目标，实际高度在拖动和吸附过程中独立于目标。
    expanded: bool,
    height: Pixels,
    open: Pixels,
    pull: Option<Pull>,
    snap: Option<SheetSnap>,
}

struct SheetSnap {
    motion: Snap,
    /// 收起时把设备区的滚动偏移同步对齐到最近一行，避免切回横排时卡片跳动。
    scroll_from: Option<Pixels>,
}

struct Pull {
    origin: Pixels,
    height: Pixels,
    dragged: bool,
}

fn row_pitch() -> Pixels {
    px(device_card::CARD_HEIGHT_PX + GAP_PX)
}

/// 工具栏、设备网格和面板共用本帧的可投送设备顺序、列数与可见高度。
pub(super) struct TargetGrid {
    indices: Vec<usize>,
    /// 从设备区顶部到面板上沿，包括末行下方留白，单位为逻辑像素。
    pub(super) height: Pixels,
    pub(super) scrollable: bool,
    pub(super) compact: bool,
    expanded: bool,
    max_columns: usize,
    pub(super) strip: Option<StripLayout>,
}

impl TargetGrid {
    pub(super) fn columns(&self) -> usize {
        self.indices.len().clamp(1, self.max_columns)
    }

    pub(super) fn visible(&self) -> &[usize] {
        let Some(row) = self.strip else {
            return &self.indices;
        };
        let end = row.start + row.columns + usize::from(row.shift > px(0.));
        &self.indices[row.start..end.min(self.indices.len())]
    }

    pub(super) fn can_pull(&self) -> bool {
        self.indices.len() > self.max_columns && !self.compact
    }

    pub(super) fn is_collapsed_at_bottom(&self) -> bool {
        self.expanded && self.scrollable
    }

    pub(super) fn controls(
        &self,
        sheet_covering: bool,
        palette: ThemePalette,
        cx: &Context<MiShareView>,
    ) -> Option<Div> {
        let count = self.indices.len();
        if count <= self.max_columns {
            return None;
        }
        if self.compact {
            return Some(
                div()
                    .ml_1()
                    .flex()
                    .items_center()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(match current_locale() {
                        Locale::ZhCn => format!("{count} 台设备"),
                        Locale::EnUs => format!("{count} devices"),
                    }),
            );
        }
        let expanded = self.expanded;
        let max_columns = self.max_columns;
        let (toggle_label, toggle_icon, aria) = if sheet_covering {
            (
                match current_locale() {
                    Locale::ZhCn => format!("显示设备 ({count})"),
                    Locale::EnUs => format!("Show Devices ({count})"),
                },
                "icons/chevron_down.svg",
                tr("显示设备", "Show devices"),
            )
        } else if expanded {
            (
                tr("收起设备", "Hide Devices").to_string(),
                "icons/chevron_up.svg",
                tr("收起设备", "Hide devices"),
            )
        } else {
            (
                match current_locale() {
                    Locale::ZhCn => format!("全部设备 ({count})"),
                    Locale::EnUs => format!("All Devices ({count})"),
                },
                "icons/chevron_down.svg",
                tr("展开全部设备", "Show all devices"),
            )
        };
        let toggle = div()
            .id("mishare-device-toggle")
            .debug_selector(|| "mishare-device-toggle".into())
            .role(Role::Button)
            .aria_label(aria)
            .flex_shrink_0()
            .whitespace_nowrap()
            .h(px(PAGE_CONTROL_HEIGHT_PX))
            .px_2p5()
            .rounded_full()
            .bg(palette.list_control)
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(FONT_BODY_COMPACT))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text_secondary)
            .cursor_pointer()
            .hover(move |s| {
                s.bg(palette.subtle_btn_hover)
                    .text_color(palette.text_primary)
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(toggle_label)
            .child(svg().path(toggle_icon).size(px(14.0)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if sheet_covering {
                    this.reveal_devices(cx);
                } else {
                    this.set_expanded(!expanded, cx);
                }
            }));

        let pager = (!expanded && !sheet_covering)
            .then_some(self.strip)
            .flatten()
            .map(|strip| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_0p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(strip_arrow_button(
                        "mishare-strip-prev",
                        "icons/chevron_left.svg",
                        tr("上一台设备", "Previous device"),
                        strip.can_prev(),
                        -1,
                        max_columns,
                        count,
                        palette,
                        cx,
                    ))
                    .child(strip_arrow_button(
                        "mishare-strip-next",
                        "icons/chevron_right.svg",
                        tr("下一台设备", "Next device"),
                        strip.can_next(),
                        1,
                        max_columns,
                        count,
                        palette,
                        cx,
                    ))
            });

        Some(
            div()
                .ml_1()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1p5()
                .child(toggle)
                .children(pager),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn strip_arrow_button(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    enabled: bool,
    delta: isize,
    columns: usize,
    count: usize,
    palette: ThemePalette,
    cx: &Context<MiShareView>,
) -> impl IntoElement {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .role(Role::Button)
        .aria_label(label)
        .flex_shrink_0()
        .size(px(28.0))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .when(enabled, |btn| {
            btn.cursor_pointer()
                .hover(move |s| s.bg(palette.subtle_btn_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.step_strip(delta, columns, count, cx);
                }))
        })
        .when(!enabled, |btn| btn.opacity(0.35))
        .child(
            svg()
                .path(icon)
                .size(px(14.0))
                .text_color(palette.text_secondary),
        )
}

impl DeviceReveal {
    fn track_pull(&mut self, y: Pixels) {
        let Some(pull) = &mut self.pull else {
            return;
        };
        let delta = y - pull.origin;
        pull.dragged |= delta.abs() >= px(4.);
        self.height = (pull.height + delta).clamp(pull.height.min(row_pitch()), self.open);
    }

    fn update_height(&mut self, folded: Pixels, window: &Window, cx: &App) {
        if self.pull.is_some() {
            self.height = self.height.min(self.open);
            return;
        }
        if let Some(snap) = &self.snap {
            let remaining = snap.motion.remaining(window, cx);
            if let Some(from) = snap.scroll_from {
                let to = folded * (from / folded).round();
                scroll_view_handle(DEVICE_SCROLL)
                    .set_offset(point(px(0.), to + (from - to) * remaining));
            }
            if remaining > 0. {
                self.height = px(snap.motion.position(remaining)).min(self.open).round();
                return;
            }
            self.snap = None;
        }
        self.height = if self.expanded { self.open } else { folded };
    }

    pub(super) fn resolve(
        &mut self,
        devices: &[DeviceInfo],
        content_width: f32,
        dragging: bool,
        extra_header_px: f32,
        window: &Window,
        cx: &App,
    ) -> TargetGrid {
        let mut indices: Vec<_> = devices
            .iter()
            .enumerate()
            .filter(|(_, d)| d.supports_file_transfer())
            .map(|(i, _)| i)
            .collect();
        let max_columns = columns_for_width(content_width);
        let count = indices.len();
        if count <= max_columns {
            *self = Self::default();
        } else if dragging {
            self.pull = None;
            self.snap = None;
        }
        let folded = row_pitch();
        let rows = count.div_ceil(max_columns).max(1);
        let full = folded * rows as f32;
        // 窗口上下边框各 1px，底部始终给面板留出拉手和「传输记录」标题栏；暂存提示条存在时同步扣除其高度。
        let limit = (window.bounds().size.height
            - px(PAGE_HEADER_HEIGHT_PX + extra_header_px + 2. + MIN_SHEET_HEIGHT_PX))
        .max(folded);
        self.open = full.min(limit);
        self.update_height(folded, window, cx);
        let collapsed = !self.expanded && self.pull.is_none() && self.snap.is_none();
        let scrollable = !collapsed && full > limit;
        if self.scrollable && collapsed {
            let offset = scroll_view_handle(DEVICE_SCROLL).offset().y;
            self.strip
                .skip_rows((-offset / folded).round() as usize, max_columns, count);
        }
        if self.scrollable != scrollable {
            reset_scroll(DEVICE_SCROLL);
        }
        self.scrollable = scrollable;
        self.strip.animate(window, cx);
        let strip = self.strip.layout(
            devices,
            &mut indices,
            content_width,
            max_columns,
            !dragging && collapsed,
        );
        TargetGrid {
            indices,
            height: self.height,
            scrollable: self.scrollable,
            compact: dragging && count > max_columns,
            expanded: self.expanded,
            max_columns,
            strip,
        }
    }
}

impl MiShareView {
    pub(super) fn is_sheet_covering(&self, grid_height: Pixels) -> bool {
        let top = self.list.state.logical_scroll_top();
        top.item_ix >= 1 || top.offset_in_item >= grid_height * 0.5
    }

    /// 历史上滚会覆盖设备。接管拉手时先把已经滚过的距离计入面板位置。
    fn take_sheet(&mut self) {
        let top = self.list.state.logical_scroll_top();
        self.reveal.height = if top.item_ix == 0 {
            (self.reveal.height - top.offset_in_item).max(px(0.))
        } else {
            px(0.)
        };
        self.list.top();
        self.reveal.snap = None;
    }

    fn reveal_devices(&mut self, cx: &mut Context<Self>) {
        self.list.top();
        self.reveal.snap = None;
        cx.notify();
    }

    pub(super) fn set_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        self.take_sheet();
        self.reveal.pull = None;
        self.reveal.expanded = expanded;
        let target = if expanded {
            self.reveal.open
        } else {
            row_pitch()
        };
        let scroll_from = (!expanded && self.reveal.scrollable)
            .then(|| scroll_view_handle(DEVICE_SCROLL).offset().y)
            .filter(|offset| (*offset / row_pitch()).fract() != 0.);
        self.reveal.snap =
            (self.reveal.height != target || scroll_from.is_some()).then(|| SheetSnap {
                motion: Snap::new(self.reveal.height.into(), target.into(), Duration::ZERO, cx),
                scroll_from,
            });
        cx.notify();
    }

    pub(super) fn step_strip(
        &mut self,
        delta: isize,
        columns: usize,
        count: usize,
        cx: &mut Context<Self>,
    ) {
        self.reveal.strip.step(delta, columns, count, cx);
        cx.notify();
    }

    pub(super) fn sheet_grip(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        div()
            .debug_selector(|| "mishare-grip".into())
            .group("mishare-grip")
            .w_full()
            .h(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::ResizeUpDown)
            .child(
                div()
                    .w(px(34.0))
                    .h(px(4.0))
                    .rounded_full()
                    .bg(palette.text_muted.opacity(0.44))
                    .group_hover("mishare-grip", move |s| s.bg(palette.text_secondary)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                    this.take_sheet();
                    this.reveal.pull = Some(Pull {
                        origin: event.position.y,
                        height: this.reveal.height,
                        dragged: false,
                    });
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    /// 仅在按住拉手拖动期间挂载全屏遮罩接收指针移动与松手事件，平时不再拦截滚轮。
    pub(super) fn pull_gestures(&self, body: Div, cx: &Context<Self>) -> Div {
        if self.reveal.pull.is_none() {
            return body;
        }
        body.child(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .cursor(CursorStyle::ResizeUpDown)
                .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                    this.reveal.track_pull(event.position.y);
                    cx.notify();
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                        this.finish_pull(event.position.y, cx);
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                        this.finish_pull(event.position.y, cx);
                    }),
                ),
        )
    }

    fn finish_pull(&mut self, y: Pixels, cx: &mut Context<Self>) {
        self.reveal.track_pull(y);
        let Some(pull) = self.reveal.pull.take() else {
            return;
        };
        let dy = y - pull.origin;
        let expanded = if !pull.dragged {
            !self.reveal.expanded
        } else if dy.abs() >= px(PULL_THRESHOLD) {
            dy > px(0.)
        } else {
            self.reveal.expanded
        };
        self.set_expanded(expanded, cx);
    }
}
