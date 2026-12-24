//! 拖动只修改当前账号的页面状态。按设备 ID 保存相对坐标，换页、缩放和快照重排不会交换设备。

use std::{cell::Cell, collections::HashMap, rc::Rc};

use gpui::{canvas, point, prelude::*, size, Bounds, Pixels, Point, Size};

use super::{peer_position, DeviceInfo, HOST_DIAMETER, NODE_WIDTH};

/// 快捷区含间距的高度，单位为逻辑像素。折叠时也为它留出空间，以免展开时挤动其他设备。
pub(super) const ACTION_HEIGHT: f32 = 72.0;
const GAP: f32 = 6.0;

#[derive(Default)]
pub(in crate::gpui_app::views::interconnect) struct HubLayout {
    generation: u64,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    positions: HashMap<String, Point<f32>>,
    /// 拖动中跟随指针，松开时才根据其他设备实际占用的区域落位。
    pending: Option<(String, Point<f32>)>,
    /// 记录鼠标在气泡内按下的位置，避免一开始拖动就跳到鼠标中心。
    grab_offset: Point<Pixels>,
}

pub(super) struct DeviceDrag {
    pub(super) generation: u64,
    pub(super) id: String,
}

#[derive(Clone, Copy)]
pub(super) struct Placement {
    /// 气泡中心相对于画布宽高的比例。
    pub(super) center: Point<f32>,
    pub(super) above: bool,
}

impl HubLayout {
    pub(in crate::gpui_app::views::interconnect) fn sync_account(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.reset();
        }
    }

    pub(in crate::gpui_app::views::interconnect) fn reset(&mut self) {
        self.positions.clear();
        self.pending = None;
    }

    pub(in crate::gpui_app::views::interconnect) fn is_custom(&self) -> bool {
        !self.positions.is_empty() || self.pending.is_some()
    }

    pub(super) fn measure(&self, view: gpui::EntityId) -> impl IntoElement {
        let bounds = self.bounds.clone();
        canvas(
            move |area, _, cx| {
                if bounds.replace(area).size != area.size {
                    // 预绘制期间窗口忽略 refresh，等本帧结束再按新尺寸计算碰撞。
                    cx.defer(move |cx| cx.notify(view));
                }
            },
            |_, _, _, _| (),
        )
        .absolute()
        .size_full()
    }

    pub(super) fn grab(&mut self, center: Point<f32>, mouse: Point<Pixels>) {
        let area = self.bounds.get();
        self.grab_offset =
            mouse - area.origin - point(area.size.width * center.x, area.size.height * center.y);
    }

    pub(super) fn drag_to(&mut self, drag: &DeviceDrag, mouse: Point<Pixels>) {
        let area = self.bounds.get();
        if self.generation != drag.generation || area.is_empty() {
            return;
        }
        let local = mouse - area.origin - self.grab_offset;
        let center = point(
            (local.x / area.size.width).clamp(0.0, 1.0),
            (local.y / area.size.height).clamp(0.0, 1.0),
        );
        self.pending = Some((drag.id.clone(), center));
    }

    pub(super) fn arrange(
        &mut self,
        devices: &[DeviceInfo],
        diameter: f32,
        dragging: bool,
    ) -> (Vec<Placement>, Option<usize>) {
        let places: Vec<_> = (0..devices.len())
            .map(|slot| Placement {
                center: peer_position(slot, devices.len()),
                above: false,
            })
            .collect();
        let bounds = self.bounds.get();
        if (self.positions.is_empty() && self.pending.is_none()) || bounds.is_empty() {
            return (places, None);
        }
        let area = size(f32::from(bounds.size.width), f32::from(bounds.size.height));
        let host = Bounds::new(
            point(
                (area.width - HOST_DIAMETER) / 2.,
                (area.height - HOST_DIAMETER) / 2.,
            ),
            size(HOST_DIAMETER, HOST_DIAMETER + 52.),
        );
        let labels = if devices.len() > 2 { 45. } else { 49. };
        let node = size(NODE_WIDTH, diameter + labels + ACTION_HEIGHT);
        let radius = diameter / 2.;
        let mut occupied = vec![host];
        let mut order = (0..devices.len()).collect::<Vec<_>>();
        // 先布置手动移动过的设备，再给新设备寻找靠近默认位置的空位。
        order.sort_by_key(|&i| !self.positions.contains_key(&devices[i].id));
        let mut arranged = places.clone();
        for slot in order {
            let target = self
                .positions
                .get(&devices[slot].id)
                .copied()
                .unwrap_or(places[slot].center);
            let desired = point(target.x * area.width, target.y * area.height);
            let Some((center, above, rect)) = nearest(desired, area, node, radius, &occupied)
            else {
                // 窄窗口内若自由摆放无法容纳整页，临时回退到标准排列，保留大窗口的偏好。
                arranged = places;
                break;
            };
            occupied.push(rect);
            arranged[slot] = Placement {
                center: point(center.x / area.width, center.y / area.height),
                above,
            };
        }
        let Some((id, center)) = self.pending.as_ref() else {
            return (arranged, None);
        };
        let Some(slot) = devices.iter().position(|device| device.id == *id) else {
            self.pending = None;
            return (arranged, None);
        };
        if dragging {
            arranged[slot].center = *center;
            return (arranged, Some(slot));
        }

        // 只为被拖动的设备找空位，避免鼠标经过其他设备时把它们推走。
        occupied.truncate(1);
        for (i, place) in arranged.iter().enumerate() {
            if i != slot {
                let center = point(place.center.x * area.width, place.center.y * area.height);
                let offset = point(
                    node.width / 2.,
                    radius + if place.above { ACTION_HEIGHT } else { 0. },
                );
                occupied.push(Bounds::new(center - offset, node));
            }
        }
        let desired = point(center.x * area.width, center.y * area.height);
        if let Some((p, above, _)) = nearest(desired, area, node, radius, &occupied) {
            let center = point(p.x / area.width, p.y / area.height);
            self.positions.insert(id.clone(), center);
            arranged[slot] = Placement { center, above };
        }
        self.pending = None;
        (arranged, None)
    }
}

