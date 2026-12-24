//! 交互式 GPUI 栅格瓦片地图组件（Web Mercator 拼装、滚轮/捏合/双击锚点缩放、拖拽平移与设备标记）。
//!
//! 坐标系与图层约定：
//! - 所有输入标记与中心点均为 GCJ-02 坐标系（直接对齐高德瓦片与小米云 `autonavi` 字段）；
//! - 后台任务将瓦片原子写入 `{data_dir}/map_tiles/`，GPUI 异步解码后再切换画面。

mod controls;
pub mod projection;
#[cfg(test)]
mod tests;
mod tiles;

use crate::gpui_app::components::tokens::{FONT_CAPTION, RADIUS_XS};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, point, prelude::*, px, AnyElement, Bounds, BoxShadow, Context, EventEmitter,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, PinchEvent, Pixels, Point, Render, ScrollDelta, ScrollEvent, ScrollSource,
    StatefulInteractiveElement, Styled, Window,
};

pub(crate) use self::controls::{map_panel, MAP_EDGE_PX};
use self::projection::{
    accuracy_meters_to_px, clamp_zoom, is_valid_lat_lng, lat_lng_to_world_px, world_px_to_lat_lng,
    DEFAULT_CENTER_LAT, DEFAULT_CENTER_LNG, DEFAULT_CITY_ZOOM, DEFAULT_DEVICE_ZOOM,
};
use self::tiles::{TileLayer, Viewport};
pub use crate::application_api::map_tiles::MapLayerMode;
use crate::application_api::map_tiles::TileCache;
use crate::gpui_app::theme::{current_theme_mode, ThemePalette};

/// 左侧设备面板宽度（逻辑像素），收起时保留原聚焦点以免底图跳动。
pub(crate) const MAP_DEVICE_LIST_WIDTH: f32 = 280.0;

/// 地图上展示的单台设备标记点（使用 GCJ-02 坐标）。
#[derive(Clone, Debug, PartialEq)]
pub struct MapMarker {
    /// 设备唯一标识（对应小米云查找设备的 `fid`）。
    pub id: String,
    /// 气泡中展示的设备名称。
    pub label: String,
    /// GCJ-02 纬度（度）。
    pub lat: f64,
    /// GCJ-02 经度（度）。
    pub lng: f64,
    /// 定位精度半径（单位：米；`None` 时不绘制精度圈）。
    pub accuracy: Option<f64>,
    /// 设备是否在线（决定状态圆点颜色）。
    pub online: bool,
}

/// 地图组件向宿主工作台派发的交互事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TileMapEvent {
    /// 用户点击地图上的设备气泡并选中了对应设备 ID。
    MarkerSelected(String),
}

/// GPUI 交互式 XYZ 栅格瓦片地图实体。
pub struct TileMap {
    center_lat: f64,
    center_lng: f64,
    zoom: f64,
    layer_mode: MapLayerMode,
    markers: Vec<MapMarker>,
    selected_id: Option<String>,
    /// 拖动或偏离中心缩放后停止跟随，直到用户重新选择或定位。
    following: bool,
    drag_last_pos: Option<Point<Pixels>>,
    last_bounds: Rc<Cell<Bounds<Pixels>>>,
    tiles: TileLayer,
}

impl EventEmitter<TileMapEvent> for TileMap {}

impl TileMap {
    /// 创建默认中心与城市缩放级别的瓦片地图实例。
    pub(crate) fn new(cache: Arc<TileCache>, cx: &mut Context<Self>) -> Self {
        cx.on_release(|map, cx| map.tiles.release(cx)).detach();
        Self {
            center_lat: DEFAULT_CENTER_LAT,
            center_lng: DEFAULT_CENTER_LNG,
            zoom: DEFAULT_CITY_ZOOM,
            layer_mode: MapLayerMode::Standard,
            markers: Vec::new(),
            selected_id: None,
            following: false,
            drag_last_pos: None,
            last_bounds: Rc::new(Cell::new(Bounds::default())),
            tiles: TileLayer::new(cache),
        }
    }

