use gpui::{Context, IntoElement, ParentElement, Styled, div, prelude::*, px, rgb};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, avatar_image_sized};

impl InterconnectWorkspace {
    /// Tab 1: `我的账号` — Avatar, Nickname, Xiaomi ID, Local Device Name & Logout
    pub(super) fn render_control_tab_account(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = Self::control_card_bg(palette);
        let display_name = if !self.snapshot.logged_in {
            "未登录小米账号".to_owned()
        } else if !self.snapshot.account_nickname.is_empty() {
            self.snapshot.account_nickname.clone()
        } else {
            "小米账号（已连接）".to_owned()
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .w_full()
                    .px_5()
                    .py_4()
                    .rounded(px(14.0))
                    .bg(card_bg)
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .gap_3p5()
                            .child(
                                if let Some(ref avatar_path) = self.snapshot.account_avatar_path {
                                    avatar_image_sized(
                                        avatar_path,
                                        48.0,
                                        self.window_scale_factor,
                                    )
                                    .into_any_element()
                                } else {
                                    div()
                                        .w(px(48.0))
                                        .h(px(48.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(rgb(0x3478F6))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(17.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(gpui::white())
                                        .child("米")
                                        .into_any_element()
                                },
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(15.5))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(if palette.is_dark {
                                                rgb(0xF5F5F7)
                                            } else {
                                                rgb(0x1D1D1F)
                                            })
                                            .child(display_name),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(12.0))
                                            .text_color(rgb(0x8E8E93))
                                            .child(if !self.snapshot.logged_in {
                                                "登录后自动发现同账号小米手机".to_owned()
                                            } else {
                                                format!("小米 ID：{}", self.snapshot.account_user_id)
                                            }),
                                    ),
                            ),
                    )
                    .child(if self.snapshot.logged_in {
                        ui_button(
                            "ctrl-logout-btn",
                            "退出登录",
                            ButtonVariant::DangerTint,
                            ButtonSize::Md,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.snapshot.logged_in = false;
                            cx.notify();
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                let snap = cx
                                    .background_executor()
                                    .spawn(async move {
                                        let _ = client.logout();
                                        client.fetch_snapshot()
                                    })
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    this.snapshot = snap;
                                    this.show_toast("已退出小米账号", cx);
                                    cx.notify();
                                });
                            })
                            .detach();
                        }))
                        .into_any_element()
                    } else {
                        ui_button(
                            "ctrl-login-btn",
                            "立即登录",
                            ButtonVariant::Primary,
                            ButtonSize::Md,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_login_view(cx);
                        }))
                        .into_any_element()
                    }),
            )
            .child(
                ui_grouped_card(palette)
                    .child(self.render_kv_row(
                        "本机名称",
                        &self.snapshot.device_name,
                        palette,
                        false,
                    ))
                    .child(self.render_kv_row(
                        "设备标识",
                        &self.snapshot.device_id,
                        palette,
                        true,
                    )),
            )
    }
}
