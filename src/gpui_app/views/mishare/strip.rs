//! 收起时支持显式翻页按钮、触控板横划和 Shift+滚轮浏览。取消卡片拖拽横滑以消除与点击发送的冲突。

use super::{motion::Snap, MiShareView};
use crate::application_api::DeviceInfo;
use gpui::{prelude::*, px, App, Context, Div, Pixels, ScrollEvent, TouchPhase};
use std::time::Duration;

pub(super) const GAP_PX: f32 = 12.0;
/// 正文可用宽度达到该阈值时切换为三列（对应约 1044px 以上窗口，1200px 宽窗稳稳三列）。
pub(super) const WIDE_THREE_COL_CONTENT_WIDTH_PX: f32 = 820.0;

pub(super) fn columns_for_width(content_width: f32) -> usize {
    if content_width >= WIDE_THREE_COL_CONTENT_WIDTH_PX {
        3
    } else {
        2
    }
}

#[derive(Default)]
pub(super) struct DeviceStrip {
    /// 静止时左侧设备在可投送列表中的位置，按 ID 跟随设备刷新。
    first: usize,
    anchor: Option<String>,
    /// 以卡片宽度加间距为单位，允许动画和横划期间露出相邻卡片的一部分。
    position: f32,
    settle: Option<Snap>,
}

#[derive(Clone, Copy)]
pub(super) struct StripLayout {
    pub(super) pitch: Pixels,
    pub(super) shift: Pixels,
    pub(super) start: usize,
    pub(super) columns: usize,
    /// 反映动画目标位置，便于连续点击翻页时即时更新按钮禁用态。
    pub(super) first: usize,
    pub(super) last: usize,
}

impl StripLayout {
    pub(super) fn can_prev(self) -> bool {
        self.first > 0
    }

    pub(super) fn can_next(self) -> bool {
        self.first < self.last
    }
}

impl DeviceStrip {
    /// 展开时沿用当前横排的首台设备，剩余设备按原顺序接在后面。
    pub(super) fn layout(
        &mut self,
        devices: &[DeviceInfo],
        indices: &mut [usize],
        width: f32,
        columns: usize,
        folded: bool,
    ) -> Option<StripLayout> {
        if indices.len() <= columns {
            *self = Self::default();
            return None;
        }
        let last = indices.len() - columns;
        // 横划还没吸附就展开或拖入文件时，以画面上更接近对齐的卡片为准。
        if !folded && self.settle.is_some() {
            self.jump((self.position.round() as usize).min(last));
        }
        let first = self
            .anchor
            .as_ref()
            .and_then(|id| indices.iter().position(|&i| devices[i].id == *id))
            .unwrap_or(self.first)
            .min(last);
        if first != self.first || self.position > last as f32 {
            self.jump(first);
        }
        let id = &devices[indices[first]].id;
        if self.anchor.as_ref() != Some(id) {
            self.anchor = Some(id.clone());
        }
        if !folded {
            indices.rotate_left(first);
            return None;
        }
        let target_first = self
            .settle
            .as_ref()
            .map_or(self.first, |snap| snap.target.round() as usize)
            .min(last);
        let pitch = px((width + GAP_PX) / columns as f32);
        Some(StripLayout {
            pitch,
            shift: pitch * self.position.fract(),
            start: self.position.floor() as usize,
            columns,
            first: target_first,
            last,
        })
    }

    pub(super) fn step(&mut self, delta: isize, columns: usize, count: usize, cx: &App) {
        if count <= columns {
            return;
        }
        let last = count - columns;
        let base = self
            .settle
            .as_ref()
            .map_or(self.first as f32, |snap| snap.target);
        let target = (base.round() as isize + delta).clamp(0, last as isize) as f32;
        if (self.position - target).abs() < 0.001 && self.settle.is_none() {
            return;
        }
        self.settle = Some(Snap::new(self.position, target, Duration::ZERO, cx));
    }

    pub(super) fn skip_rows(&mut self, rows: usize, columns: usize, count: usize) {
        if rows > 0 && count > columns {
            self.jump(((self.first + rows * columns) % count).min(count - columns));
        }
    }

    fn jump(&mut self, first: usize) {
        self.first = first;
        self.anchor = None;
        self.position = first as f32;
        self.settle = None;
    }

    pub(super) fn animate(&mut self, window: &gpui::Window, cx: &App) {
        if let Some(snap) = &self.settle {
            let remaining = snap.remaining(window, cx);
            if remaining > 0. {
                self.position = snap.position(remaining);
            } else {
                // 到位再更新首台设备，否则同向续划会以尚未到达的目标为起点反向吸附。
                self.jump(snap.target as usize);
            }
        }
    }

    /// 触控板可能只有连续的移动事件，短暂停顿后再吸附，避免每帧都打断手势。
    fn snap(&mut self, pitch: Pixels, wait: bool, cx: &App) {
        let start = self.position;
        let distance = start - self.first as f32;
        let threshold = (px(48.) / pitch).min(0.2);
        let target = if distance.abs() >= threshold && distance.abs() < 0.5 {
            self.first as f32 + distance.signum()
        } else {
            start.round()
        };
        if !wait && start == target {
            self.jump(target as usize);
            return;
        }
        let delay = if wait {
            Duration::from_millis(90)
        } else {
            Duration::ZERO
        };
        self.settle = Some(Snap::new(start, target, delay, cx));
    }
}

pub(super) fn horizontal_delta(event: &ScrollEvent) -> Option<Pixels> {
    let delta = event.delta.pixel_delta(px(56.));
    if delta.x.abs() > delta.y.abs() {
        Some(delta.x)
    } else if event.modifiers.shift && delta.y != px(0.) {
        Some(delta.y)
    } else {
        None
    }
}

impl StripLayout {
    /// 放在传输列表的首行，只有未被面板覆盖的部分能消费触控板横划和 Shift+滚轮。
    pub(super) fn wheel(self, space: Div, cx: &Context<MiShareView>) -> Div {
        space.on_scroll(cx.listener(move |view, event: &ScrollEvent, _, cx| {
            if event.touch_phase == TouchPhase::Cancelled {
                let strip = &mut view.reveal.strip;
                if strip.settle.is_some() {
                    strip.jump(strip.first);
                    cx.notify();
                }
                return;
            }
            let Some(dx) = horizontal_delta(event) else {
                return;
            };
            cx.stop_propagation();
            let strip = &mut view.reveal.strip;
            strip.position = (strip.position - dx / self.pitch).clamp(0., self.last as f32);
            strip.snap(
                self.pitch,
                event.delta.precise() && event.touch_phase != TouchPhase::Ended,
                cx,
            );
            cx.notify();
        }))
    }
}
