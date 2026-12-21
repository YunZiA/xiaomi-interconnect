//! 交互式 GPUI 栅格瓦片地图组件（Web Mercator 拼装、滚轮/双击锚点缩放、拖拽平移与设备标记）。
//!
//! 坐标系与图层约定：
//! - 所有输入标记与中心点均为 GCJ-02 坐标系（直接对齐高德瓦片与小米云 `autonavi` 字段）；
//! - 瓦片加载全程在后台 Tokio 运行时完成并通过原子写盘缓存到 `{data_dir}/map_tiles/`，
//!   渲染层仅读取已完整落盘的图片文件，不阻塞 GPUI 主线程。

pub mod projection;

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_CAPTION, FONT_CAPTION_COMPACT, RADIUS_CARD_SM, RADIUS_CONTROL, RADIUS_XS};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, img, point, prelude::*, px, AnyElement, Bounds, BoxShadow, Context, EventEmitter,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent, StatefulInteractiveElement,
    Styled, StyledImage, Window,
};

use self::projection::{
    accuracy_meters_to_px, clamp_zoom, is_valid_lat_lng, lat_lng_to_world_px, world_px_to_lat_lng,
    DEFAULT_CENTER_LAT, DEFAULT_CENTER_LNG, DEFAULT_CITY_ZOOM, DEFAULT_DEVICE_ZOOM, MAX_ZOOM,
    MIN_ZOOM, TILE_SIZE,
};
pub use crate::gpui_app::backend::map_tiles::MapLayerMode;
use crate::gpui_app::backend::map_tiles::{TileCache, TileKey};
use crate::gpui_app::theme::{current_theme_mode, ThemePalette};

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
    has_initial_focus: bool,
    drag_last_pos: Option<Point<Pixels>>,
    last_bounds: Rc<Cell<Bounds<Pixels>>>,
    cache: Arc<TileCache>,
}

impl EventEmitter<TileMapEvent> for TileMap {}

