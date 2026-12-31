//! 状态栏、文件摘要和底栏共用固定对齐线。传输进度与操作按钮占用同一位置，阶段切换时文件信息不跳动。

use gpui::{div, img, prelude::*, px, svg, Context, Div, FontWeight, IntoElement, Render, Window};

use super::{actions::Action, ConfirmPhase, MiShareConfirmWindow};
use crate::application_api::MiShareTransferView;
use crate::gpui_app::assets::resolve_file_name_icon;
use crate::gpui_app::components::{
    ui_progress_bar, FocusScopeExt, ToolHint, WindowDragExt, FONT_BODY_COMPACT, FONT_BODY_SM,
    FONT_CAPTION, FONT_TITLE,
};
use crate::gpui_app::theme::{current_theme_mode, ThemePalette};
use crate::gpui_app::views::mishare_window::{AcceptOrOpenMiShare, CloseMiShareWindow};
use crate::i18n::tr;

impl Render for MiShareConfirmWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(current_theme_mode(), window.appearance());
        let title = match &self.phase {
            ConfirmPhase::Confirming if self.network_switch => tr("网络切换", "Network Switch"),
            ConfirmPhase::Confirming => tr("接收文件", "Receive File"),
            ConfirmPhase::Receiving { .. } => tr("正在接收", "Receiving"),
            ConfirmPhase::Completed { .. } => tr("接收完成", "Received"),
            ConfirmPhase::Failed {
                saved_path: Some(_),
                ..
            } => tr("打开失败", "Open Failed"),
            ConfirmPhase::Failed { .. } => tr("接收失败", "Receive Failed"),
        };
        let headline = if self.network_switch {
            tr("允许临时切换 Wi-Fi？", "Switch Wi-Fi temporarily?")
        } else {
            &self.file_name
        };
        window.set_window_title(&format!("{title} {headline}"));

        let footer = match self.phase {
            ConfirmPhase::Receiving {
                transferred_bytes,
                pct,
                ..
            } => progress(transferred_bytes, pct, palette),
            _ => self.action_row(palette, window, cx),
        };
        div()
            .id("mishare-confirm-root")
            .role(gpui::Role::Dialog)
            .aria_label(title)
            .focus_scope_with_context(30, "MiShareConfirm", cx)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &CloseMiShareWindow, window, cx| {
                this.activate(Action::Dismiss, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AcceptOrOpenMiShare, window, cx| {
                this.activate(Action::AcceptOrOpen, window, cx);
            }))
            .size_full()
            .bg(palette.bg_canvas)
            .when_some(self.ui_font.clone(), |root, family| root.font_family(family))
            .text_color(palette.text_primary)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(self.title_bar(title, palette, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .pb_4()
                    .flex()
                    .flex_col()
                    .child(self.summary(headline, palette))
                    .child(div().w_full().h(px(36.0)).flex_shrink_0().child(footer)),
            )
    }
}

