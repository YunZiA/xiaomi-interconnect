//! `通知`分页：系统桌面弹窗、托盘闪烁与手机通知流转记录入口。

use gpui::{Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

impl InterconnectWorkspace {
    /// 渲染`通知`设置页。
    pub(super) fn render_control_tab_notifications(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = self.snapshot.notifications.len();
        let relay_subtitle = if !self.snapshot.cross_device_flow_enabled {
            "跨设备流转总开关已关闭（可在「设备互联」中开启）".to_owned()
        } else if !self.snapshot.notification_relay_enabled {
            "跨设备通知流转已关闭（可在「设备互联」中开启）".to_owned()
        } else if count > 0 {
            format!("当前已记录 {count} 条手机短信、验证码与应用通知")
        } else {
            "手机收到的短信、验证码与应用通知会自动流转至列表".to_owned()
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                ui_grouped_card(palette)
                    .child(self.render_control_switch_row(
                        "ctrl-notify-switch",
                        "启用系统通知",
                        Some("收到剪贴板、互传文件或流转通知时弹出桌面提醒"),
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
                        "状态栏图标闪烁",
                        Some("收到跨端剪贴板更新时闪烁托盘图标"),
                        self.snapshot.tray_flash_enabled,
                        false,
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
                    ))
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
                                            .child("手机流转通知"),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .text_color(palette.text_muted)
                                            .child(relay_subtitle),
                                    ),
                            )
                            .child(
                                ui_button(
                                    "ctrl-open-notify-history-btn",
                                    "查看记录",
                                    ButtonVariant::AccentTint,
                                    ButtonSize::Sm,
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