    /// 同步最新设备标记集合与选中设备 ID；必要时自动聚焦到当前选中设备。
    pub fn set_markers(
        &mut self,
        markers: Vec<MapMarker>,
        selected_id: Option<String>,
        focus_selected: bool,
        cx: &mut Context<Self>,
    ) {
        let changed = selected_id != self.selected_id;
        if !focus_selected && !changed && markers == self.markers {
            return;
        }
        let had_location = self.resolve_focus_target().is_some();
        self.markers = markers;
        self.selected_id = selected_id;
        if self.selected_id.is_none() {
            // 清空账号快照时不能继续展示上一账号最后查看的区域。
            self.center_lat = DEFAULT_CENTER_LAT;
            self.center_lng = DEFAULT_CENTER_LNG;
            self.zoom = DEFAULT_CITY_ZOOM;
            self.following = false;
            self.drag_last_pos = None;
        } else if focus_selected || changed || !had_location || self.following {
            if let Some(target) = self.resolve_focus_target() {
                (self.center_lat, self.center_lng) = (target.lat, target.lng);
                if !had_location || ((focus_selected || changed) && self.zoom < 14.0) {
                    self.zoom = DEFAULT_DEVICE_ZOOM;
                }
                self.following = true;
            } else {
                self.following = false;
            }
        }
        cx.notify();
    }

    /// 恢复跟随当前设备并返回街道级视角。选中设备无坐标时保持原视角。
    pub fn focus_selected(&mut self, cx: &mut Context<Self>) {
        if let Some((lat, lng)) = self.resolve_focus_target().map(|t| (t.lat, t.lng)) {
            self.center_lat = lat;
            self.center_lng = lng;
            self.zoom = DEFAULT_DEVICE_ZOOM;
            self.following = true;
            cx.notify();
        }
    }

    /// 切换底图图层模式（标准街道图 / 卫星混合图）。
    pub fn set_layer_mode(&mut self, mode: MapLayerMode, cx: &mut Context<Self>) {
        if self.layer_mode != mode {
            self.layer_mode = mode;
            cx.notify();
        }
    }

    /// 以视口局部逻辑像素坐标为锚点缩放地图，`None` 时围绕避开浮层的聚焦点缩放。
    pub fn zoom_by(
        &mut self,
        delta: f64,
        anchor_local: Option<(f64, f64)>,
        cx: &mut Context<Self>,
    ) {
        if !delta.is_finite() || delta.abs() < 1e-6 {
            return;
        }
        let old_zoom = self.zoom;
        let new_zoom = clamp_zoom(old_zoom + delta);
        if (new_zoom - old_zoom).abs() < 1e-6 {
            return;
        }

        if let Some((ax, ay)) = anchor_local {
            let (cx, cy) = self.focus_point();
            let (wx, wy) = lat_lng_to_world_px(self.center_lat, self.center_lng, new_zoom);
            // 以新层级的世界像素计算锚点偏移，避免在日界线附近反复转换经纬度。
            let scale_delta = (new_zoom - old_zoom).exp2() - 1.0;
            (self.center_lat, self.center_lng) = world_px_to_lat_lng(
                wx + (ax - cx) * scale_delta,
                wy + (ay - cy) * scale_delta,
                new_zoom,
            );
            if (ax - cx).abs() > 1.0 || (ay - cy).abs() > 1.0 {
                self.following = false;
            }
        }
        self.zoom = new_zoom;
        cx.notify();
    }

    fn resolve_focus_target(&self) -> Option<&MapMarker> {
        let id = self.selected_id.as_ref()?;
        self.markers
            .iter()
            .find(|m| &m.id == id && is_valid_lat_lng(m.lat, m.lng))
    }

    fn focus_point(&self) -> (f64, f64) {
        let (w, h) = self.viewport_dimensions();
        if self.selected_id.is_some() {
            // 两侧悬浮控件距边缘相同，设备和缩放锚点共用中间可视区的中心。
            let offset = f64::from(MAP_DEVICE_LIST_WIDTH - controls::ZOOM_WIDTH_PX);
            ((w + offset.min(w * 0.4)) * 0.5, h * 0.5)
        } else {
            (w * 0.5, h * 0.5)
        }
    }

