//! 组网码以独立居中弹窗展示。隐藏或刷新时递增代次，迟到的 IPC 应答不能重新打开二维码。

use super::{ControlCenterModal, WorkspacePage};
use crate::application_api::DeviceMode;
use crate::gpui_app::components::{
    tokens::{FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, RADIUS_CARD_SM, RADIUS_DIALOG},
    ui_button, ui_icon_button, ui_modal_dialog, ui_popover_backdrop, ui_popover_surface,
    ButtonSize, ButtonVariant, FocusScopeExt, IconButtonExt,
};
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    div, img, prelude::*, px, Context, Div, FocusHandle, FontWeight, Image, ImageFormat, ObjectFit,
    Stateful, Window,
};
use std::{sync::Arc, time::Duration};

pub(super) struct JoinPanel {
    pub(super) open: bool,
    revision: u64,
    loading: bool,
    image: Option<Arc<Image>>,
    error: Option<String>,
    pub(super) focus_handle: FocusHandle,
}

impl JoinPanel {
    pub(super) fn new(cx: &mut Context<ControlCenterModal>) -> Self {
        Self {
            open: false,
            revision: 0,
            loading: false,
            image: None,
            error: None,
            focus_handle: cx.focus_handle(),
        }
    }
    pub(super) fn hide(&mut self) {
        self.open = false;
        self.revision = self.revision.wrapping_add(1);
        self.loading = false;
        self.image = None;
        self.error = None;
    }

    #[cfg(all(test, debug_assertions))]
    pub(super) fn seed_image_for_test(&mut self, image: Arc<Image>) {
        self.open = true;
        self.loading = false;
        self.error = None;
        self.image = Some(image);
    }
}

impl ControlCenterModal {
    pub(super) fn can_show_join_code(&self, cx: &Context<Self>) -> bool {
        let snapshot = self.snapshot(cx);
        snapshot.logged_in
            && snapshot.cross_device_flow_enabled
            && snapshot.device_profile.mode == DeviceMode::MacBook
            && snapshot.device_profile.identity_ready
    }

    pub(crate) fn open_join_code_modal(&mut self, cx: &mut Context<Self>) {
        if !self.can_show_join_code(cx) || self.setting_in_progress {
            return;
        }
        self.wifi_self_test.open = false;
        self.disable_history_confirm_open = false;
        self.close_popovers(cx);
        self.clear_confirmation(cx);
        self.present_join_code(cx);
    }

