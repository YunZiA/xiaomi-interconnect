//! 小米云查找设备视图（交互式高德瓦片地图、定位精度圈、可滚动设备浮层与响应式远程指令栏）。

use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_TITLE, FONT_XS, RADIUS_CARD, RADIUS_CARD_LG, RADIUS_CARD_SM};
use gpui::{
    BoxShadow, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, point, prelude::*, px,
};

use super::format_timestamp_ms;
use super::render_cloud_error_banner;
use crate::gpui_app::backend::{CloudFindDeviceView, DaemonClient, FIND_CMD_RING, FIND_CMD_STOP_RING};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, MapMarker, WIN_CONTROLS_SAFE_RIGHT_PX,
    WindowDragExt, tile_map::projection, ui_button, ui_icon_button,
};
use crate::gpui_app::components::{TileMap, TileMapEvent};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{WorkspacePage, impl_page_services};
use crate::gpui_app::{assets::sidebar_icon, components::scroll_view};
use gpui::{Entity, Render, Window};

mod actions;

pub(crate) struct CloudFindView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    selected_cloud_find_fid: Option<String>,
    find_tile_map: Entity<TileMap>,
}

impl_page_services!(CloudFindView);

impl CloudFindView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let snapshot = services.cloud_snapshot(cx);
        let selected_cloud_find_fid = snapshot.find_devices.first().map(|d| d.fid.clone());
        let markers = build_find_map_markers(&snapshot.find_devices);
        let selected = selected_cloud_find_fid.clone();
        let cache = services.client.map_tile_cache();
        let find_tile_map = cx.new(move |cx| {
            let mut map = TileMap::new(cache);
            if !markers.is_empty() {
                map.set_markers(markers, selected, true, cx);
            }
            map
        });
        cx.subscribe(&find_tile_map, |this, _, event: &TileMapEvent, cx| {
            let TileMapEvent::MarkerSelected(fid) = event;
            this.selected_cloud_find_fid = Some(fid.clone());
            cx.notify();
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            if this.account_generation != generation {
                this.account_generation = generation;
                this.selected_cloud_find_fid = None;
                this.confirm.clear();
            }
            if this.selected_cloud_find_fid.is_none() {
                this.selected_cloud_find_fid = cloud
                    .read(cx)
                    .snapshot()
                    .find_devices
                    .first()
                    .map(|d| d.fid.clone());
            }
            this.sync_find_map_markers(false, cx);
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            selected_cloud_find_fid,
            find_tile_map,
        }
    }
}

impl WorkspacePage for CloudFindView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        if self.cloud_snapshot(cx).synced_at_ms == 0 {
            self.sync_cloud_all(cx);
        }
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_cloud_all(cx);
    }
}

impl Render for CloudFindView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_cloud_find_view(palette, f32::from(window.bounds().size.width), cx)
    }
}

/// 将小米云查找设备列表中有合法 GCJ-02 经纬度的设备映射为地图标记点。
pub(crate) fn build_find_map_markers(devices: &[CloudFindDeviceView]) -> Vec<MapMarker> {
    devices
        .iter()
        .filter_map(|dev| {
            let (Some(lat), Some(lng)) = (dev.latitude, dev.longitude) else {
                return None;
            };
            if !projection::is_valid_lat_lng(lat, lng) {
                return None;
            }
            Some(MapMarker {
                id: dev.fid.clone(),
                label: dev.display_name.clone(),
                lat,
                lng,
                accuracy: dev.accuracy,
                online: dev.online,
            })
        })
        .collect()
}

impl CloudFindView {
    /// 将工作台当前云端设备定位列表与选中状态同步到交互式瓦片地图组件。
    pub(crate) fn sync_find_map_markers(&mut self, focus_selected: bool, cx: &mut Context<Self>) {
        let markers = build_find_map_markers(&self.cloud_snapshot(cx).find_devices);
        let selected_id = self.selected_cloud_find_fid.clone().or_else(|| {
            self.cloud_snapshot(cx)
                .find_devices
                .first()
                .map(|d| d.fid.clone())
        });
        self.find_tile_map.update(cx, |map, cx| {
            map.set_markers(markers, selected_id, focus_selected, cx);
        });
    }

    /// 选中查找设备并在地图上自动居中聚焦到该设备最新定位。
    pub(crate) fn select_cloud_find_device(&mut self, fid: String, cx: &mut Context<Self>) {
        self.selected_cloud_find_fid = Some(fid);
        self.sync_find_map_markers(true, cx);
        cx.notify();
    }

