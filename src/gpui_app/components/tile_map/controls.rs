//! 地图悬浮控件各自锚定视口边缘，比例尺、定位状态和加载错误不参与图层按钮布局。

use gpui::{div, point, prelude::*, px, svg, BoxShadow, Context, Div, FontWeight, Role, Stateful};

use super::{projection, MapLayerMode, ThemePalette, TileMap};
use crate::gpui_app::components::{
    ui_popover_surface, FONT_BODY_SM, FONT_CAPTION, FONT_XS, PAGE_HEADER_HEIGHT_PX, RADIUS_SM,
};

/// 设备面板和地图控件距视口边缘的逻辑像素数。
pub(crate) const MAP_EDGE_PX: f32 = 16.0;
pub(super) const ZOOM_WIDTH_PX: f32 = 40.0;
const LAYER_TOP_PX: f32 = if cfg!(target_os = "macos") {
    MAP_EDGE_PX
} else {
    PAGE_HEADER_HEIGHT_PX
};

/// 地图上的常驻浮层复用菜单的事件隔离，额外拦截触控板捏合。
pub(crate) fn map_panel(id: &'static str, palette: ThemePalette) -> Stateful<Div> {
    ui_popover_surface(id, palette)
        .cursor(gpui::CursorStyle::Arrow)
        .on_pinch(|_, _, cx| cx.stop_propagation())
        .bg(palette.floating_panel_bg)
        .shadow(vec![BoxShadow {
            color: palette.shadow_md,
            blur_radius: px(12.0),
            spread_radius: px(0.0),
            offset: point(px(0.0), px(3.0)),
            inset: false,
        }])
}

