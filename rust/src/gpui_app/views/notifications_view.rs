use gpui::{
    ClipboardItem, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px, rgb, rgba,
};

use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, PillTone, card_bg as comp_card_bg, ui_button, ui_channel_badge,
    ui_empty_state_card, ui_section_title, ui_status_pill,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, scroll_view};

impl InterconnectWorkspace {
    /// `通知流转` (Notification Relay History) View:
    /// Displays cross-device phone notifications forwarded via `notifi_trans`,
    /// with one-click verification code copy, content copy, test notification trigger, and clear actions.
    pub(crate) fn render_notifications_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let notifications = &self.snapshot.notifications;
        let card_bg = comp_card_bg(palette);

        scroll_view(
            "notifications-view-scroll",
            div()
                .w_full()
                .px_12()
                .pt_5()
                .pb_8()
                .gap_4()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(ui_section_title(
                            format!("来自手机的通知 ({})", notifications.len()),
                            palette,
                        ))
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_muted)
                                        .child(if self.snapshot.connected_device_count > 0 {
                                            "已连接手机 · 实时接收跨端流转通知"
                                        } else {
                                            "等待手机连接后自动接收跨端通知"
                                        }),
                                )
                                .when(!notifications.is_empty(), |row| {
                                    row.child(
                                        ui_button(
                                            "notif-view-clear-btn",
                                            "清空历史",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let client = this.client.clone();
                                            this.snapshot.notifications.clear();
                                            cx.notify();
                                            cx.spawn(async move |this, cx| {
                                                let snap = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        let _ = client.clear_notifications();
                                                        client.fetch_snapshot()
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |this, cx| {
                                                    this.snapshot = snap;
                                                    this.show_toast("已清空通知历史", cx);
                                                    cx.notify();
                                                });
                                            })
                                            .detach();
                                        })),
                                    )
                                }),
                        ),
                )
                .when(notifications.is_empty(), |el| {
                    el.child(ui_empty_state_card(
                        "暂未收到来自手机的通知",
                        "手机连接后，收到的短信、验证码及应用通知将自动流转至本机弹窗并在此记录",
                        true,
                        palette,
                    ))
                })
                .children(notifications.iter().enumerate().map(|(idx, item)| {
                    let item_id = item.id;
                    let code_to_copy = item.verify_code.clone();
                    let has_code = !code_to_copy.is_empty();
                    let full_copy_text = if item.content.is_empty() {
                        item.title.clone()
                    } else {
                        item.content.clone()
                    };
                    let time_part = if item.time_label.is_empty() {
                        "刚刚".to_string()
                    } else {
                        item.time_label.clone()
                    };
                    let avatar_bg: gpui::Hsla = if has_code {
                        if palette.is_dark {
                            rgba(0x3478F630).into()
                        } else {
                            rgb(0xEBF2FF).into()
                        }
                    } else if palette.is_dark {
                        rgba(0xFFFFFF12).into()
                    } else {
                        rgba(0x00000008).into()
                    };
                    let badge_char: String = item
                        .app_label
                        .chars()
                        .next()
                        .unwrap_or('通')
                        .to_string();

                    div()
                        .id(("notif-history-row", idx))
                        .w_full()
                        .px_4()
                        .py_3p5()
                        .rounded(px(12.0))
                        .bg(card_bg)
                        .border_1()
                        .border_color(palette.border.opacity(0.32))
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .items_start()
                                .gap_3p5()
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .w(px(38.0))
                                        .h(px(38.0))
                                        .rounded(px(10.0))
                                        .bg(avatar_bg)
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(15.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(if has_code {
                                            palette.accent
                                        } else {
                                            palette.text_primary
                                        })
                                        .child(badge_char),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .w_full()
                                                .overflow_hidden()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(14.0))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(palette.text_primary)
                                                        .child(item.title.clone()),
                                                )
                                                .child(ui_channel_badge(
                                                    item.app_label.clone(),
                                                    palette,
                                                ))
                                                .when(has_code, |row| {
                                                    row.child(ui_status_pill(
                                                        format!("验证码 {}", item.verify_code),
                                                        PillTone::Accent,
                                                        palette,
                                                    ))
                                                }),
                                        )
                                        .when(!item.content.is_empty(), |col| {
                                            col.child(
                                                div()
                                                    .w_full()
                                                    .text_size(px(13.0))
                                                    .text_color(palette.text_secondary)
                                                    .child(item.content.clone()),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(palette.text_muted)
                                                .child(format!(
                                                    "来自 {} · {}",
                                                    item.device_name, time_part
                                                )),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(has_code, |row| {
                                    let code_val = code_to_copy.clone();
                                    row.child(
                                        ui_button(
                                            ("notif-copy-code", idx),
                                            "复制验证码",
                                            ButtonVariant::AccentTint,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                code_val.clone(),
                                            ));
                                            let client = this.client.clone();
                                            let code_daemon = code_val.clone();
                                            cx.background_executor()
                                                .spawn(async move {
                                                    let _ = client.call(
                                                        "clipboard.write_text",
                                                        serde_json::json!({ "text": code_daemon }),
                                                    );
                                                })
                                                .detach();
                                            this.show_toast(
                                                format!("已复制验证码 {code_val}"),
                                                cx,
                                            );
                                        })),
                                    )
                                })
                                .child(
                                    ui_button(
                                        ("notif-copy-text", idx),
                                        "复制内容",
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            full_copy_text.clone(),
                                        ));
                                        let client = this.client.clone();
                                        let text_daemon = full_copy_text.clone();
                                        cx.background_executor()
                                            .spawn(async move {
                                                let _ = client.call(
                                                    "clipboard.write_text",
                                                    serde_json::json!({ "text": text_daemon }),
                                                );
                                            })
                                            .detach();
                                        this.show_toast("已复制通知内容", cx);
                                    })),
                                )
                                .child(
                                    ui_button(
                                        ("notif-del-row", idx),
                                        "删除",
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let client = this.client.clone();
                                        this.snapshot
                                            .notifications
                                            .retain(|n| n.id != item_id);
                                        cx.notify();
                                        cx.spawn(async move |this, cx| {
                                            let snap = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    let _ = client.delete_notification(item_id);
                                                    client.fetch_snapshot()
                                                })
                                                .await;
                                            let _ = this.update(cx, |this, cx| {
                                                this.snapshot = snap;
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    })),
                                ),
                        )
                })),
        )
    }
}