    pub(crate) fn render_cloud_find_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let devices = &self.cloud_snapshot(cx).find_devices;
        let selected_dev = self
            .selected_cloud_find_fid
            .as_ref()
            .and_then(|fid| devices.iter().find(|d| &d.fid == fid))
            .or_else(|| devices.first())
            .cloned();

        let panel_bg = palette.floating_panel_bg;
        let compact_card = window_width < 920.0;

        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .overflow_hidden()
            // 底层交互式高德瓦片地图画布
            .child(self.find_tile_map.clone())
            // 顶部 CSD 窗口拖拽条（保留右侧窗口三键安全边距）
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                    .h(px(HEADER_HEIGHT_PX))
                    .window_drag_area(),
            )
            // 左上角可滚动设备切换浮层（置于 44px 拖拽栏下方）
            .child(
                div()
                    .occlude()
                    .absolute()
                    .top(px(46.0))
                    .left(px(16.0))
                    .w(px(236.0))
                    .max_h(px(320.0))
                    .p_2p5()
                    .rounded(px(RADIUS_CARD))
                    .bg(panel_bg)
                    .shadow(vec![BoxShadow {
                        color: palette.shadow_md,
                        blur_radius: px(18.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(6.0)),
                        inset: false,
                    }])
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(FONT_BODY_LG))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_primary)
                                    .child(format!("查找设备 ({})", devices.len())),
                            )
                            .child(
                                ui_icon_button(
                                    "find-panel-sync-btn",
                                    "icons/refresh.svg",
                                    if self.cloud_syncing(cx) {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.sync_cloud_all(cx);
                                    },
                                )),
                            ),
                    )
                    .when_some(
                        render_cloud_error_banner(&self.services, "find-err", palette, cx),
                        |col, banner| col.child(banner),
                    )
                    .child(
                        div()
                            .w_full()
                            .max_h(px(250.0))
                            .overflow_hidden()
                            .child(scroll_view(
                                "cloud-find-devices-scroll",
                                div()
                                    .w_full()
                                    .gap_1()
                                    .children(devices.iter().enumerate().map(|(idx, dev)| {
                                        let is_sel =
                                            selected_dev.as_ref().is_some_and(|s| s.fid == dev.fid);
                                        let fid_click = dev.fid.clone();
                                        let row_bg: gpui::Hsla = if is_sel {
                                            palette.accent_bg
                                        } else {
                                            gpui::transparent_black()
                                        };

                                        div()
                                            .id(("find-float-dev-row", idx))
                                            .w_full()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(RADIUS_CARD_SM))
                                            .bg(row_bg)
                                            .cursor_pointer()
                                            .hover(move |s| {
                                                if is_sel {
                                                    s
                                                } else {
                                                    s.bg(palette.surface_hover)
                                                }
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_cloud_find_device(
                                                    fid_click.clone(),
                                                    cx,
                                                );
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2p5()
                                                    .child(
                                                        img(sidebar_icon(
                                                            if dev
                                                                .device_type
                                                                .to_ascii_lowercase()
                                                                .contains("pc")
                                                                || dev
                                                                    .device_type
                                                                    .to_ascii_lowercase()
                                                                    .contains("pad")
                                                            {
                                                                "device_pc.png"
                                                            } else {
                                                                "device_phone.png"
                                                            },
                                                        ))
                                                        .w(px(20.0))
                                                        .h(px(20.0))
                                                        .object_fit(gpui::ObjectFit::Contain),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(FONT_BODY_COMPACT))
                                                            .font_weight(if is_sel {
                                                                gpui::FontWeight::SEMIBOLD
                                                            } else {
                                                                gpui::FontWeight::NORMAL
                                                            })
                                                            .text_color(palette.text_primary)
                                                            .child(dev.display_name.clone()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .when_some(dev.battery_level, |r, lvl| {
                                                        r.child(
                                                            div()
                                                                .text_size(px(FONT_XS))
                                                                .text_color(palette.text_secondary)
                                                                .child(format!("{lvl}%")),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .w(px(7.0))
                                                            .h(px(7.0))
                                                            .rounded_full()
                                                            .bg(if dev.online {
                                                                palette.connected
                                                            } else {
                                                                palette.offline_dot
                                                            }),
                                                    ),
                                            )
                                    })),
                            )),
                    ),
            )
            // 底部选中设备远程控制浮卡（窄窗口自动换行防挤压）
            .when_some(selected_dev, |canvas, dev| {
                let ring_dev = dev.clone();
                let stop_dev = dev.clone();
                let loc_dev = dev.clone();
                let mut meta_parts = vec![if dev.online {
                    "在线".to_string()
                } else {
                    "离线".to_string()
                }];
                if let Some(lvl) = dev.battery_level {
                    if dev.battery_charging {
                        meta_parts.push(format!("{lvl}% 充电中"));
                    } else {
                        meta_parts.push(format!("{lvl}%"));
                    }
                }
                let model_trimmed = dev.model_name.trim();
                if !model_trimmed.is_empty() && !dev.display_name.contains(model_trimmed) {
                    meta_parts.push(model_trimmed.to_string());
                }
                let header_meta = meta_parts.join(" · ");
                let base_address = if !dev.address.is_empty() {
                    dev.address.clone()
                } else if let (Some(lat), Some(lng)) = (dev.latitude, dev.longitude) {
                    format!("经纬度 ({lat:.5}, {lng:.5})")
                } else {
                    "暂无定位记录，点击右侧「刷新位置」获取实时位置".to_string()
                };
                let address_line = if dev.location_update_time > 0 {
                    format!(
                        "{base_address} · {}",
                        format_timestamp_ms(dev.location_update_time)
                    )
                } else {
                    base_address.clone()
                };
                let coord_subline = match (dev.latitude, dev.longitude) {
                    (Some(lat), Some(lng)) => format!(
                        "坐标 {:.5}, {:.5} · 精度 ±{:.0}m · 更新于 {}",
                        lat,
                        lng,
                        dev.accuracy.unwrap_or(15.0),
                        format_timestamp_ms(dev.location_update_time)
                    ),
                    _ => format!("型号：{}", dev.model_name),
                };
                let map_url = match (dev.latitude, dev.longitude) {
                    (Some(lat), Some(lng)) => Some(format!(
                        "https://uri.amap.com/marker?position={lng},{lat}&name={}",
                        urlencoding::encode(&dev.display_name)
                    )),
                    _ => None,
                };
                let copy_str = format!(
                    "{} · {} ({})",
                    dev.display_name, base_address, coord_subline
                );

                canvas.child(
                    div()
                        .absolute()
                        .bottom(px(18.0))
                        .left(px(18.0))
                        .right(px(18.0))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .occlude()
                                .w_full()
                                .max_w(px(620.0))
                                .p_3p5()
                                .rounded(px(RADIUS_CARD_LG))
                                .bg(panel_bg)
                                .shadow(vec![BoxShadow {
                                    color: palette.shadow_lg,
                                    blur_radius: px(24.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(8.0)),
                                    inset: false,
                                }])
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .flex()
                                .when(compact_card, |el| el.flex_col().items_start().gap_3())
                                .when(!compact_card, |el| {
                                    el.flex_row().items_center().justify_between().gap_4()
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(FONT_TITLE))
                                                        .font_weight(gpui::FontWeight::BOLD)
                                                        .text_color(palette.text_primary)
                                                        .child(dev.display_name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(6.5))
                                                        .h(px(6.5))
                                                        .flex_shrink_0()
                                                        .rounded_full()
                                                        .bg(if dev.online {
                                                            palette.connected
                                                        } else {
                                                            palette.offline_dot
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(FONT_CAPTION))
                                                        .text_color(palette.text_secondary)
                                                        .child(header_meta),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(px(FONT_BODY_SM))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(palette.text_secondary)
                                                .child(address_line),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .child(
                                            ui_button(
                                                "find-card-ring-btn",
                                                "播放声音",
                                                ButtonVariant::Primary,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.trigger_cloud_find_command(
                                                        ring_dev.clone(),
                                                        FIND_CMD_RING,
                                                        "播放声音",
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                        .when(dev.can_stop_ring, |row| {
                                            row.child(
                                                ui_button(
                                                    "find-card-stop-ring-btn",
                                                    "停止",
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_cloud_find_command(
                                                        stop_dev.clone(),
                                                        FIND_CMD_STOP_RING,
                                                        "停止响铃",
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .child(
                                            ui_button(
                                                "find-card-locate-btn",
                                                "刷新位置",
                                                ButtonVariant::AccentTint,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.refresh_cloud_find_device(
                                                        loc_dev.clone(),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                        .when_some(map_url, |row, u| {
                                            row.child(
                                                ui_button(
                                                    "find-card-open-map-btn",
                                                    "地图",
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(move |_, _, _| {
                                                    DaemonClient::open_external_url(&u);
                                                }),
                                            )
                                        })
                                        .child(
                                            ui_button(
                                                "find-card-copy-btn",
                                                "复制",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.services.copy_text_with_toast(
                                                        copy_str.clone(),
                                                        "已复制设备位置信息",
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        ),
                                ),
                        ),
                )
            })
    }
}
