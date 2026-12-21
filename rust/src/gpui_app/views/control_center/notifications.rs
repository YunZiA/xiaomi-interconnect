use gpui::{Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

impl InterconnectWorkspace {
    /// Tab 4: `通知` — System Notifications, Tray Flash & Phone Notification Relay
    pub(super) fn render_control_tab_notifications(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(Self::render_control_section_header("桌面提醒", palette))
            .child(
                ui_grouped_card(palette)
                    .mb_5()
                    .child(self.render_control_switch_row(
                        "ctrl-notify-switch",
                        "启用系统通知",
                        Some("收到手机剪贴板、互传文件或流转通知时弹出系统桌面通知"),
                        self.snapshot.notifications_enabled,
                        false,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot.notifications_enabled;
                            this.snapshot.notifications_enabled = next;
                            cx.notify();
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                let snap = cx
                                    .background_executor()
                                    .spawn(async move {
                                        let _ = client.set_notifications(next);
                                        client.fetch_snapshot()
                                    })
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    this.snapshot = snap;
                                    cx.notify();
                                });
                            })
                            .detach();
                        }),
                    ))
                    .child(self.render_control_switch_row(
                        "ctrl-flash-switch",
                        "状态栏图标闪烁提示",
                        Some("收到跨端剪贴板更新时闪烁状态栏图标"),
                        self.snapshot.tray_flash_enabled,
                        true,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot.tray_flash_enabled;
                            this.snapshot.tray_flash_enabled = next;
                            cx.notify();
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                let snap = cx
                                    .background_executor()
                                    .spawn(async move {
                                        let _ = client.set_tray_flash(next);
                                        client.fetch_snapshot()
                                    })
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    this.snapshot = snap;
                                    cx.notify();
                                });
                            })
                            .detach();
                        }),
                    )),
            )
            .child(Self::render_control_section_header(
                "跨端通知流转",
                palette,
            ))
            .child(
                ui_grouped_card(palette).child(
                    div()
                        .w_full()
                        .py_3p5()
                        .min_h(px(58.0))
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
                                        .text_size(px(14.5))
                                        .text_color(palette.text_primary)
                                        .child("接收手机流转通知"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_secondary)
                                        .child("当连接的手机收到短信、验证码或应用通知时，自动流转至本机桌面弹窗并记录到「通知流转」页"),
                                ),
                        )
                        .child(
                            ui_button(
                                "ctrl-open-notify-history-btn",
                                "查看通知历史",
                                ButtonVariant::AccentTint,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_sidebar_item(
                                    crate::gpui_app::workspace::SidebarNavItem::Notifications,
                                    cx,
                                );
                            })),
                        ),
                ),
            )
    }
}
