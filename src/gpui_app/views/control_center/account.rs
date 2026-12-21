//! `我的账号`分页：小米账号登录状态与本机名称、设备标识管理。

use gpui::{Context, IntoElement, ParentElement, Styled, div, prelude::*, px};

use super::ControlCenterModal;
use crate::gpui_app::assets::avatar_image_sized;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, card_bg as comp_card_bg, row_divider_color as comp_row_divider,
    ui_button, ui_grouped_card, ui_section_label,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;

impl ControlCenterModal {
    /// 渲染账号资料卡片与本机设备信息卡片。
    pub(super) fn render_control_tab_account(
        &self,
        palette: ThemePalette,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let div_col = comp_row_divider(palette);
        let display_name = if !self.snapshot(cx).logged_in {
            "未登录小米账号".to_owned()
        } else if !self.snapshot(cx).account_nickname.is_empty() {
            self.snapshot(cx).account_nickname.clone()
        } else {
            "小米账号（已连接）".to_owned()
        };
        let logout_confirming = self.confirm.as_deref() == Some("ctrl_logout");
        let device_name_changed =
            self.device_name_input.read(cx).text().trim() != self.snapshot(cx).device_name;
        let show_save_btn = device_name_changed || self.device_name_saving;
        let save_device_name_enabled = device_name_changed && !self.device_name_saving;
        let device_id = self.snapshot(cx).device_id.clone();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_3()
                    .rounded(px(12.0))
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
                            .gap_3()
                            .child(
                                if let Some(ref avatar_path) = self.snapshot(cx).account_avatar_path
                                {
                                    avatar_image_sized(avatar_path, 42.0, scale_factor)
                                        .into_any_element()
                                } else {
                                    div()
                                        .w(px(42.0))
                                        .h(px(42.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(palette.accent_solid)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(15.0))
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
                                            .text_size(px(14.5))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child(display_name),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .text_color(palette.text_muted)
                                            .child(if !self.snapshot(cx).logged_in {
                                                "登录后自动发现同账号小米设备".to_owned()
                                            } else {
                                                format!(
                                                    "小米 ID · {}",
                                                    self.snapshot(cx).account_user_id
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .child(if self.snapshot(cx).logged_in {
                        ui_button(
                            "ctrl-logout-btn",
                            if logout_confirming {
                                "确认退出"
                            } else {
                                "退出登录"
                            },
                            if logout_confirming {
                                ButtonVariant::DangerTint
                            } else {
                                ButtonVariant::Subtle
                            },
                            ButtonSize::Sm,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.request_confirm("ctrl_logout", cx) {
                                return;
                            }
                            this.update_snapshot(cx, |snapshot| snapshot.logged_in = false);
                            cx.notify();
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                let (result, snap) = cx
                                    .background_executor()
                                    .spawn(async move {
                                        let result = client.logout();
                                        (result, client.fetch_snapshot())
                                    })
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    this.replace_snapshot(snap, cx);
                                    match result {
                                        Ok(()) => this.show_toast("已退出小米账号", cx),
                                        Err(err) => {
                                            this.show_toast(format!("退出小米账号失败：{err}"), cx)
                                        }
                                    }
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
                            ButtonSize::Sm,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_login_view(cx);
                        }))
                        .into_any_element()
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label("本机信息", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(
                                div()
                                    .w_full()
                                    .py_2p5()
                                    .min_h(px(44.0))
                                    .border_b_1()
                                    .border_color(div_col)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(13.5))
                                            .text_color(palette.text_primary)
                                            .child("本机名称"),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .justify_end()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .h(px(30.0))
                                                    .w(px(210.0))
                                                    .max_w_full()
                                                    .px_2p5()
                                                    .rounded(px(7.0))
                                                    .bg(palette.input_bg)
                                                    .border_1()
                                                    .border_color(palette.border)
                                                    .flex()
                                                    .items_center()
                                                    .text_size(px(13.0))
                                                    .text_color(palette.text_primary)
                                                    .child(self.device_name_input.clone()),
                                            )
                                            .when(show_save_btn, |row| {
                                                row.child(
                                                    ui_button(
                                                        "ctrl-device-name-save-btn",
                                                        if self.device_name_saving {
                                                            "保存中…"
                                                        } else {
                                                            "保存"
                                                        },
                                                        ButtonVariant::Primary,
                                                        ButtonSize::Sm,
                                                        palette,
                                                    )
                                                    .when(save_device_name_enabled, |button| {
                                                        button.on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                window
                                                                    .focus(&this.focus_handle, cx);
                                                                this.save_device_name(cx);
                                                            },
                                                        ))
                                                    })
                                                    .when(!save_device_name_enabled, |button| {
                                                        button.cursor_default().opacity(0.6)
                                                    }),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .py_2p5()
                                    .min_h(px(42.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(13.5))
                                            .text_color(palette.text_primary)
                                            .child("设备标识"),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .items_center()
                                            .justify_end()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .max_w_full()
                                                    .truncate()
                                                    .text_size(px(12.5))
                                                    .text_color(palette.text_secondary)
                                                    .child(if device_id.is_empty() {
                                                        "—".to_owned()
                                                    } else {
                                                        device_id.clone()
                                                    }),
                                            )
                                            .when(!device_id.is_empty(), |row| {
                                                row.child(
                                                    ui_button(
                                                        "ctrl-copy-device-id-btn",
                                                        "复制",
                                                        ButtonVariant::Subtle,
                                                        ButtonSize::Sm,
                                                        palette,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.copy_text_with_toast(
                                                            device_id.clone(),
                                                            "已复制本机设备标识",
                                                            cx,
                                                        );
                                                    })),
                                                )
                                            }),
                                    ),
                            ),
                    ),
            )
    }

    /// 保存本机名称并刷新服务快照；失败时保留输入内容供用户修正重试。
    pub(crate) fn save_device_name(&mut self, cx: &mut Context<Self>) {
        if self.device_name_saving {
            return;
        }
        let name = self.device_name_input.read(cx).text().trim().to_owned();
        if name == self.snapshot(cx).device_name {
            return;
        }

        self.device_name_saving = true;
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    client
                        .set_device_name(&name)
                        .map_err(|error| error.to_string())?;
                    Ok::<_, String>(client.fetch_snapshot())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.device_name_saving = false;
                match result {
                    Ok(snapshot) => {
                        this.replace_snapshot(snapshot, cx);
                        let name = this.snapshot(cx).device_name.clone();
                        this.last_synced_device_name = name.clone();
                        this.device_name_input
                            .update(cx, |input, cx| input.set_text(name, cx));
                        this.show_toast("本机名称已保存，设备广播将自动更新", cx);
                    }
                    Err(error) => this.show_toast(format!("保存本机名称失败：{error}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_spoof_as_pad(&mut self, cx: &mut Context<Self>) {
        let next = !self.snapshot(cx).spoof_as_pad;
        self.update_snapshot(cx, |snapshot| snapshot.spoof_as_pad = next);
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let r = client.set_spoof_as_pad(next);
                    let snap = client.fetch_snapshot();
                    (r, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(snap, cx);
                match res {
                    Ok(()) => this.show_toast(
                        if next {
                            "已切换为平板标识，正在同步至手机"
                        } else {
                            "已切换为电脑标识，正在同步至手机"
                        },
                        cx,
                    ),
                    Err(err) => {
                        this.show_toast(format!("保存设备标识失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
