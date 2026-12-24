//! `关于`分页：客户端版本标识与后台协同服务退出控制。

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_BODY_SM, FONT_TITLE, RADIUS_CARD};
use gpui::{
    div, img, px, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, StyledImage,
};

use super::{layout::card, ControlCenterModal};
use crate::gpui_app::assets::app_icon;
use crate::gpui_app::components::{ui_button, ButtonSize, ButtonVariant};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;

impl ControlCenterModal {
    pub(super) fn render_control_tab_about(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let quit_confirming = self.confirm.as_deref() == Some("ctrl_shutdown_daemon");
        let snapshot = self.snapshot(cx);
        let diag_summary = format!(
            "version={} build={} phase={} service_running={} devices={}",
            snapshot.app_version,
            snapshot.build_id,
            snapshot.phase,
            snapshot.service_running,
            snapshot.connected_device_count,
        );
        let service_sub = if !snapshot.cross_device_flow_enabled {
            "已暂停".to_owned()
        } else if snapshot.service_running {
            format!("运行中 · 已连接 {} 台设备", snapshot.connected_device_count)
        } else {
            "未运行".to_owned()
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .w_full()
                    .h(px(144.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        img(app_icon())
                            .size(px(48.))
                            .rounded(px(RADIUS_CARD))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_TITLE))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.text_primary)
                            .child("小米互联"),
                    ),
            )
            .child(
                card(palette)
                    .child(
                        div()
                            .w_full()
                            .h(px(56.))
                            .flex()
                            .items_center()
                            .gap_3()
                            .border_b_1()
                            .border_color(palette.surface_hover)
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(FONT_BODY_LG))
                                    .text_color(palette.text_primary)
                                    .child("当前版本"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_right()
                                    .text_size(px(FONT_BODY_SM))
                                    .text_color(palette.text_secondary)
                                    .child(format!(
                                        "v{} ({})",
                                        snapshot.app_version, snapshot.build_id
                                    )),
                            )
                            .child(
                                ui_button(
                                    "ctrl-copy-diag-btn",
                                    "复制信息",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.services.copy_text_with_toast(
                                            diag_summary.clone(),
                                            "已复制版本与运行状态信息",
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .py_3p5()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(FONT_BODY_LG))
                                            .text_color(palette.text_primary)
                                            .child("后台协同服务"),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(FONT_BODY_SM))
                                            .text_color(palette.text_secondary)
                                            .child(service_sub),
                                    ),
                            )
                            .child(
                                ui_button(
                                    "ctrl-shutdown-daemon-btn",
                                    if quit_confirming {
                                        "确认退出"
                                    } else {
                                        "停止并退出"
                                    },
                                    if quit_confirming {
                                        ButtonVariant::DangerTint
                                    } else {
                                        ButtonVariant::Subtle
                                    },
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "settings-quit".into())
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        if !this.request_confirm("ctrl_shutdown_daemon", cx) {
                                            return;
                                        }
                                        this.client.system().shutdown();
                                        window.remove_window();
                                        cx.quit();
                                    },
                                )),
                            ),
                    ),
            )
    }
}