impl TileMap {
    pub(super) fn layer_switch(&self, palette: ThemePalette, cx: &Context<Self>) -> Stateful<Div> {
        let options = [
            (
                "map-layer-std",
                crate::i18n::tr("标准", "Standard"),
                crate::i18n::tr("标准地图", "Standard Map"),
                MapLayerMode::Standard,
            ),
            (
                "map-layer-sat",
                crate::i18n::tr("卫星", "Satellite"),
                crate::i18n::tr("卫星地图", "Satellite Map"),
                MapLayerMode::Satellite,
            ),
        ];
        // 英文「Satellite」较长，等宽胶囊按语言切换宽度以避免截断并保持两按钮等宽不变量。
        let pill_width = if crate::i18n::current_locale().is_en() {
            76.0
        } else {
            56.0
        };
        map_panel("tile-map-controls-bar", palette)
            .debug_selector(|| "tile-map-controls".into())
            .absolute()
            .top(px(LAYER_TOP_PX))
            .right(px(MAP_EDGE_PX))
            .rounded_full()
            .p(px(4.0))
            .flex_row()
            .children(options.into_iter().map(|(id, label, aria, mode)| {
                let active = self.layer_mode == mode;
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .role(Role::Button)
                    .aria_label(aria)
                    .w(px(pill_width))
                    .h(px(32.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(FONT_BODY_SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_secondary)
                    .when(active, |tab| {
                        tab.bg(palette.accent_bg).text_color(palette.accent)
                    })
                    .when(!active, |tab| {
                        tab.hover(move |s| s.bg(palette.surface_hover))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |map, _, _, cx| map.set_layer_mode(mode, cx)))
                    .child(label)
            }))
    }

    pub(super) fn zoom_controls(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let button = |id: &'static str, label: &'static str, icon: &'static str, tint| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::Button)
                .aria_label(label)
                .size(px(ZOOM_WIDTH_PX))
                .rounded_full()
                .cursor_pointer()
                .hover(move |s| s.bg(palette.surface_hover))
                .flex()
                .items_center()
                .justify_center()
                .child(svg().path(icon).size(px(21.0)).text_color(tint))
        };
        div()
            .absolute()
            .bottom(px(36.0))
            .right(px(MAP_EDGE_PX))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .when(self.resolve_focus_target().is_some(), |column| {
                column.child(
                    map_panel("map-focus", palette).rounded_full().child(
                        button(
                            "map-focus-selected-btn",
                            crate::i18n::tr("定位所选设备", "Center on Selected Device"),
                            "icons/map_focus.svg",
                            palette.accent,
                        )
                        .on_click(cx.listener(|map, _, _, cx| map.focus_selected(cx))),
                    ),
                )
            })
            .child(
                map_panel("map-zoom", palette)
                    .rounded_full()
                    .child(
                        button(
                            "map-zoom-in-btn",
                            crate::i18n::tr("放大地图", "Zoom In"),
                            "icons/plus.svg",
                            palette.text_primary,
                        )
                        .on_click(cx.listener(|map, _, _, cx| map.zoom_by(1.0, None, cx))),
                    )
                    .child(div().mx_2p5().h(px(1.0)).bg(palette.border))
                    .child(
                        button(
                            "map-zoom-out-btn",
                            crate::i18n::tr("缩小地图", "Zoom Out"),
                            "icons/minus.svg",
                            palette.text_primary,
                        )
                        .on_click(cx.listener(|map, _, _, cx| map.zoom_by(-1.0, None, cx))),
                    ),
            )
    }

    pub(super) fn retry_button(&self, palette: ThemePalette, cx: &Context<Self>) -> Stateful<Div> {
        map_panel("tile-map-retry", palette)
            .debug_selector(|| "tile-map-retry".into())
            .absolute()
            .top(px(LAYER_TOP_PX + 50.0))
            .right(px(MAP_EDGE_PX))
            .rounded_full()
            .px_3()
            .py_1p5()
            .text_size(px(FONT_CAPTION))
            .text_color(palette.accent)
            .cursor_pointer()
            .on_click(cx.listener(|map, _, _, cx| {
                map.tiles.retry();
                cx.notify();
            }))
            .child(crate::i18n::tr(
                "底图加载失败，点击重试",
                "Map failed to load, click to retry",
            ))
    }

    pub(super) fn scale_bar(&self, palette: ThemePalette) -> Div {
        let resolution = projection::meters_per_pixel(self.center_lat, self.zoom);
        let (meters, width) = scale_distance(resolution);
        let label = if meters >= 1000 {
            match crate::i18n::current_locale() {
                crate::i18n::Locale::ZhCn => format!("{} 公里", meters / 1000),
                crate::i18n::Locale::EnUs => format!("{} km", meters / 1000),
            }
        } else {
            match crate::i18n::current_locale() {
                crate::i18n::Locale::ZhCn => format!("{meters} 米"),
                crate::i18n::Locale::EnUs => format!("{meters} m"),
            }
        };
        div()
            .debug_selector(|| "map-scale".into())
            .absolute()
            .bottom(px(10.0))
            .left(px(MAP_EDGE_PX))
            .rounded(px(RADIUS_SM))
            .bg(palette.map_loading_scrim)
            .w(px(88.0))
            .px(px(8.0))
            .py(px(4.0))
            .text_size(px(FONT_XS))
            .line_height(px(15.0))
            .text_color(palette.text_secondary)
            .child(label)
            .child(
                div()
                    .w(px(width))
                    .h(px(5.0))
                    .border_b_1()
                    .border_x_1()
                    .border_color(palette.text_secondary),
            )
    }
}

/// 在 72 逻辑像素内取最大的 1、2、5 倍整十进制距离，返回米数和对应的线段宽度。
pub(super) fn scale_distance(meters_per_px: f64) -> (u32, f32) {
    let limit = 72.0 * meters_per_px;
    let unit = 10.0_f64.powf(limit.log10().floor());
    let multiplier = if limit >= 5.0 * unit {
        5.0
    } else if limit >= 2.0 * unit {
        2.0
    } else {
        1.0
    };
    let meters = multiplier * unit;
    (meters as u32, (meters / meters_per_px) as f32)
}
