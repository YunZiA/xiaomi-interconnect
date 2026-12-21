//! 小米云查找设备视图（定位雷达画布、可滚动设备浮层与响应式远程指令栏）。

use gpui::{
    BoxShadow, ClipboardItem, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, point, prelude::*, px, rgb, rgba,
};

use super::{format_timestamp_ms, open_url_in_system_browser};
use crate::gpui_app::backend::{FIND_CMD_RING, FIND_CMD_STOP_RING};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, WindowDragExt, ui_button, ui_icon_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, scroll_view, sidebar_icon};

impl InterconnectWorkspace {
    pub(crate) fn render_cloud_find_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let devices = &self.cloud_snapshot.find_devices;
        let selected_dev = self
            .selected_cloud_find_fid
            .as_ref()
            .and_then(|fid| devices.iter().find(|d| &d.fid == fid))
            .or_else(|| devices.first())
            .cloned();

        let map_bg: gpui::Hsla = if palette.is_dark {
            rgb(0x131922).into()
        } else {
            rgb(0xE8EEF5).into()
        };
        let grid_line_col: gpui::Hsla = if palette.is_dark {
            rgba(0x3478F618).into()
        } else {
            rgba(0x3478F61F).into()
        };
        let panel_bg: gpui::Hsla = if palette.is_dark {
            rgba(0x1E222AE8).into()
        } else {
            rgba(0xFFFFFFF0).into()
        };
        let compact_card = self.window_width < 920.0;

        div()
            .relative()
            .size_full()
            .bg(map_bg)
            .overflow_hidden()
            .children((1..8).map(|i| {
                div()
                    .absolute()
                    .top(px(i as f32 * 85.0))
                    .left_0()
                    .right_0()
                    .h(px(1.0))
                    .bg(grid_line_col)
            }))
            .children((1..10).map(|i| {
                div()
                    .absolute()
                    .left(px(i as f32 * 110.0))
                    .top_0()
                    .bottom_0()
                    .w(px(1.0))
                    .bg(grid_line_col)
            }))
            // 顶部 CSD 窗口拖拽条（保留右侧 136px 窗口三键安全边距）
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right(px(136.0))
                    .h(px(46.0))
                    .window_drag_area(),
            )
            // 中央定位雷达环
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(280.0))
                            .h(px(280.0))
                            .rounded_full()
                            .bg(rgba(0x3478F614))
                            .border_1()
                            .border_color(rgba(0x3478F638))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .w(px(140.0))
                                    .h(px(140.0))
                                    .rounded_full()
                                    .bg(rgba(0x3478F624))
                                    .border_1()
                                    .border_color(rgba(0x3478F655))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(if let Some(ref dev) = selected_dev {
                                        div()
                                            .px_3p5()
                                            .py_2()
                                            .rounded_full()
                                            .bg(palette.accent_solid)
                                            .shadow(vec![BoxShadow {
                                                color: rgba(0x3478F666).into(),
                                                blur_radius: px(16.0),
                                                spread_radius: px(2.0),
                                                offset: point(px(0.0), px(4.0)),
                                                inset: false,
                                            }])
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w(px(8.0))
                                                    .h(px(8.0))
                                                    .rounded_full()
                                                    .bg(if dev.online {
                                                        rgb(0x34D399)
                                                    } else {
                                                        rgb(0x9CA3AF)
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(13.0))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(gpui::white())
                                                    .child(dev.display_name.clone()),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(palette.text_muted)
                                            .child(if self.cloud_syncing {
                                                "正在定位云端设备…"
                                            } else {
                                                "点击左上角「刷新」加载账号下所有小米设备"
                                            })
                                            .into_any_element()
                                    }),
                            ),
                    ),
            )
            // 左上角可滚动设备切换浮层（置于 46px 拖拽栏下方）
            .child(
                div()
                    .absolute()
                    .top(px(48.0))
                    .left(px(18.0))
                    .w(px(284.0))
                    .max_h(px(336.0))
                    .p_3p5()
                    .rounded(px(14.0))
                    .bg(panel_bg)
                    .border_1()
                    .border_color(palette.border)
                    .shadow(vec![BoxShadow {
                        color: rgba(0x00000022).into(),
                        blur_radius: px(18.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(6.0)),
                        inset: false,
                    }])
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_primary)
                                    .child(format!("查找设备 ({})", devices.len())),
                            )
                            .child(
                                ui_icon_button(
                                    "find-panel-sync-btn",
                                    "icons/refresh.svg",
                                    if self.cloud_syncing {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sync_cloud_all(cx);
                                })),
                            ),
                    )
                    .when_some(
                        self.render_cloud_error_banner("find-err", palette, cx),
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
                                        let is_sel = selected_dev
                                            .as_ref()
                                            .is_some_and(|s| s.fid == dev.fid);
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
                                            .rounded(px(10.0))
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
                                                this.selected_cloud_find_fid =
                                                    Some(fid_click.clone());
                                                cx.notify();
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
                                                            .text_size(px(13.0))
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
                                                                .text_size(px(11.0))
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
                                                                rgb(0x9CA3AF).into()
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
                if !dev.model_name.trim().is_empty() {
                    meta_parts.push(dev.model_name.clone());
                }
                let header_meta = meta_parts.join(" · ");
                let address_line = if !dev.address.is_empty() {
                    dev.address.clone()
                } else if let (Some(lat), Some(lng)) = (dev.latitude, dev.longitude) {
                    format!("经纬度 ({lat:.5}, {lng:.5})")
                } else {
                    "暂无定位记录，点击右侧「刷新位置」获取实时位置".to_string()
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
                let copy_str =
                    format!("{} · {} ({})", dev.display_name, address_line, coord_subline);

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
                                .w_full()
                                .max_w(px(680.0))
                                .p_4()
                                .rounded(px(16.0))
                                .bg(panel_bg)
                                .border_1()
                                .border_color(palette.border)
                                .shadow(vec![BoxShadow {
                                    color: rgba(0x0000002B).into(),
                                    blur_radius: px(24.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(8.0)),
                                    inset: false,
                                }])
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                                                        .text_size(px(15.0))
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
                                                            rgb(0x9CA3AF).into()
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(12.0))
                                                        .text_color(palette.text_secondary)
                                                        .child(header_meta),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(px(13.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(palette.text_primary)
                                                .child(address_line),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(px(11.5))
                                                .text_color(palette.text_muted)
                                                .child(coord_subline),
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
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_cloud_find_command(
                                                    ring_dev.clone(),
                                                    FIND_CMD_RING,
                                                    "播放声音",
                                                    cx,
                                                );
                                            })),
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
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.refresh_cloud_find_device(loc_dev.clone(), cx);
                                            })),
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
                                                    open_url_in_system_browser(&u);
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
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_str.clone(),
                                                ));
                                                this.show_toast("已复制设备位置信息", cx);
                                            })),
                                        ),
                                ),
                        ),
                )
            })
    }
}