/// 合法位置直接跟随鼠标。发生碰撞时，最近的可行位置在障碍或画布的边界上。
/// 同时检查上、下两个操作区方向，让气泡可一直拖到画布下沿。
fn nearest(
    desired: Point<f32>,
    area: Size<f32>,
    node: Size<f32>,
    radius: f32,
    occupied: &[Bounds<f32>],
) -> Option<(Point<f32>, bool, Bounds<f32>)> {
    if area.width < node.width || area.height < node.height {
        return None;
    }
    let half = node.width / 2.;
    let mut best = None;
    let mut distance = f32::INFINITY;
    for above in [false, true] {
        let offset = point(half, radius + if above { ACTION_HEIGHT } else { 0. });
        let origin = desired - offset;
        let mut xs = vec![origin.x.clamp(0., area.width - node.width)];
        let mut ys = vec![origin.y.clamp(0., area.height - node.height)];
        for r in occupied {
            xs.extend([r.left() - node.width - GAP, r.right() + GAP]);
            ys.extend([r.top() - node.height - GAP, r.bottom() + GAP]);
        }
        for &x in &xs {
            for &y in &ys {
                let rect = Bounds::new(point(x, y), node);
                if x < 0. || y < 0. || rect.right() > area.width || rect.bottom() > area.height {
                    continue;
                }
                let delta = rect.origin - origin;
                let d = delta.x * delta.x + delta.y * delta.y;
                if d < distance && !occupied.iter().any(|r| r.intersects(&rect.dilate(GAP))) {
                    distance = d;
                    best = Some((rect.origin + offset, above, rect));
                }
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_accounts_forgets_positions_and_ignores_previous_drag() {
        let mut layout = HubLayout::default();
        layout.bounds.set(Bounds::new(
            point(gpui::px(0.), gpui::px(0.)),
            size(gpui::px(720.), gpui::px(500.)),
        ));
        layout.sync_account(1);
        let drag = DeviceDrag {
            generation: 1,
            id: "example-peer".into(),
        };
        layout.positions.insert(drag.id.clone(), point(0.2, 0.3));
        let mouse = point(gpui::px(300.), gpui::px(320.));
        layout.drag_to(&drag, mouse);
        assert!(layout.is_custom());
        layout.sync_account(2);
        layout.drag_to(&drag, mouse);
        assert!(!layout.is_custom());
    }
}