    fn local_position(&self, position: Point<Pixels>) -> (f64, f64) {
        let local = position - self.last_bounds.get().origin;
        (f64::from(f32::from(local.x)), f64::from(f32::from(local.y)))
    }

    fn viewport_dimensions(&self) -> (f64, f64) {
        let size = self.last_bounds.get().size;
        (
            f64::from(f32::from(size.width)),
            f64::from(f32::from(size.height)),
        )
    }

    fn on_map_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count == 2 {
            self.drag_last_pos = None;
            self.zoom_by(1.0, Some(self.local_position(event.position)), cx);
            cx.stop_propagation();
            return;
        }
        self.drag_last_pos = Some(event.position);
        cx.notify();
        cx.stop_propagation();
    }

    fn on_map_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            if self.drag_last_pos.take().is_some() {
                cx.notify();
            }
            return;
        }
        let Some(last) = self.drag_last_pos else {
            return;
        };
        self.drag_last_pos = Some(event.position);
        self.pan_by(event.position - last, cx);
    }

    fn pan_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        let dx = f64::from(f32::from(delta.x));
        let dy = f64::from(f32::from(delta.y));
        if dx.abs() < 0.1 && dy.abs() < 0.1 {
            return;
        }
        let (cwx, cwy) = lat_lng_to_world_px(self.center_lat, self.center_lng, self.zoom);
        let (new_lat, new_lng) = world_px_to_lat_lng(cwx - dx, cwy - dy, self.zoom);
        self.center_lat = new_lat;
        self.center_lng = new_lng;
        self.following = false;
        cx.notify();
    }

    fn on_map_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.drag_last_pos.take().is_some() {
            cx.notify();
        }
    }

    fn on_map_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        // GPUI 0.3.14 的 PinchEvent::delta 表示相对比例，地图每一级放大两倍。
        let delta = (1.0 + f64::from(event.delta)).log2();
        self.zoom_by(delta, Some(self.local_position(event.position)), cx);
        cx.stop_propagation();
    }

    fn on_map_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta_zoom = match event.delta {
            ScrollDelta::Lines(delta) => f64::from(delta.y) * 0.65,
            ScrollDelta::Pixels(delta) if event.source == ScrollSource::Touch => {
                self.pan_by(delta, cx);
                cx.stop_propagation();
                return;
            }
            ScrollDelta::Pixels(delta) => f64::from(f32::from(delta.y)) * 0.008,
        }
        .clamp(-1.5, 1.5);
        if delta_zoom.abs() < 1e-4 {
            return;
        }
        self.zoom_by(delta_zoom, Some(self.local_position(event.position)), cx);
        cx.stop_propagation();
    }

    fn marker_screen_pos(
        &self,
        marker: &MapMarker,
        vw: f64,
        origin_wx: f64,
        origin_wy: f64,
    ) -> (f32, f32) {
        let world_px = projection::world_pixel_size(self.zoom);
        let (wx, wy) = lat_lng_to_world_px(marker.lat, marker.lng, self.zoom);
        // 挑选距离当前视口中心最近的世界 X 副本，兼容跨日界线平移。
        let view_center_wx = origin_wx + vw * 0.5;
        let mut best_wx = wx;
        for shift in [-world_px, world_px] {
            let cand = wx + shift;
            if (cand - view_center_wx).abs() < (best_wx - view_center_wx).abs() {
                best_wx = cand;
            }
        }
        ((best_wx - origin_wx) as f32, (wy - origin_wy) as f32)
    }

    fn render_marker_layers(
        &self,
        palette: ThemePalette,
        vw: f64,
        vh: f64,
        origin_wx: f64,
        origin_wy: f64,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        let valid_markers: Vec<(usize, &MapMarker)> = self
            .markers
            .iter()
            .enumerate()
            .filter(|(_, m)| is_valid_lat_lng(m.lat, m.lng))
            .collect();

        // 选中设备精度圈渲染在所有标记气泡下方。
        if let Some((_, sel)) = valid_markers
            .iter()
            .find(|(_, m)| self.selected_id.as_deref() == Some(m.id.as_str()))
        {
            if let Some(acc_m) = sel.accuracy {
                let raw_r = accuracy_meters_to_px(acc_m, sel.lat, self.zoom);
                if raw_r > 0.0 {
                    let radius = raw_r.clamp(18.0, 320.0);
                    let (sx, sy) = self.marker_screen_pos(sel, vw, origin_wx, origin_wy);
                    if sx + radius > -40.0
                        && sx - radius < vw as f32 + 40.0
                        && sy + radius > -40.0
                        && sy - radius < vh as f32 + 40.0
                    {
                        elements.push(
                            div()
                                .absolute()
                                .left(px(sx - radius))
                                .top(px(sy - radius))
                                .w(px(radius * 2.0))
                                .h(px(radius * 2.0))
                                .rounded_full()
                                .bg(palette.map_accuracy_fill)
                                .border_1()
                                .border_color(palette.map_accuracy_border)
                                .into_any_element(),
                        );
                    }
                }
            }
        }

        // 先画未选中设备，再画选中设备保证视觉置顶。
        let ordered = valid_markers
            .iter()
            .filter(|(_, m)| self.selected_id.as_deref() != Some(m.id.as_str()))
            .chain(
                valid_markers
                    .iter()
                    .filter(|(_, m)| self.selected_id.as_deref() == Some(m.id.as_str())),
            );

        for &(idx, marker) in ordered {
            let is_selected = self.selected_id.as_deref() == Some(marker.id.as_str());
            let (sx, sy) = self.marker_screen_pos(marker, vw, origin_wx, origin_wy);
            if sx < -180.0 || sx > vw as f32 + 180.0 || sy < -120.0 || sy > vh as f32 + 120.0 {
                continue;
            }
            // 标签和圆点分别命中，避免透明布局框挡住旁边的设备或拖动手势。
            let button = |part: &'static str| {
                let id = marker.id.clone();
                let (lat, lng) = (marker.lat, marker.lng);
                div()
                    .id((part, idx))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_id = Some(id.clone());
                        this.center_lat = lat;
                        this.center_lng = lng;
                        this.zoom = this.zoom.max(DEFAULT_DEVICE_ZOOM);
                        this.following = true;
                        this.drag_last_pos = None;
                        cx.emit(TileMapEvent::MarkerSelected(id.clone()));
                        cx.stop_propagation();
                        cx.notify();
                    }))
            };
            let pill_bg: gpui::Hsla = if is_selected {
                palette.accent_solid
            } else {
                palette.floating_panel_bg
            };
            let pill_fg: gpui::Hsla = if is_selected {
                gpui::white().into()
            } else {
                palette.text_primary
            };
            let dot_col = if marker.online {
                palette.map_online_dot
            } else {
                palette.offline_dot
            };

            elements.push(
                div()
                    .absolute()
                    .left(px(sx))
                    .top(px(sy))
                    .child(
                        div()
                            .relative()
                            .w(px(0.0))
                            .h(px(0.0))
                            .child(
                                button("tile-map-pin")
                                    .debug_selector(move || format!("map-pin-{idx}"))
                                    .absolute()
                                    .left(px(if is_selected { -9.0 } else { -7.0 }))
                                    .top(px(if is_selected { -9.0 } else { -7.0 }))
                                    .w(px(if is_selected { 18.0 } else { 14.0 }))
                                    .h(px(if is_selected { 18.0 } else { 14.0 }))
                                    .rounded_full()
                                    .bg(gpui::white())
                                    .border(px(if is_selected { 4.0 } else { 3.0 }))
                                    .border_color(if is_selected {
                                        palette.accent_solid
                                    } else {
                                        palette.map_pin_offline
                                    })
                                    .shadow(vec![BoxShadow {
                                        color: palette.shadow_pin,
                                        blur_radius: px(8.0),
                                        spread_radius: px(0.0),
                                        offset: point(px(0.0), px(2.0)),
                                        inset: false,
                                    }]),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .left(px(-90.0))
                                    .bottom(px(14.0))
                                    .w(px(180.0))
                                    .flex()
                                    .justify_center()
                                    .child(
                                        button("tile-map-label")
                                            .debug_selector(move || format!("map-label-{idx}"))
                                            .px_2p5()
                                            .py_1()
                                            .rounded_full()
                                            .bg(pill_bg)
                                            .when(!is_selected, |el| {
                                                el.border_1().border_color(palette.border)
                                            })
                                            .shadow(vec![BoxShadow {
                                                color: palette.shadow_lg,
                                                blur_radius: px(12.0),
                                                spread_radius: px(0.0),
                                                offset: point(px(0.0), px(3.0)),
                                                inset: false,
                                            }])
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded_full()
                                                    .flex_shrink_0()
                                                    .bg(dot_col),
                                            )
                                            .child(
                                                div()
                                                    .max_w(px(144.0))
                                                    .truncate()
                                                    .text_size(px(FONT_CAPTION))
                                                    .font_weight(if is_selected {
                                                        gpui::FontWeight::BOLD
                                                    } else {
                                                        gpui::FontWeight::MEDIUM
                                                    })
                                                    .text_color(pill_fg)
                                                    .child(marker.label.clone()),
                                            ),
                                    ),
                            ),
                    )
                    .into_any_element(),
            );
        }

        elements
    }
}

