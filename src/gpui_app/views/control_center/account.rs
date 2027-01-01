//! `我的账号`分页：小米账号登录状态与本机名称、设备标识管理。

mod device_name;

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_BODY_SM, RADIUS_CARD};
use gpui::{
    div, prelude::*, px, svg, Context, Div, IntoElement, ParentElement, Styled, Svg, Window,
};

use super::{
    layout::{card, card_action_button},
    AppSnapshot, ControlCenterModal, Domain,
};
use crate::gpui_app::assets::avatar_image_sized;
use crate::gpui_app::components::{ui_button, ui_section_label, ButtonSize, ButtonVariant};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;

impl ControlCenterModal {
    pub(super) fn render_control_tab_account(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snapshot = self.snapshot(cx);
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            .child(Self::profile(&snapshot, palette, window.scale_factor()))
            .child(self.device_info(palette, window, cx))
            .child(self.account_action(palette, cx))
    }

    fn profile(snapshot: &AppSnapshot, palette: ThemePalette, scale_factor: f32) -> gpui::Div {
        let display_name = if !snapshot.logged_in {
            tr!(account::not_signed_in).to_owned()
        } else if !snapshot.account_nickname.is_empty() {
            snapshot.account_nickname.clone()
        } else {
            tr!(account::xiaomi_account_connected).to_owned()
        };

        div()
            .debug_selector(|| "settings-profile".into())
            .w_full()
            .h(px(144.))
            .px_4()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(Self::avatar(snapshot, palette, scale_factor))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_0p5()
                    .child(
                        div()
                            .debug_selector(|| "settings-profile-name".into())
                            .max_w_full()
                            .truncate()
                            .text_size(px(17.))
                            .line_height(px(24.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.text_primary)
                            .child(display_name),
                    )
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .text_size(px(FONT_BODY_SM))
                            .line_height(px(18.))
                            .text_color(palette.text_secondary)
                            .child(if !snapshot.logged_in {
                                tr!(account::sign_in_hint).to_owned()
                            } else if snapshot.account_user_id.is_empty() {
                                tr!(account::signed_in).into()
                            } else {
                                tr!(account::xiaomi_id, snapshot.account_user_id)
                            }),
                    ),
            )
    }

    fn avatar(snapshot: &AppSnapshot, palette: ThemePalette, scale: f32) -> gpui::AnyElement {
        const SIDE: f32 = 60.;
        if let Some(path) = snapshot
            .account_avatar_path
            .as_ref()
            .filter(|_| snapshot.logged_in)
        {
            return avatar_image_sized(path, SIDE, scale).into_any_element();
        }
        div()
            .size(px(SIDE))
            .flex_shrink_0()
            .rounded_full()
            .bg(palette.avatar_placeholder_bg)
            .child(
                svg()
                    .path("icons/account.svg")
                    .size_full()
                    .text_color(gpui::white()),
            )
            .into_any_element()
    }

    fn account_action(&self, palette: ThemePalette, cx: &Context<Self>) -> impl IntoElement {
        let logout_confirming = self.confirm.as_deref() == Some("ctrl_logout");
        if self.snapshot(cx).logged_in {
            card_action_button(
                "ctrl-logout-btn",
                tr!(account::sign_out),
                tr!(account::confirm_sign_out),
                logout_confirming,
                palette,
            )
            .debug_selector(|| "settings-account-action".into())
            .on_click(cx.listener(|this, _, _, cx| {
                if this.busy_message(cx).is_some() {
                    return;
                }
                if !this.request_confirm("ctrl_logout", cx) {
                    return;
                }
                this.set_busy_message(
                    Some(tr!(account::signing_out).into()),
                    cx,
                );
                cx.notify();
                let client = this.client.clone();
                cx.spawn(async move |this, cx| {
                    let result = client.account().logout().await;
                    let _ = this.update(cx, |this, cx| {
                        this.set_busy_message(None, cx);
                        this.align_account(cx);
                        match result {
                            Ok(()) => this.show_toast(
                                tr!(account::signed_out_of_xiaomi_account),
                                cx,
                            ),
                            Err(err) => {
                                let msg = tr!(account::sign_out_failed, err);
                                this.show_toast(msg, cx);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }))
        } else {
            ui_button(
                "ctrl-login-btn",
                tr!(account::sign_in),
                ButtonVariant::Primary,
                ButtonSize::Xl,
                palette,
            )
            .debug_selector(|| "settings-account-action".into())
            .w_full()
            .h(px(48.))
            .text_size(px(FONT_BODY_LG))
            .font_weight(gpui::FontWeight::MEDIUM)
            .rounded(px(RADIUS_CARD))
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_login_view(cx);
            }))
        }
    }

    fn device_info(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let device_id = self.snapshot(cx).device_id.clone();
        let id_row = Self::device_row(
            tr!(account::device_id),
            "settings-device-id-label",
            palette,
        )
            .id("ctrl-device-id")
            .child(
                Self::device_value(
                    if device_id.is_empty() {
                        "—".into()
                    } else {
                        device_id.clone()
                    },
                    palette,
                )
                .debug_selector(|| "settings-id-value".into()),
            )
            .when(!device_id.is_empty(), |row| {
                row.group("device-info-row")
                    .cursor_pointer()
                    .child(
                        Self::device_indicator("icons/copy.svg", palette)
                            .debug_selector(|| "settings-copy-id".into()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy_text_with_toast(
                            device_id.clone(),
                            tr!(account::device_id_copied),
                            cx,
                        );
                    }))
            });
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(
                tr!(account::this_device),
                palette,
            ))
            .child(
                card(palette)
                    .child(self.device_name_row(palette, window, cx))
                    .child(id_row),
            )
    }

    fn device_row(label: &'static str, selector: &'static str, palette: ThemePalette) -> Div {
        div()
            .w_full()
            .h(px(56.))
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .debug_selector(|| selector.into())
                    .flex_shrink_0()
                    .mr_1()
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(label),
            )
    }

    fn device_value(value: String, palette: ThemePalette) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_right()
            .text_size(px(FONT_BODY_SM))
            .text_color(palette.text_secondary)
            .group_hover("device-info-row", move |s| {
                s.text_color(palette.text_primary)
            })
            .child(value)
    }

    fn device_indicator(path: &'static str, palette: ThemePalette) -> Svg {
        svg()
            .path(path)
            .size(px(16.))
            .flex_shrink_0()
            .text_color(palette.text_muted)
            .group_hover("device-info-row", move |s| {
                s.text_color(palette.text_primary)
            })
    }

    /// 回车和点击保存都收起键盘焦点。失败时保留草稿供用户修正重试。
    fn save_device_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.device_name_saving {
            return;
        }
        let name = self.device_name_input.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        if name == self.snapshot(cx).device_name {
            cx.notify();
            return;
        }

        self.device_name_saving = true;
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(Domain::Settings, cx);
        cx.spawn(async move |this, cx| {
            let result = client.settings().set_device_name(name.clone()).await;
            let _ = this.update(cx, |this, cx| {
                this.device_name_saving = false;
                match result {
                    Ok(()) => {
                        this.last_synced_device_name.clone_from(&name);
                        this.update_snapshot(Domain::Settings, cx, |snapshot| {
                            snapshot.device_name.clone_from(&name);
                        });
                        // 只回写本次提交的输入，保留请求期间产生的尚未提交草稿。
                        if this.device_name_input.read(cx).text().trim() == name {
                            this.device_name_input
                                .update(cx, |input, cx| input.set_text_silent(name, cx));
                        }
                        this.show_toast(
                            tr!(account::device_name_saved),
                            cx,
                        );
                    }
                    Err(error) => {
                        let msg = tr!(account::save_name_failed, error);
                        this.show_toast(msg, cx);
                    }
                }
                cx.notify();
            });
            drop(command);
        })
        .detach();
    }
}