impl TileMap {
    /// 创建默认中心与城市缩放级别的瓦片地图实例。
    pub(crate) fn new(cache: Arc<TileCache>) -> Self {
        Self {
            center_lat: DEFAULT_CENTER_LAT,
            center_lng: DEFAULT_CENTER_LNG,
            zoom: DEFAULT_CITY_ZOOM,
            layer_mode: MapLayerMode::Standard,
            markers: Vec::new(),
            selected_id: None,
            has_initial_focus: false,
            drag_last_pos: None,
            last_bounds: Rc::new(Cell::new(Bounds::default())),
            cache,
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
        self.markers = markers;
        self.selected_id = selected_id;

        if self.markers.is_empty() {
            self.has_initial_focus = false;
        } else if focus_selected || !self.has_initial_focus {
            if let Some((lat, lng)) = self.resolve_focus_target().map(|t| (t.lat, t.lng)) {
                self.center_lat = lat;
                self.center_lng = lng;
                if !self.has_initial_focus || self.zoom < 14.0 {
                    self.zoom = DEFAULT_DEVICE_ZOOM;
                }
                self.has_initial_focus = true;
            }
        }
        cx.notify();
    }

    /// 将相机重置到当前选中设备（或首个已定位设备）的街道级视角。
    pub fn focus_selected(&mut self, cx: &mut Context<Self>) {
        if let Some((lat, lng)) = self.resolve_focus_target().map(|t| (t.lat, t.lng)) {
            self.center_lat = lat;
            self.center_lng = lng;
            self.zoom = DEFAULT_DEVICE_ZOOM;
            self.has_initial_focus = true;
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

    /// 以指定视口局部像素坐标 `anchor_local` 为锚点缩放地图（`None` 时围绕视口中心缩放）。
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

        let (vw, vh) = self.viewport_dimensions();
        let (ax, ay) = anchor_local.unwrap_or((vw * 0.5, vh * 0.5));
        let (cwx_old, cwy_old) = lat_lng_to_world_px(self.center_lat, self.center_lng, old_zoom);
        let anchor_wx_old = cwx_old - vw * 0.5 + ax;
        let anchor_wy_old = cwy_old - vh * 0.5 + ay;
        let (anchor_lat, anchor_lng) = world_px_to_lat_lng(anchor_wx_old, anchor_wy_old, old_zoom);

        let (anchor_wx_new, anchor_wy_new) = lat_lng_to_world_px(anchor_lat, anchor_lng, new_zoom);
        let new_cwx = anchor_wx_new - ax + vw * 0.5;
        let new_cwy = anchor_wy_new - ay + vh * 0.5;
        let (new_lat, new_lng) = world_px_to_lat_lng(new_cwx, new_cwy, new_zoom);

        self.center_lat = new_lat;
        self.center_lng = new_lng;
        self.zoom = new_zoom;
        cx.notify();
    }

    fn resolve_focus_target(&self) -> Option<&MapMarker> {
        self.selected_id
            .as_ref()
            .and_then(|id| {
                self.markers
                    .iter()
                    .find(|m| &m.id == id && is_valid_lat_lng(m.lat, m.lng))
            })
            .or_else(|| self.markers.iter().find(|m| is_valid_lat_lng(m.lat, m.lng)))
    }

    fn viewport_dimensions(&self) -> (f64, f64) {
        let size = self.last_bounds.get().size;
        let w = f32::from(size.width);
        let h = f32::from(size.height);
        (
            if w > 1.0 { f64::from(w) } else { 960.0 },
            if h > 1.0 { f64::from(h) } else { 640.0 },
        )
    }

    fn request_tile(&self, key: TileKey, cx: &mut Context<Self>) {
        let Some(rx) = self.cache.request(key) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Ok(true) = rx.await {
                let _ = this.update(cx, |_, cx| {
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn on_map_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count == 2 {
            let origin = self.last_bounds.get().origin;
            let ax = f64::from(f32::from(event.position.x - origin.x));
            let ay = f64::from(f32::from(event.position.y - origin.y));
            self.drag_last_pos = None;
            self.zoom_by(1.0, Some((ax, ay)), cx);
            cx.stop_propagation();
            return;
        }
        self.drag_last_pos = Some(event.position);
        cx.stop_propagation();
    }

    fn on_map_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            if self.drag_last_pos.is_some() {
                self.drag_last_pos = None;
            }
            return;
        }
        let Some(last) = self.drag_last_pos.replace(event.position) else {
            return;
        };
        let dx = f64::from(f32::from(event.position.x - last.x));
        let dy = f64::from(f32::from(event.position.y - last.y));
        if dx.abs() < 0.1 && dy.abs() < 0.1 {
            return;
        }
        let (cwx, cwy) = lat_lng_to_world_px(self.center_lat, self.center_lng, self.zoom);
        let (new_lat, new_lng) = world_px_to_lat_lng(cwx - dx, cwy - dy, self.zoom);
        self.center_lat = new_lat;
        self.center_lng = new_lng;
        cx.notify();
    }

    fn on_map_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.drag_last_pos = None;
    }

    fn on_map_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta_zoom = match event.delta {
            ScrollDelta::Lines(delta) => f64::from(delta.y) * 0.65,
            ScrollDelta::Pixels(delta) => f64::from(f32::from(delta.y)) * 0.008,
        }
        .clamp(-1.5, 1.5);
        if delta_zoom.abs() < 1e-4 {
            return;
        }
        let origin = self.last_bounds.get().origin;
        let ax = f64::from(f32::from(event.position.x - origin.x));
        let ay = f64::from(f32::from(event.position.y - origin.y));
        self.zoom_by(delta_zoom, Some((ax, ay)), cx);
        cx.stop_propagation();
    }

    fn render_tile_layers(
        &self,
        palette: ThemePalette,
        vw: f64,
        vh: f64,
        origin_wx: f64,
        origin_wy: f64,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let variant = self.layer_mode.tile_variant(palette.is_dark);
        let tile_z = (self.zoom.floor() as u8).clamp(MIN_ZOOM as u8, MAX_ZOOM as u8);
        let scale = 2.0_f64.powf(self.zoom - f64::from(tile_z));
        let tile_span = TILE_SIZE * scale;
        let n_tiles = 1_u32 << tile_z;

        let tx_min = (origin_wx / tile_span).floor() as i64;
        let tx_max = ((origin_wx + vw) / tile_span).floor() as i64;
        let ty_min = (origin_wy / tile_span).floor().max(0.0) as i64;
        let ty_max = ((origin_wy + vh) / tile_span)
            .floor()
            .min((n_tiles - 1) as f64) as i64;

        let placeholder_border = palette.map_grid_line;

        let mut elements = Vec::new();
        for ty in ty_min..=ty_max {
            let tile_y = ty as u32;
            let top = (ty as f64 * tile_span - origin_wy).round() as f32;
            let bottom = ((ty + 1) as f64 * tile_span - origin_wy).round() as f32;
            let height = (bottom - top).max(1.0);

            for tx in tx_min..=tx_max {
                let wrapped_tx = tx.rem_euclid(i64::from(n_tiles)) as u32;
                let left = (tx as f64 * tile_span - origin_wx).round() as f32;
                let right = ((tx + 1) as f64 * tile_span - origin_wx).round() as f32;
                let width = (right - left).max(1.0);

                let key = TileKey {
                    variant,
                    z: tile_z,
                    x: wrapped_tx,
                    y: tile_y,
                };
                if let Some(path) = self.cache.get_ready_path(key) {
                    elements.push(
                        img(path)
                            .absolute()
                            .left(px(left))
                            .top(px(top))
                            .w(px(width))
                            .h(px(height))
                            .object_fit(gpui::ObjectFit::Fill)
                            .into_any_element(),
                    );
                    continue;
                }

                self.request_tile(key, cx);

                // 加载当前缩放瓦片期间，若上一级父瓦片已缓存则放大裁切兜底，避免白屏闪烁。
                if tile_z > MIN_ZOOM as u8 {
                    let parent_key = TileKey {
                        variant,
                        z: tile_z - 1,
                        x: wrapped_tx / 2,
                        y: tile_y / 2,
                    };
                    if let Some(parent_path) = self.cache.get_ready_path(parent_key) {
                        let qx = (wrapped_tx % 2) as f32;
                        let qy = (tile_y % 2) as f32;
                        elements.push(
                            div()
                                .absolute()
                                .left(px(left))
                                .top(px(top))
                                .w(px(width))
                                .h(px(height))
                                .overflow_hidden()
                                .child(
                                    img(parent_path)
                                        .absolute()
                                        .left(px(-qx * width))
                                        .top(px(-qy * height))
                                        .w(px(width * 2.0))
                                        .h(px(height * 2.0))
                                        .object_fit(gpui::ObjectFit::Fill),
                                )
                                .into_any_element(),
                        );
                        continue;
                    }
                }

                elements.push(
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(width))
                        .h(px(height))
                        .border_r_1()
                        .border_b_1()
                        .border_color(placeholder_border)
                        .into_any_element(),
                );
            }
        }
        elements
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
            let marker_id = marker.id.clone();
            let marker_lat = marker.lat;
            let marker_lng = marker.lng;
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
                    .id(("tile-map-marker", idx))
                    .absolute()
                    .left(px(sx))
                    .top(px(sy))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_id = Some(marker_id.clone());
                        this.center_lat = marker_lat;
                        this.center_lng = marker_lng;
                        if this.zoom < DEFAULT_DEVICE_ZOOM {
                            this.zoom = DEFAULT_DEVICE_ZOOM;
                        }
                        this.has_initial_focus = true;
                        cx.emit(TileMapEvent::MarkerSelected(marker_id.clone()));
                        cx.notify();
                    }))
                    // 精确锚定中心点到 (sx, sy)，并在锚点正上方悬浮设备名称胶囊
                    .child(
                        div()
                            .relative()
                            .w(px(0.0))
                            .h(px(0.0))
                            .child(
                                div()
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
                                        div()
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

    fn render_controls_overlay(&self, palette: ThemePalette, cx: &mut Context<Self>) -> AnyElement {
        let panel_bg = palette.floating_panel_bg;
        let is_standard = self.layer_mode == MapLayerMode::Standard;
        let is_satellite = self.layer_mode == MapLayerMode::Satellite;
        let can_focus = self.resolve_focus_target().is_some();
        let zoom_label = format!("Z{}", self.zoom.round() as i32);

        div()
            .id("tile-map-controls-bar")
            .occlude()
            .absolute()
            .top(px(54.0))
            .right(px(18.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .flex()
            .items_center()
            .gap_2()
            // 图层切换分段胶囊：标准 / 卫星
            .child(
                div()
                    .p_1()
                    .rounded(px(RADIUS_CARD_SM))
                    .bg(panel_bg)
                    .border_1()
                    .border_color(palette.border)
                    .shadow(vec![BoxShadow {
                        color: palette.shadow_md,
                        blur_radius: px(14.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(4.0)),
                        inset: false,
                    }])
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(Self::layer_tab_btn(
                        "map-layer-std",
                        "标准",
                        is_standard,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            this.set_layer_mode(MapLayerMode::Standard, cx);
                        }),
                    ))
                    .child(Self::layer_tab_btn(
                        "map-layer-sat",
                        "卫星",
                        is_satellite,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            this.set_layer_mode(MapLayerMode::Satellite, cx);
                        }),
                    )),
            )
            // 归位与缩放按钮组
            .child(
                div()
                    .p_1()
                    .rounded(px(RADIUS_CARD_SM))
                    .bg(panel_bg)
                    .border_1()
                    .border_color(palette.border)
                    .shadow(vec![BoxShadow {
                        color: palette.shadow_md,
                        blur_radius: px(14.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(4.0)),
                        inset: false,
                    }])
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(can_focus, |row| {
                        row.child(
                            div()
                                .id("map-focus-selected-btn")
                                .h(px(26.0))
                                .px_2p5()
                                .rounded(px(RADIUS_CONTROL))
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.surface_hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(FONT_CAPTION))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(palette.accent)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.focus_selected(cx);
                                }))
                                .child("定位"),
                        )
                    })
                    .child(Self::zoom_step_btn(
                        "map-zoom-out-btn",
                        "−",
                        palette,
                        cx.listener(|this, _, _, cx| {
                            this.zoom_by(-1.0, None, cx);
                        }),
                    ))
                    .child(
                        div()
                            .px_1p5()
                            .text_size(px(FONT_CAPTION_COMPACT))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .child(zoom_label),
                    )
                    .child(Self::zoom_step_btn(
                        "map-zoom-in-btn",
                        "+",
                        palette,
                        cx.listener(|this, _, _, cx| {
                            this.zoom_by(1.0, None, cx);
                        }),
                    )),
            )
            .into_any_element()
    }

    fn layer_tab_btn(
        id: &'static str,
        label: &'static str,
        active: bool,
        palette: ThemePalette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .h(px(26.0))
            .px_2p5()
            .rounded(px(RADIUS_CONTROL))
            .bg(if active {
                palette.accent_solid
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .when(!active, |s| s.hover(move |h| h.bg(palette.surface_hover)))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(FONT_CAPTION))
            .font_weight(if active {
                gpui::FontWeight::SEMIBOLD
            } else {
                gpui::FontWeight::MEDIUM
            })
            .text_color(if active {
                gpui::white().into()
            } else {
                palette.text_secondary
            })
            .on_click(on_click)
            .child(label)
    }

    fn zoom_step_btn(
        id: &'static str,
        label: &'static str,
        palette: ThemePalette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .w(px(26.0))
            .h(px(26.0))
            .rounded(px(RADIUS_CONTROL))
            .cursor_pointer()
            .hover(move |s| s.bg(palette.surface_hover))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(FONT_BODY_LG))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(palette.text_primary)
            .on_click(on_click)
            .child(label)
    }
}

