//! 二维码卡片：深浅主题均保持纯白高对比度底色，占位与遮罩态保持卡片与提示行位置不变。

use gpui::{div, img, prelude::*, px, Context, ObjectFit, Window};

use super::{LoginView, QrUiState};
use crate::gpui_app::components::tokens::{FONT_CAPTION, RADIUS_LOGIN_CARD};
use crate::gpui_app::components::{
    ui_button, ui_icon_button, ButtonSize, ButtonVariant, FocusableControlExt, IconButtonExt,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::tr;

impl LoginView {
    pub(super) fn render_qr(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (image, notice) = match &self.qr_state {
            QrUiState::Loading => (None, None),
            QrUiState::Ready { image } => (Some(image), None),
            QrUiState::Expired { image } => (
                image.as_ref(),
                Some((tr("二维码已过期", "QR code expired"), palette.warning)),
            ),
            QrUiState::Cancelled { image } => (
                image.as_ref(),
                Some((tr("扫码已取消", "QR sign-in cancelled"), palette.text_secondary)),
            ),
            QrUiState::Failed { image, message } => {
                (image.as_ref(), Some((message.as_str(), palette.danger)))
            }
        };

        let card = div()
            .id("login-qr-card")
            .debug_selector(|| "login-qr-card".into())
            .relative()
            .size(px(208.0))
            .flex_shrink_0()
            .p(px(12.0))
            .rounded(px(RADIUS_LOGIN_CARD))
            .bg(if image.is_some() {
                palette.qr_surface
            } else {
                palette.login_input_bg
            })
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .when_some(image, |card, image| {
                card.child(
                    // GPUI 纹理图集图块无边缘留白，放大时双线性采样会向邻近空纹素渗色；
                    // 外扩 1px 再由父容器裁剪，使 UV 始终落在二维码自身的纯白静区内。
                    div()
                        .debug_selector(|| "login-qr-clip".into())
                        .relative()
                        .size_full()
                        .overflow_hidden()
                        .child(
                            div()
                                .debug_selector(|| "login-qr-image".into())
                                .absolute()
                                .inset(px(-1.0))
                                .child(
                                    img(image.clone())
                                        .size_full()
                                        .object_fit(ObjectFit::Contain)
                                        .when(notice.is_some(), |img| img.opacity(0.22)),
                                ),
                        ),
                )
            })
            .when(notice.is_some(), |card| {
                card.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(RADIUS_LOGIN_CARD))
                        .when(image.is_some(), |overlay| {
                            overlay.bg(palette.qr_overlay_scrim)
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .child({
                            let weak = cx.weak_entity();
                            ui_button(
                                "qr-overlay-refresh-btn",
                                tr("刷新", "Refresh"),
                                ButtonVariant::Primary,
                                ButtonSize::Lg,
                                palette,
                            )
                            .debug_selector(|| "qr-overlay-refresh-btn".into())
                            .rounded_full()
                            .px_4()
                            .focusable_control(
                                &self.qr_refresh_focus,
                                1,
                                palette.accent,
                                window,
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| this.start_qr_login(cx));
                                },
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.start_qr_login(cx)))
                        }),
                )
            })
            .when(matches!(self.qr_state, QrUiState::Loading), |card| {
                card.child(
                    div()
                        .text_size(px(FONT_CAPTION))
                        .text_color(palette.login_subtle)
                        .child(tr("加载中…", "Loading…")),
                )
            });

        // 预留固定提示行高度，加载、过期和重试时二维码保持原位不跳动。
        let hint = div()
            .w_full()
            .min_h(px(28.0))
            .flex()
            .items_center()
            .justify_center()
            .gap_1()
            .text_size(px(FONT_CAPTION))
            .text_color(palette.text_muted);
        let hint = if let Some((message, color)) = notice {
            hint.text_center()
                .line_height(px(18.0))
                .text_color(color)
                .child(message.to_string())
        } else if image.is_some() {
            let weak = cx.weak_entity();
            hint.child(tr("小米手机扫码", "Scan with your Xiaomi phone"))
                .child(
                    ui_icon_button(
                        "qr-refresh-btn",
                        "icons/refresh.svg",
                        palette.text_muted,
                        palette,
                    )
                    .with_hint(tr("刷新二维码", "Refresh QR code"), palette)
                    .debug_selector(|| "qr-refresh-btn".into())
                    .rounded_full()
                    .focusable_control(
                        &self.qr_refresh_focus,
                        1,
                        palette.accent,
                        window,
                        move |_, cx| {
                            let _ = weak.update(cx, |this, cx| this.start_qr_login(cx));
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.start_qr_login(cx))),
                )
        } else {
            hint
        };

        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .gap_2p5()
            .child(card)
            .child(hint)
    }
}
