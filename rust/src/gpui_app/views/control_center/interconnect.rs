use gpui::{Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px, rgb};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

impl InterconnectWorkspace {
    /// Tab 3: `设备互联` — Cross-Device Clipboard Sync Toggle & MiShare Save Location
    pub(super) fn render_control_tab_interconnect(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            // Section 1: 跨端剪贴板
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(Self::render_control_section_header("跨设备剪贴板", palette))
                    .child(
                        ui_grouped_card(palette).child(self.render_control_switch_row(
                            "ctrl-clipboard-sync-switch",
                            "跨设备剪贴板同步",
                            Some("在同账号手机与电脑之间自动同步复制的文字、图片和文件"),
                            self.snapshot.clipboard_sync_enabled,
                            true,
                            palette,
                            cx.listener(|this, _, _, cx| {
                                let next = !this.snapshot.clipboard_sync_enabled;
                                this.snapshot.clipboard_sync_enabled = next;
                                cx.notify();
                                let client = this.client.clone();
                                cx.spawn(async move |this, cx| {
                                    let snap = cx
                                        .background_executor()
                                        .spawn(async move {
                                            let _ = client.set_clipboard_sync_enabled(next);
                                            client.fetch_snapshot()
                                        })
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        this.snapshot = snap;
                                        this.show_toast(
                                            if next {
                                                "已开启跨设备剪贴板同步"
                                            } else {
                                                "已关闭跨设备剪贴板同步"
                                            },
                                            cx,
                                        );
                                        cx.notify();
                                    });
                                })
                                .detach();
                            }),
                        )),
                    ),
            )
            // Section 2: 小米互传
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(Self::render_control_section_header("小米互传", palette))
                    .child(
                        ui_grouped_card(palette).child(
                            div()
                                .w_full()
                                .py_3p5()
                                .min_h(px(56.0))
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
                                                .text_size(px(14.0))
                                                .text_color(if palette.is_dark {
                                                    rgb(0xF5F5F7)
                                                } else {
                                                    rgb(0x1D1D1F)
                                                })
                                                .child("接收文件保存位置"),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(11.5))
                                                .text_color(rgb(0x8E8E93))
                                                .child(self.snapshot.mishare_save_dir.clone()),
                                        ),
                                )
                                .child(
                                    ui_button(
                                        "ctrl-change-save-dir-btn",
                                        "更改目录",
                                        ButtonVariant::AccentTint,
                                        ButtonSize::Md,
                                        palette,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_mishare_save_dir(cx);
                                    })),
                                ),
                        ),
                    ),
            )
    }
}