impl Render for TileMap {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(current_theme_mode(), window.appearance());
        let canvas_bg = palette.map_canvas_bg;

        let (vw, vh) = self.viewport_dimensions();
        let (center_wx, center_wy) =
            lat_lng_to_world_px(self.center_lat, self.center_lng, self.zoom);
        let (focus_x, focus_y) = self.focus_point();
        let origin_wx = center_wx - focus_x;
        let origin_wy = center_wy - focus_y;

        let (tile_canvas, marker_elements) = if vw > 0.0 && vh > 0.0 {
            (
                Some(self.tiles.render(
                    Viewport {
                        origin: (origin_wx, origin_wy),
                        size: (vw, vh),
                        focus: (focus_x, focus_y),
                        zoom: self.zoom,
                        variant: self.layer_mode.tile_variant(palette.is_dark),
                    },
                    palette,
                    window,
                    cx,
                )),
                self.render_marker_layers(palette, vw, vh, origin_wx, origin_wy, cx),
            )
        } else {
            (None, Vec::new())
        };

        let bounds_cell = Rc::clone(&self.last_bounds);
        let view_id = cx.entity_id();
        let attribution_bg = palette.map_loading_scrim;

        div()
            .id("tile-map-viewport")
            .debug_selector(|| "tile-map-viewport".into())
            .relative()
            .size_full()
            .bg(canvas_bg)
            .overflow_hidden()
            .cursor(if self.drag_last_pos.is_some() {
                gpui::CursorStyle::ClosedHand
            } else {
                gpui::CursorStyle::OpenHand
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_map_mouse_down))
            .on_mouse_move(cx.listener(Self::on_map_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_map_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_map_mouse_up))
            .on_scroll(cx.listener(Self::on_map_scroll_wheel))
            .on_pinch(cx.listener(Self::on_map_pinch))
            // 测量真实视口尺寸，确保初次挂载与窗口缩放后瓦片覆盖完整。
            .child(
                gpui::canvas(
                    move |bounds, _, cx| {
                        let prev = bounds_cell.replace(bounds);
                        if prev.size != bounds.size {
                            // GPUI 0.3.14 的 Window::refresh 在绘制中无效，等布局结束再通知本视图。
                            cx.defer(move |cx| cx.notify(view_id));
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            // 瓦片层
            .children(tile_canvas)
            // 精度圈与设备标记层
            .children(marker_elements)
            .child(self.layer_switch(palette, cx))
            .child(self.zoom_controls(palette, cx))
            .child(self.scale_bar(palette))
            .when(self.tiles.has_failures(), |root| {
                root.child(self.retry_button(palette, cx))
            })
            // 右下角极简底图来源标识
            .child(
                div()
                    .absolute()
                    .bottom(px(6.0))
                    .right(px(10.0))
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(RADIUS_XS))
                    .bg(attribution_bg)
                    .text_size(px(10.0))
                    .text_color(palette.text_muted)
                    .child("© 高德地图"),
            )
    }
}
