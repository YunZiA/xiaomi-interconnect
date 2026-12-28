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
            crate::i18n::tr("未登录小米账号", "Not Signed In").to_owned()
        } else if !snapshot.account_nickname.is_empty() {
            snapshot.account_nickname.clone()
        } else {
            crate::i18n::tr("小米账号（已连接）", "Xiaomi Account (Connected)").to_owned()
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
                                crate::i18n::tr(
                                    "登录后自动发现同账号小米设备",
                                    "Sign in to discover Xiaomi devices on the same account",
                                )
                                .to_owned()
                            } else if snapshot.account_user_id.is_empty() {
                                crate::i18n::tr("已登录", "Signed In").into()
                            } else {
                                match crate::i18n::current_locale() {
                                    crate::i18n::Locale::ZhCn => {
                                        format!("小米 ID {}", snapshot.account_user_id)
                                    }
                                    crate::i18n::Locale::EnUs => {
                                        format!("Xiaomi ID {}", snapshot.account_user_id)
                                    }
                                }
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
                crate::i18n::tr("退出登录", "Sign Out"),
                crate::i18n::tr("确认退出", "Confirm Sign Out"),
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
                    Some(crate::i18n::tr("正在退出小米账号…", "Signing out…").into()),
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
                                crate::i18n::tr("已退出小米账号", "Signed out of Xiaomi Account"),
                                cx,
                            ),
                            Err(err) => {
                                let msg = match crate::i18n::current_locale() {
                                    crate::i18n::Locale::ZhCn => {
                                        format!("退出小米账号失败：{err}")
                                    }
                                    crate::i18n::Locale::EnUs => {
                                        format!("Failed to sign out: {err}")
                                    }
                                };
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
                crate::i18n::tr("立即登录", "Sign In"),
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
            crate::i18n::tr("设备标识", "Device ID"),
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
                            crate::i18n::tr("已复制本机设备标识", "Device ID copied"),
                            cx,
                        );
                    }))
            });
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(
                crate::i18n::tr("本机信息", "This Device"),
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
                            crate::i18n::tr(
                                "本机名称已保存，设备广播将自动更新",
                                "Device name saved; discovery broadcast will update automatically",
                            ),
                            cx,
                        );
                    }
                    Err(error) => {
                        let msg = match crate::i18n::current_locale() {
                            crate::i18n::Locale::ZhCn => format!("保存本机名称失败：{error}"),
                            crate::i18n::Locale::EnUs => {
                                format!("Failed to save device name: {error}")
                            }
                        };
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