impl Render for TileMap {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(current_theme_mode(), window.appearance());
        let canvas_bg = palette.map_canvas_bg;

        let (vw, vh) = self.viewport_dimensions();
        let (center_wx, center_wy) =
            lat_lng_to_world_px(self.center_lat, self.center_lng, self.zoom);
        let origin_wx = center_wx - vw * 0.5;
        let origin_wy = center_wy - vh * 0.5;

        let tile_elements = self.render_tile_layers(palette, vw, vh, origin_wx, origin_wy, cx);
        let marker_elements = self.render_marker_layers(palette, vw, vh, origin_wx, origin_wy, cx);

        let selected_has_coords = self
            .selected_id
            .as_ref()
            .and_then(|id| self.markers.iter().find(|m| &m.id == id))
            .is_some_and(|m| is_valid_lat_lng(m.lat, m.lng));

        let status_hint = if self.markers.is_empty() {
            Some("点击左上角「刷新」加载账号下设备位置")
        } else if !selected_has_coords {
            Some("当前选中设备暂无定位坐标，点击下方「刷新位置」获取实时定位")
        } else {
            None
        };

        let bounds_cell = Rc::clone(&self.last_bounds);
        let attribution_bg = palette.map_loading_scrim;

        div()
            .id("tile-map-viewport")
            .relative()
            .size_full()
            .bg(canvas_bg)
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_map_mouse_down))
            .on_mouse_move(cx.listener(Self::on_map_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_map_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_map_mouse_up))
            .on_scroll(cx.listener(Self::on_map_scroll_wheel))
            // 测量真实视口尺寸，确保初次挂载与窗口缩放后瓦片覆盖完整。
            .child(
                gpui::canvas(
                    move |bounds, window, _cx| {
                        let prev = bounds_cell.get();
                        let size_changed =
                            (f32::from(prev.size.width) - f32::from(bounds.size.width)).abs() > 1.0
                                || (f32::from(prev.size.height) - f32::from(bounds.size.height))
                                    .abs()
                                    > 1.0;
                        if prev != bounds {
                            bounds_cell.set(bounds);
                        }
                        if size_changed {
                            window.refresh();
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            // 瓦片层
            .children(tile_elements)
            // 精度圈与设备标记层
            .children(marker_elements)
            // 无定位设备提示胶囊（居中避开 46px CSD 拖拽条）
            .when_some(status_hint, |root, hint| {
                let pill_bg = palette.floating_panel_bg;
                root.child(
                    div()
                        .absolute()
                        .top(px(54.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px_3p5()
                                .py_1p5()
                                .rounded_full()
                                .bg(pill_bg)
                                .border_1()
                                .border_color(palette.border)
                                .text_size(px(FONT_CAPTION))
                                .text_color(palette.text_secondary)
                                .child(hint),
                        ),
                )
            })
            // 右上角图层切换与缩放控件
            .child(self.render_controls_overlay(palette, cx))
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
