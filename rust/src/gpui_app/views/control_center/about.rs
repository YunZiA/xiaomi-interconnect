use gpui::{
    ClipboardItem, Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div,
    px, rgb,
};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

impl InterconnectWorkspace {
    /// Tab 5: `关于` — Client Version, Diagnostics Copy & Shutdown Service
    pub(super) fn render_control_tab_about(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let div_col = Self::control_row_divider(palette);
        let diag_summary = format!(
            "version={} build={} phase={} service_running={} devices={}",
            self.snapshot.app_version,
            self.snapshot.build_id,
            self.snapshot.phase,
            self.snapshot.service_running,
            self.snapshot.connected_device_count,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                ui_grouped_card(palette)
                    .child(
                        div()
                            .w_full()
                            .py_3p5()
                            .min_h(px(54.0))
                            .border_b_1()
                            .border_color(div_col)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(if palette.is_dark {
                                                rgb(0xF5F5F7)
                                            } else {
                                                rgb(0x1D1D1F)
                                            })
                                            .child("客户端版本"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(0x8E8E93))
                                            .child(format!(
                                                "v{} ({})",
                                                self.snapshot.app_version, self.snapshot.build_id
                                            )),
                                    ),
                            )
                            .child(
                                ui_button(
                                    "ctrl-copy-diag-btn",
                                    "复制诊断",
                                    ButtonVariant::AccentTint,
                                    ButtonSize::Md,
                                    palette,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        diag_summary.clone(),
                                    ));
                                    this.show_toast("已复制运行状态诊断信息", cx);
                                })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .py_3p5()
                            .min_h(px(54.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(if palette.is_dark {
                                                rgb(0xF5F5F7)
                                            } else {
                                                rgb(0x1D1D1F)
                                            })
                                            .child("退出后台协同服务"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(0x8E8E93))
                                            .child("停止守护进程、状态栏托盘并关闭主窗口"),
                                    ),
                            )
                            .child(
                                ui_button(
                                    "ctrl-shutdown-daemon-btn",
                                    "停止并退出",
                                    ButtonVariant::DangerTint,
                                    ButtonSize::Md,
                                    palette,
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let _ = this.client.shutdown_daemon();
                                    window.remove_window();
                                    cx.quit();
                                })),
                            ),
                    ),
            )
    }
}