impl MiShareConfirmWindow {
    fn title_bar(&self, title: &'static str, palette: ThemePalette, _cx: &Context<Self>) -> Div {
        let status = div()
            .debug_selector(|| "mishare-confirm-status".into())
            .flex()
            .items_center()
            .gap_1p5()
            .text_size(px(FONT_BODY_COMPACT))
            .font_weight(FontWeight::SEMIBOLD)
            .when(
                matches!(self.phase, ConfirmPhase::Completed { .. }),
                |row| {
                    row.child(
                        div()
                            .size(px(15.0))
                            .rounded_full()
                            .bg(palette.connected)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .path("icons/check.svg")
                                    .size(px(13.0))
                                    .text_color(palette.bg_canvas),
                            ),
                    )
                },
            )
            .when(matches!(self.phase, ConfirmPhase::Failed { .. }), |row| {
                row.child(
                    svg()
                        .path("icons/info.svg")
                        .size(px(17.0))
                        .text_color(palette.danger),
                )
            })
            .child(title);
        // macOS 原生红绿灯的右缘约为 72px，两侧对称留空，使状态始终相对窗口居中。
        let header = div().relative().w_full().h(px(38.0)).flex_shrink_0().child(
            div()
                .size_full()
                .window_drag_area()
                .flex()
                .items_center()
                .justify_center()
                .px(px(if cfg!(target_os = "macos") {
                    80.0
                } else {
                    40.0
                }))
                .child(status),
        );
        #[cfg(not(target_os = "macos"))]
        let header = header.child({
            use crate::gpui_app::components::{ui_icon_button, IconButtonExt};
            ui_icon_button(
                "mishare-confirm-close",
                "icons/close.svg",
                palette.text_secondary,
                palette,
            )
            .with_hint(tr("关闭", "Close"), palette)
            .absolute()
            .top(px(5.0))
            .right_2()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(
                _cx.listener(|this, _, window, cx| this.activate(Action::Dismiss, window, cx)),
            )
        });
        header
    }

    fn summary(&self, headline: &str, palette: ThemePalette) -> Div {
        let visual = if self.network_switch {
            div()
                .size(px(44.0))
                .rounded_full()
                .bg(palette.accent_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    svg()
                        .path("icons/wifi.svg")
                        .size(px(26.0))
                        .text_color(palette.accent),
                )
                .into_any_element()
        } else {
            img(resolve_file_name_icon(&self.file_name))
                .size_full()
                .object_fit(gpui::ObjectFit::Contain)
                .into_any_element()
        };
        let full_name = headline.to_owned();
        let name = div()
            .id("mishare-confirm-filename")
            .debug_selector(|| "mishare-confirm-filename".into())
            .w_full()
            .flex_shrink_0()
            .text_size(px(FONT_TITLE))
            .line_height(px(22.0))
            .font_weight(FontWeight::SEMIBOLD)
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis_middle()
            .tooltip(move |_, cx| {
                cx.new(|_| ToolHint(full_name.clone().into(), palette))
                    .into()
            })
            .child(headline.to_owned());
        let details = div()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .gap_1()
            .child(name);
        let details = match &self.phase {
            ConfirmPhase::Failed { reason, .. } => details.max_h_full().gap_0p5().py_1().child(
                div()
                    .id("mishare-confirm-error-scroll")
                    .debug_selector(|| "mishare-confirm-failed-reason".into())
                    .w_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .text_size(px(FONT_CAPTION))
                            .line_height(px(16.0))
                            .text_color(palette.danger)
                            .child(reason.clone()),
                    ),
            ),
            ConfirmPhase::Confirming if self.network_switch => details.gap_0p5().child(
                div()
                    .debug_selector(|| "mishare-network-warning".into())
                    .text_size(px(FONT_CAPTION))
                    .line_height(px(16.0))
                    .text_color(palette.text_secondary)
                    .child(tr(
                        "上网可能中断，传输结束后将尝试恢复原网络。",
                        "You may go offline. We’ll try to reconnect afterward.",
                    )),
            ),
            _ => details.child(self.metadata(palette)),
        };
        div()
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .debug_selector(|| "mishare-confirm-icon".into())
                    .size(px(52.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(visual),
            )
            .child(details)
    }

    fn metadata(&self, palette: ThemePalette) -> Div {
        let sender = self.sender_name.trim();
        let size = match self.phase {
            ConfirmPhase::Receiving { total_bytes, .. } if total_bytes != self.file_size.max(1) => {
                MiShareTransferView::format_bytes(total_bytes)
            }
            _ => self.size_label.clone(),
        };
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_size(px(FONT_BODY_SM))
            .line_height(px(18.0))
            .text_color(palette.text_secondary)
            .when(!sender.is_empty(), |row| {
                row.child(
                    div()
                        .debug_selector(|| "mishare-confirm-sender".into())
                        .min_w_0()
                        .truncate()
                        .child(format!("{} {sender}", tr("来自", "From"))),
                )
            })
            .child(
                div()
                    .debug_selector(|| "mishare-confirm-size".into())
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .child(size),
            )
    }
}

fn progress(bytes: u64, pct: u32, palette: ThemePalette) -> Div {
    let received = MiShareTransferView::format_bytes(bytes);
    div()
        .debug_selector(|| "mishare-confirm-progress".into())
        .size_full()
        .flex()
        .flex_col()
        .justify_center()
        .gap_2()
        .child(
            div()
                .w_full()
                .flex()
                .justify_between()
                .text_size(px(FONT_CAPTION))
                .line_height(px(16.0))
                .text_color(palette.text_secondary)
                .child(format!("{} {received}", tr("已接收", "Received")))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary)
                        .child(format!("{pct}%")),
                ),
        )
        .child(ui_progress_bar(pct, palette))
}
