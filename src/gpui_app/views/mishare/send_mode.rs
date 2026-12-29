//! 互传页的单次发送选项与待发送文件共用提示区域，选择接收设备前显示切网影响。

use super::{MiShareSendMode, MiShareView, PageLayout, ThemePalette, WifiDirectMode};
use crate::application_api::{Business, DeviceMode, DeviceProfileState};
use crate::gpui_app::assets::resolve_file_name_icon;
use crate::gpui_app::components::{
    ui_button, ui_file_icon_box, ButtonSize, ButtonVariant, FONT_BODY_COMPACT, FONT_CAPTION,
    RADIUS_CARD,
};
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, svg, Context, FontWeight, Role};

/// 单批直连授权只适用于承担发送业务且具备直连能力的主身份。
pub(super) fn offers_direct(profile: DeviceProfileState) -> bool {
    profile.mode != DeviceMode::OtherPc
        && profile.identity_plan.owner(profile.mode, Business::Send) == Some(profile.mode)
}

impl MiShareView {
    pub(super) fn take_send_mode(&mut self) -> MiShareSendMode {
        self.direct_prompt = None;
        std::mem::take(&mut self.send_mode)
    }

    pub(super) fn direct_button(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let selected = self.send_mode != MiShareSendMode::Auto;
        ui_button(
            "mishare-direct",
            tr("大文件直连", "Direct Transfer"),
            if selected { ButtonVariant::Primary } else { ButtonVariant::Subtle },
            ButtonSize::Md,
            palette,
        )
        .role(Role::Button)
        .aria_label(if selected {
            tr("取消本次直连", "Cancel direct transfer")
        } else {
            tr(
                "大文件直连，可能暂时断开 Wi-Fi",
                "Transfer large files directly. Wi-Fi may disconnect temporarily.",
            )
        })
        .debug_selector(|| "mishare-direct".into())
        .rounded_full()
        .on_click(cx.listener(|this, _, _, cx| {
            if this.send_mode != MiShareSendMode::Auto {
                this.take_send_mode();
            } else {
                let snapshot = this.snapshot(cx);
                if !offers_direct(snapshot.device_profile) {
                    return;
                }
                if !snapshot.cross_device_flow_enabled {
                    this.show_toast(
                        tr(
                            "请先在设备互联设置中开启跨设备流转",
                            "Enable Cross-Device Flow in Interconnect settings first",
                        ),
                        cx,
                    );
                    return;
                }
                if snapshot.device_profile.wifi_direct_mode == WifiDirectMode::LanOnly {
                    this.show_toast(
                        tr(
                            "当前仅使用局域网，请在网络与直连设置中选择智能连接",
                            "LAN Only is on. Select Smart Connect in Network & Direct settings.",
                        ),
                        cx,
                    );
                    return;
                }
                this.send_mode = MiShareSendMode::P2pOnly {
                    device_mode: snapshot.device_profile.mode,
                    account_generation: this.client.account().generation(),
                };
                this.list.top();
            }
            cx.notify();
        }))
    }

    pub(super) fn render_pending_send_banner(
        &self,
        layout: PageLayout,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let direct = self.send_mode != MiShareSendMode::Auto;
        let count = self.pending_send_files.len();
        let (title, icon) = if let Some(first) = self.pending_send_files.first() {
            let name = first.file_name().unwrap_or(first.as_os_str()).to_string_lossy();
            let title = match (current_locale(), count) {
                (Locale::ZhCn, 1) => format!("待发送：{name}"),
                (Locale::ZhCn, _) => format!("待发送 {count} 个文件：{name} 等"),
                (Locale::EnUs, 1) => format!("Ready to send: {name}"),
                (Locale::EnUs, _) => format!("Ready to send {count} files: {name}, etc."),
            };
            (title, ui_file_icon_box(resolve_file_name_icon(&name)).into_any_element())
        } else if direct {
            let icon = svg().path("icons/file_send.svg").size(px(22.0)).text_color(palette.warning);
            let title = tr(
                "点击设备选择文件，或将文件拖到设备上",
                "Click a device to choose files or drop files onto it",
            );
            (title.into(), icon.into_any_element())
        } else {
            return None;
        };
        let tint = if direct { palette.warning } else { palette.accent };
        let hint_color = if direct {
            palette.warning_fg
        } else {
            palette.accent
        };
        let hint = if direct {
            tr(
                "仅本次使用 P2P，可能断开当前 Wi-Fi，结束后尝试恢复",
                "P2P may disconnect Wi-Fi for this transfer. We'll try to reconnect afterwards.",
            )
        } else {
            tr("点击下方设备卡片立即发送", "Click a device card below to send now")
        };
        Some(
            div().w_full().px(layout.inset).pb_2p5().child(
                div()
                    .debug_selector(|| "mishare-pending-send-banner".into())
                    .w_full()
                    .min_h(px(52.0))
                    .py_2()
                    .px_3()
                    .rounded(px(RADIUS_CARD))
                    .bg(if direct { palette.warning_bg } else { palette.accent_bg })
                    .border_1()
                    .border_color(tint.opacity(0.28))
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(icon)
                    .child(
                        div().flex_1().min_w_0().flex().flex_col().gap_0p5()
                            .child(
                                div().w_full().truncate().text_size(px(FONT_BODY_COMPACT))
                                    .font_weight(FontWeight::SEMIBOLD).text_color(palette.text_primary)
                                    .child(title),
                            )
                            .child(
                                // 直连断网风险提示允许自然折行，完整展示风险内容并使用高对比度前景色。
                                div()
                                    .w_full()
                                    .when(!direct, |row| row.truncate())
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(hint_color)
                                    .when(direct, |row| {
                                        row.debug_selector(|| "mishare-direct-warning".into())
                                    })
                                    .child(hint),
                            ),
                    )
                    .child(
                        ui_button("mishare-pending-send-cancel", tr("取消", "Cancel"), ButtonVariant::Subtle, ButtonSize::Sm, palette)
                            .debug_selector(|| "mishare-pending-send-cancel".into())
                            .rounded_full()
                            .on_click(cx.listener(|this, _, _, cx| this.clear_pending_send_files(cx))),
                    ),
            ),
        )
    }
}
