//! `关于`分页：客户端版本标识与后台协同服务退出控制。

use gpui::{
    ClipboardItem, Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    StyledImage, div, img, px,
};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

impl InterconnectWorkspace {
    /// 渲染`关于`页。
    pub(super) fn render_control_tab_about(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let div_col = Self::control_row_divider(palette);
        let quit_confirming = self.confirm_token.as_deref() == Some("ctrl_shutdown_daemon");
        let diag_summary = format!(
            "version={} build={} phase={} service_running={} devices={}",
            self.snapshot.app_version,
            self.snapshot.build_id,
            self.snapshot.phase,
            self.snapshot.service_running,
            self.snapshot.connected_device_count,
        );
        let service_sub = if !self.snapshot.cross_device_flow_enabled {
            "已暂停 · 跨设备流转已关闭（点击将关闭主窗口与系统托盘）".to_owned()
        } else if self.snapshot.service_running {
            format!(
                "运行中 · 已连接 {} 台设备（退出将同时关闭后台服务与托盘）",
                self.snapshot.connected_device_count
            )
        } else {
            "未运行（点击将关闭主窗口与系统托盘）".to_owned()
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                ui_grouped_card(palette)
                    .child(
                        div()
                            .w_full()
                            .py_3()
                            .min_h(px(56.0))
                            .border_b_1()
                            .border_color(div_col)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        img(self.icon_path.clone())
                                            .w(px(36.0))
                                            .h(px(36.0))
                                            .flex_shrink_0()
                                            .rounded(px(8.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_size(px(14.5))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(palette.text_primary)
                                                    .child("小米互联"),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.5))
                                                    .text_color(palette.text_muted)
                                                    .child(format!(
                                                        "v{} ({})",
                                                        self.snapshot.app_version,
                                                        self.snapshot.build_id
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                ui_button(
                                    "ctrl-copy-diag-btn",
                                    "复制版本",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        diag_summary.clone(),
                                    ));
                                    this.show_toast("已复制版本与运行状态信息", cx);
                                })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .py_2p5()
                            .min_h(px(46.0))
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
                                            .text_size(px(13.5))
                                            .text_color(palette.text_primary)
                                            .child("后台协同服务"),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .text_color(palette.text_muted)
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
                                    ButtonVariant::DangerTint,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if !this.request_confirm("ctrl_shutdown_daemon", cx) {
                                        return;
                                    }
                                    let _ = this.client.shutdown_service();
                                    window.remove_window();
                                    cx.quit();
                                })),
                            ),
                    ),
            )
    }
}
