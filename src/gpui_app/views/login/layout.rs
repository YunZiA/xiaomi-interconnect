//! 登录页顶栏留白仅保留系统窗口控件与拖拽区，正文居中展示独立白块，底部提供单动作切换。

use gpui::{div, prelude::*, px, svg, Context, FontWeight, Role, Window};

use super::{LoginMode, LoginStage, LoginView};
use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, HEADER_HEIGHT_PX};
#[cfg(not(target_os = "macos"))]
use crate::gpui_app::components::{
    ui_button, ui_icon_button, ButtonSize, ButtonVariant, IconButtonExt,
};
use crate::gpui_app::components::{FocusScopeExt, FocusableControlExt, WindowDragExt};
use crate::gpui_app::theme::{current_theme_mode, ThemePalette};
use crate::i18n::tr;

impl Render for LoginView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(current_theme_mode(), window.appearance());

        div()
            .id("compact-login-root")
            .track_focus(&self.root_focus.clone().tab_stop(false))
            .focus_scope(10, cx)
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.login_bg)
            .child(self.title_bar(palette, cx))
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .max_w(px(344.0))
                    .mx_auto()
                    .px_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(match self.login_mode {
                        LoginMode::Qr => self.render_qr(palette, window, cx).into_any_element(),
                        LoginMode::Password => {
                            self.render_form(palette, window, cx).into_any_element()
                        }
                    }),
            )
            .child(self.footer_switch(palette, window, cx))
    }
}

impl LoginView {
    #[cfg_attr(target_os = "macos", allow(unused_variables))]
    fn title_bar(&self, palette: ThemePalette, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(target_os = "macos")]
        {
            // 左侧 80px 避让原生红绿灯不挂拖拽，其余顶栏区域留白并允许拖动窗口。
            div()
                .id("compact-login-header")
                .debug_selector(|| "login-header".into())
                .w_full()
                .h(px(HEADER_HEIGHT_PX))
                .flex_shrink_0()
                .flex()
                .items_center()
                .child(div().w(px(80.0)).h_full().flex_shrink_0())
                .child(div().flex_1().h_full().window_drag_area())
        }
        #[cfg(not(target_os = "macos"))]
        {
            div()
                .id("compact-login-header")
                .debug_selector(|| "login-header".into())
                .w_full()
                .h(px(HEADER_HEIGHT_PX))
                .px_3()
                .flex_shrink_0()
                .flex()
                .items_center()
                .child(
                    div()
                        .w(px(88.0))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .child(
                            ui_button(
                                "compact-login-quit-daemon",
                                tr("退出服务", "Quit"),
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_qr_session();
                                this.client.system().shutdown();
                                window.remove_window();
                                cx.quit();
                            })),
                        ),
                )
                .child(div().flex_1().h_full().window_drag_area())
                .child(
                    div()
                        .w(px(88.0))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(
                            ui_icon_button(
                                "compact-login-close-btn",
                                "icons/close.svg",
                                palette.text_secondary,
                                palette,
                            )
                            .with_hint(tr("关闭窗口", "Close window"), palette)
                            .on_click(cx.listener(|this, _, window, _| {
                                this.cancel_qr_session();
                                crate::gpui_app::hide_active_workspace_window(window);
                            })),
                        ),
                )
        }
    }

    fn footer_switch(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = self.busy_message(cx).is_some();
        let (id, icon, label, target) = match (self.login_mode, &self.login_stage) {
            (LoginMode::Qr, _) => (
                "login-mode-password",
                None,
                tr("密码登录", "Sign in with password"),
                Some(LoginMode::Password),
            ),
            (LoginMode::Password, LoginStage::Credentials) => (
                "login-mode-qr",
                None,
                tr("扫码登录", "Sign in with QR code"),
                Some(LoginMode::Qr),
            ),
            (LoginMode::Password, LoginStage::EnterCode(_)) => (
                "login-back",
                Some("icons/arrow_left.svg"),
                tr("返回", "Back"),
                None,
            ),
        };
        let weak = cx.weak_entity();

        // 与 44px 顶栏构成上下镜像对称，确保标题与切换入口距窗口上下边等距。
        div()
            .w_full()
            .h(px(HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .role(Role::Button)
                    .aria_label(label)
                    .h(px(28.0))
                    .px_3()
                    .rounded_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(FONT_BODY_COMPACT))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.text_secondary)
                    .when_some(icon, |btn, path| {
                        btn.child(
                            svg()
                                .path(path)
                                .size(px(14.0))
                                .flex_shrink_0()
                                .text_color(palette.text_secondary),
                        )
                    })
                    .child(label)
                    .when(busy, |btn| btn.opacity(0.5).cursor_default())
                    .when(!busy, |btn| {
                        btn.cursor_pointer()
                            .hover(move |s| s.bg(palette.surface_hover).text_color(palette.text_primary))
                            .focusable_control(
                                &self.mode_switch_focus,
                                5,
                                palette.accent,
                                window,
                                move |window, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.activate_footer_switch(target, window, cx);
                                    });
                                },
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.activate_footer_switch(target, window, cx);
                            }))
                    }),
            )
    }
}
