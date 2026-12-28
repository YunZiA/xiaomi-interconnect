//! 设备列表与所选设备操作共用一个浮层，只有列表滚动，操作区始终显示指令目标。

use gpui::{div, img, prelude::*, px, App, Context, Div, FontWeight, ObjectFit, Role};

use super::{location::LocationDetails, CloudFindView};
use crate::application_api::{CloudFindDeviceView, DeviceKind, FindCommand, SystemApi};
use crate::gpui_app::assets::{device_fallback_icon, embedded_image_source};
use crate::gpui_app::components::{
    scroll_view, ui_button, ui_icon_button, ButtonSize, ButtonVariant, WindowDragExt,
    FONT_BODY_COMPACT, FONT_CAPTION, FONT_MD, FONT_TITLE, PAGE_HEADER_HEIGHT_PX, RADIUS_CARD,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};

fn device_icon(dev: &CloudFindDeviceView, side: f32, cx: &App) -> impl IntoElement {
    let kind = DeviceKind::from_label(&dev.device_type);
    img(embedded_image_source(&device_fallback_icon(kind), cx))
        .size(px(side))
        .flex_shrink_0()
        .object_fit(ObjectFit::Contain)
}

impl CloudFindView {
    pub(super) fn panel_header(
        &self,
        count: usize,
        layout: PageLayout,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let syncing = self.cloud_syncing(cx);
        let status = if syncing {
            tr("同步中…", "Syncing…").into()
        } else if count == 0 {
            tr("暂无设备", "No devices").into()
        } else {
            match current_locale() {
                Locale::ZhCn => format!("{count} 台"),
                Locale::EnUs => count.to_string(),
            }
        };
        let (chevron, toggle_label) = if self.panel_collapsed {
            ("icons/chevron_down.svg", tr("展开设备面板", "Expand device panel"))
        } else {
            ("icons/chevron_up.svg", tr("收起设备面板", "Collapse device panel"))
        };
        // 只让标题和状态响应窗口拖动，地图上沿仍可平移或双击缩放。
        div()
            .debug_selector(|| "find-header".into())
            .h(px(PAGE_HEADER_HEIGHT_PX))
            .pl_4()
            .pr_3()
            .flex()
            .items_center()
            .child(
                div()
                    .window_drag_area()
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        layout
                            .title(SidebarNavItem::CloudFind.label(), palette)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(status),
                    ),
            )
            .child(
                PageLayout::actions()
                    .when(count > 0, |row| {
                        row.child(
                            ui_icon_button("find-toggle", chevron, palette.text_secondary, palette)
                                .debug_selector(|| "find-toggle".into())
                                .role(Role::Button)
                                .aria_label(toggle_label)
                                .rounded_full()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.panel_collapsed = !this.panel_collapsed;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        ui_icon_button(
                            "find-panel-sync-btn",
                            "icons/refresh.svg",
                            if syncing {
                                palette.accent
                            } else {
                                palette.text_primary
                            },
                            palette,
                        )
                        .debug_selector(|| "find-sync".into())
                        .role(Role::Button)
                        .aria_label(tr("刷新设备列表", "Refresh devices"))
                        .rounded_full()
                        .on_click(cx.listener(|this, _, _, cx| this.sync_cloud_all(cx))),
                    ),
            )
    }

    pub(super) fn device_list(
        &self,
        devices: &[CloudFindDeviceView],
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        const ROW_HEIGHT_PX: f32 = 44.0;
        let rows = devices.iter().enumerate().map(|(index, dev)| {
            let fid = dev.fid.clone();
            let active = self.selected_cloud_find_fid.as_ref() == Some(&fid);
            div()
                .id(("find-float-dev-row", index))
                .debug_selector(move || format!("find-row-{index}"))
                .role(Role::Button)
                .aria_label(dev.display_name.clone())
                .h(px(ROW_HEIGHT_PX))
                .flex_shrink_0()
                .rounded(px(RADIUS_CARD))
                .px_3()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .text_size(px(FONT_MD))
                .text_color(palette.text_primary)
                .when(active, |row| {
                    row.bg(palette.accent_bg)
                        .text_color(palette.accent)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |row| {
                    row.hover(move |s| s.bg(palette.surface_hover))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_cloud_find_device(fid.clone(), cx);
                }))
                .child(device_icon(dev, 28.0, cx))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(dev.display_name.clone()),
                )
                .when_some(dev.battery_level, |row, level| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(format!("{level}%")),
                    )
                })
                .child(
                    div()
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(if dev.online {
                            palette.map_online_dot
                        } else {
                            palette.offline_dot
                        }),
                )
        });
        div()
            .debug_selector(|| "find-device-list".into())
            .mx_2()
            .h(px(ROW_HEIGHT_PX * devices.len().min(4) as f32))
            .overflow_hidden()
            .child(scroll_view(
                "cloud-find-devices-scroll",
                div().children(rows),
            ))
    }

    pub(super) fn device_actions(
        &self,
        dev: &CloudFindDeviceView,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let mut meta = vec![if dev.online {
            tr("在线", "Online").to_owned()
        } else {
            tr("离线", "Offline").to_owned()
        }];
        if let Some(level) = dev.battery_level {
            meta.push(if dev.battery_charging {
                match current_locale() {
                    Locale::ZhCn => format!("{level}% 充电中"),
                    Locale::EnUs => format!("{level}% Charging"),
                }
            } else {
                format!("{level}%")
            });
        }
        let model = dev.model_name.trim();
        if !model.is_empty() && !dev.display_name.contains(model) {
            meta.push(model.to_owned());
        }
        let LocationDetails {
            address_line,
            updated_at,
            copy_str,
            map_url,
        } = LocationDetails::new(dev);
        let link = |id: &'static str, label: &'static str| {
            ui_button(id, label, ButtonVariant::Ghost, ButtonSize::Sm, palette)
                .debug_selector(move || id.into())
                .px_1p5()
                .text_color(palette.accent)
                .rounded_full()
        };
        div()
            .debug_selector(|| "find-device-actions".into())
            .mx_4()
            .mt_2()
            .pt_3()
            .pb_4()
            .border_t_1()
            .border_color(palette.border)
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(device_icon(dev, 40.0, cx))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(FONT_TITLE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child(dev.display_name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(palette.text_secondary)
                                    .child(meta.join(" · ")),
                            ),
                    ),
            )
            .child(
                div()
                    .mt_2p5()
                    .text_size(px(FONT_BODY_COMPACT))
                    .line_height(px(18.0))
                    .line_clamp(2)
                    .overflow_hidden()
                    .text_color(palette.text_primary)
                    .child(address_line),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .children(updated_at),
                    )
                    .child(link("find-card-copy-btn", tr("复制", "Copy")).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.services.copy_text_with_toast(
                                copy_str.clone(),
                                tr("已复制设备位置信息", "Device location copied"),
                                cx,
                            );
                        },
                    )))
                    .when_some(map_url, |row, url| {
                        row.child(link("find-card-open-map-btn", tr("打开地图", "Open Map")).on_click(
                            move |_, _, _| {
                                SystemApi::open_external_url(&url);
                            },
                        ))
                    }),
            )
            .child(self.command_buttons(dev, palette, cx))
    }

    fn command_buttons(
        &self,
        dev: &CloudFindDeviceView,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let button = |id: &'static str, label: &'static str, variant| {
            ui_button(id, label, variant, ButtonSize::Lg, palette)
                .debug_selector(move || id.into())
                .rounded_full()
                .px_2()
                .flex_1()
        };
        let ring = dev.clone();
        let locate = dev.clone();
        div()
            .mt_2()
            .flex()
            .gap_2()
            .child(
                button("find-card-ring-btn", tr("播放声音", "Play Sound"), ButtonVariant::Primary)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.trigger_cloud_find_command(
                            ring.clone(),
                            FindCommand::Ring,
                            tr("播放声音", "Play Sound"),
                            cx,
                        );
                    })),
            )
            .when(dev.can_stop_ring, |row| {
                let stop = dev.clone();
                row.child(
                    button("find-card-stop-ring-btn", tr("停止", "Stop"), ButtonVariant::Subtle)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_cloud_find_command(
                                stop.clone(),
                                FindCommand::StopRing,
                                tr("停止响铃", "Stop Ring"),
                                cx,
                            );
                        })),
                )
            })
            .child(
                button(
                    "find-card-locate-btn",
                    tr("刷新位置", "Refresh"),
                    ButtonVariant::AccentTint,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.refresh_cloud_find_device(locate.clone(), cx);
                })),
            )
    }
}