    pub(super) fn close_join_code_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.join_code.hide();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn present_join_code(&mut self, cx: &mut Context<Self>) {
        if !self.can_show_join_code(cx) || self.setting_in_progress {
            return;
        }
        self.join_code.hide();
        self.join_code.open = true;
        self.join_code.loading = true;
        let revision = self.join_code.revision;
        let client = self.client.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = client.settings().device_join_code().await;
            let Ok(Some(scope)) = this.update(cx, |view, cx| {
                if view.join_code.revision != revision || !view.can_show_join_code(cx) {
                    return None;
                }
                view.join_code.loading = false;
                cx.notify();
                match result {
                    Ok(code) => {
                        view.join_code.error = None;
                        view.join_code.image =
                            Some(Arc::new(Image::from_bytes(ImageFormat::Png, code.png)));
                        Some(code.scope)
                    }
                    Err(error) => {
                        view.join_code.error = Some(error.to_string());
                        None
                    }
                }
            }) else {
                return;
            };
            // 展示期限仅限制界面可见时间，不能让已拍下的发现地址失效。
            let expiry = this.clone();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(60))
                    .await;
                let _ = expiry.update(cx, |view, cx| {
                    if view.join_code.revision == revision {
                        view.join_code.hide();
                        cx.notify();
                    }
                });
            })
            .detach();
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if !this
                    .read_with(cx, |view, _| view.join_code.revision == revision)
                    .unwrap_or(false)
                {
                    break;
                }
                if !client
                    .settings()
                    .is_join_code_current(scope)
                    .await
                    .unwrap_or(false)
                {
                    let _ = this.update(cx, |view, cx| {
                        if view.join_code.revision == revision {
                            view.join_code.hide();
                            view.show_toast(
                                crate::i18n::tr(
                                    "组网信息已变化，请重新生成二维码",
                                    "Network info changed; please generate a new QR code",
                                ),
                                cx,
                            );
                            cx.notify();
                        }
                    });
                    break;
                }
            }
        })
        .detach();
    }

    /// 设置卡片内的固定单行入口，避免二维码内联展开推挤下方网络设置。
    pub(super) fn join_code_row(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        div()
            .w_full()
            .py_2()
            .border_b_1()
            .border_color(palette.surface_hover)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .text_color(palette.text_primary)
                            .text_size(px(FONT_BODY_LG))
                            .child(crate::i18n::tr("扫码添加设备", "Add Device via QR Code")),
                    )
                    .child(
                        div()
                            .text_color(palette.text_secondary)
                            .text_size(px(FONT_CAPTION))
                            .child(crate::i18n::tr(
                                "请用同一账号、同一局域网的 HyperOS 3 或更新机型扫码",
                                "Scan with a HyperOS 3+ device on the same account and LAN",
                            )),
                    ),
            )
            .child(
                ui_button(
                    "join-toggle",
                    crate::i18n::tr("显示二维码", "Show QR Code"),
                    ButtonVariant::Subtle,
                    ButtonSize::Sm,
                    palette,
                )
                .debug_selector(|| "settings-join-toggle".into())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_join_code_modal(cx);
                    window.focus(&view.join_code.focus_handle, cx);
                })),
            )
    }

    /// 浮于设置弹窗之上的独立居中扫码二维码弹窗。
    pub(super) fn render_join_code_modal(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let loading = self.join_code.loading;
        let qr_box = if let Some(image) = self.join_code.image.clone() {
            div()
                .size(px(224.0))
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.qr_surface)
                .relative()
                .overflow_hidden()
                .debug_selector(|| "settings-join-image".into())
                .child(
                    div()
                        .absolute()
                        .inset(px(-1.0))
                        .child(img(image).size_full().object_fit(ObjectFit::Contain)),
                )
        } else if let Some(error) = self.join_code.error.clone() {
            div()
                .size(px(224.0))
                .px_4()
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.surface_subtle)
                .flex()
                .items_center()
                .justify_center()
                .text_center()
                .text_size(px(FONT_BODY_SM))
                .text_color(palette.danger)
                .child(error)
        } else {
            div()
                .size(px(224.0))
                .px_4()
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.surface_subtle)
                .flex()
                .items_center()
                .justify_center()
                .text_center()
                .text_size(px(FONT_BODY_SM))
                .text_color(palette.text_secondary)
                .child(crate::i18n::tr("正在生成二维码…", "Generating QR code…"))
        };

        let header = div()
            .w_full()
            .flex_shrink_0()
            .pl_5()
            .pr_4()
            .pt_4()
            .pb_2()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_size(px(17.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(crate::i18n::tr("扫码添加设备", "Add Device via QR Code")),
            )
            .child(
                ui_icon_button(
                    "settings-join-close",
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .with_hint(
                    crate::i18n::tr("关闭二维码弹窗", "Close QR code dialog"),
                    palette,
                )
                .debug_selector(|| "settings-join-close".into())
                .rounded_full()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_join_code_modal(window, cx);
                })),
            );

        let body = div()
            .w_full()
            .px_5()
            .py_2()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .child(
                div()
                    .w_full()
                    .text_center()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(crate::i18n::tr(
                        "请用同一账号、同一局域网的 HyperOS 3 或更新机型扫码",
                        "Scan with a HyperOS 3+ device on the same account and LAN",
                    )),
            )
            .child(qr_box)
            .child(
                div()
                    .debug_selector(|| "settings-join-security-hint".into())
                    .w_full()
                    .text_center()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(crate::i18n::tr(
                        "使用系统相机扫码，按手机提示确认。含本机网络地址，60 秒后隐藏。",
                        "Scan with your phone camera and confirm. Contains local IP and hides after 60s.",
                    )),
            );

        let footer = div()
            .w_full()
            .flex_shrink_0()
            .px_5()
            .pt_2()
            .pb_4()
            .flex()
            .items_center()
            .justify_end()
            .child(
                ui_button(
                    "join-refresh",
                    if loading {
                        crate::i18n::tr("正在生成…", "Generating…")
                    } else {
                        crate::i18n::tr("刷新二维码", "Refresh QR Code")
                    },
                    ButtonVariant::Subtle,
                    ButtonSize::Lg,
                    palette,
                )
                .debug_selector(|| "settings-join-refresh".into())
                .when(loading, |btn| btn.opacity(0.55))
                .when(!loading, |btn| {
                    btn.on_click(cx.listener(|view, _, _, cx| {
                        view.present_join_code(cx);
                    }))
                }),
            );

        let dialog = ui_popover_surface("settings-join-dialog", palette)
            .debug_selector(|| "settings-join-dialog".into())
            .w(px(360.0))
            .max_w_full()
            .rounded(px(RADIUS_DIALOG))
            .border_1()
            .border_color(palette.border)
            .child(header)
            .child(body)
            .child(footer);

        let weak = cx.weak_entity();
        ui_popover_backdrop("settings-join-backdrop", move |window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.close_join_code_modal(window, cx);
            });
        })
        .debug_selector(|| "settings-join-backdrop".into())
        .focus_trap_scope(25, &self.join_code.focus_handle, cx)
        .bg(palette.scrim_light)
        .px_4()
        .py_6()
        .flex()
        .items_center()
        .justify_center()
        .child(ui_modal_dialog(
            "settings-join-modal-a11y",
            crate::i18n::tr("扫码添加设备", "Add Device via QR Code"),
            dialog,
        ))
    }
}
