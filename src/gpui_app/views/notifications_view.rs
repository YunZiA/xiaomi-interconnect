//! `通知流转`视图：跨设备实时通知检索、一键提取验证码与历史清理。

use gpui::{
    ClipboardItem, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, StyledImage, div, img, prelude::*, px, svg,
};

use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, card_bg as comp_card_bg, reset_scroll, ui_button,
    ui_empty_state_card, ui_icon_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{ControlTab, InterconnectWorkspace, MainViewMode, scroll_view};

impl InterconnectWorkspace {
    pub(crate) fn render_notifications_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let all_notifications = &self.snapshot.notifications;
        let raw_query = self.notification_search_input.read(cx).text();
        let query = raw_query.trim().to_lowercase();
        let notifications: Vec<_> = all_notifications
            .iter()
            .filter(|n| {
                query.is_empty()
                    || n.app_label.to_lowercase().contains(&query)
                    || n.title.to_lowercase().contains(&query)
                    || n.content.to_lowercase().contains(&query)
                    || n.device_name.to_lowercase().contains(&query)
                    || n.verify_code.to_lowercase().contains(&query)
            })
            .collect();
        let card_bg = comp_card_bg(palette);
        let compact = self.window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };
        let clear_confirming = self.confirm_token.as_deref() == Some("clear_notifications");
        let banner_info: Option<(&'static str, ControlTab)> =
            if !self.snapshot.cross_device_flow_enabled {
                Some((
                    "跨设备流转已关闭，手机通知暂不流转",
                    ControlTab::Interconnect,
                ))
            } else if !self.snapshot.notification_relay_enabled {
                Some((
                    "跨设备通知流转已关闭，不再接收新的手机通知",
                    ControlTab::Interconnect,
                ))
            } else if !self.snapshot.notifications_enabled {
                Some((
                    "桌面通知弹窗已关闭，流转消息仍记录在下方列表中",
                    ControlTab::Notifications,
                ))
            } else {
                None
            };

        div()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // 顶部单行检索与清空工具栏（与剪贴板视图保持一致的视觉节奏）
            .child(
                div()
                    .w_full()
                    .pt_2()
                    .px(outer_px)
                    .pb_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2p5()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(32.0))
                            .px_3()
                            .rounded(px(8.0))
                            .bg(palette.input_bg)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                svg()
                                    .path("icons/search.svg")
                                    .size(px(14.0))
                                    .flex_shrink_0()
                                    .text_color(palette.text_muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_size(px(13.0))
                                    .text_color(palette.text_primary)
                                    .child(self.notification_search_input.clone()),
                            )
                            .when(!query.is_empty(), |el| {
                                el.child(
                                    div()
                                        .id("notif-search-clear-btn")
                                        .w(px(18.0))
                                        .h(px(18.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(palette.surface_subtle))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.notification_search_input
                                                .update(cx, |i, cx| i.clear(cx));
                                            reset_scroll("notifications-view-scroll");
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_muted)
                                        .child("×"),
                                )
                            }),
                    )
                    .when(!all_notifications.is_empty(), |row| {
                        if clear_confirming {
                            row.child(
                                ui_button(
                                    "notif-view-clear-btn",
                                    "确认清空",
                                    ButtonVariant::DangerTint,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if !this.request_confirm("clear_notifications", cx) {
                                        return;
                                    }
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
                        } else {
                            row.child(
                                ui_icon_button(
                                    "notif-view-clear-btn",
                                    "icons/trash.svg",
                                    palette.text_secondary,
                                    palette,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let _ = this.request_confirm("clear_notifications", cx);
                                })),
                            )
                        }
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "notifications-view-scroll",
                        div()
                            .w_full()
                            .px(outer_px)
                            .pb_6()
                            .gap_2p5()
                            .when_some(banner_info, |el, (banner_text, target_tab)| {
                                el.child(
                                    div()
                                        .w_full()
                                        .px_3p5()
                                        .py_2()
                                        .rounded(px(10.0))
                                        .bg(palette.warning_bg)
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(px(12.0))
                                                .text_color(palette.warning)
                                                .child(banner_text),
                                        )
                                        .child(
                                            ui_button(
                                                "notif-open-settings-btn",
                                                "设置",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.control_tab = target_tab;
                                                this.view_mode = MainViewMode::Settings;
                                                window.focus(&this.focus_handle, cx);
                                                cx.notify();
                                            })),
                                        ),
                                )
                            })
                            .when(notifications.is_empty(), |el| {
                                el.child(ui_empty_state_card(
                                    if query.is_empty() {
                                        "暂无通知"
                                    } else {
                                        "未找到匹配通知"
                                    },
                                    if query.is_empty() {
                                        "已连接设备收到短信、验证码或应用消息时自动同步至此"
                                    } else {
                                        ""
                                    },
                                    query.len() > 0,
                                    palette,
                                ))
                            })
                            .children(notifications.into_iter().enumerate().map(|(idx, item)| {
                                let item_id = item.id;
                                let code_to_copy = item.verify_code.clone();
                                let has_code = !code_to_copy.is_empty();
                                let full_copy_text = if item.content.is_empty() {
                                    item.title.clone()
                                } else {
                                    item.content.clone()
                                };
                                let row_copy_text = full_copy_text.clone();
                                let time_part = if item.time_label.is_empty() {
                                    "刚刚".to_string()
                                } else {
                                    item.time_label.clone()
                                };
                                let meta_line = if item.app_label.trim().is_empty() {
                                    format!("{} · {}", item.device_name, time_part)
                                } else {
                                    format!(
                                        "{} · {} · {}",
                                        item.app_label, item.device_name, time_part
                                    )
                                };
                                let avatar_bg: gpui::Hsla = if has_code {
                                    palette.accent_bg
                                } else {
                                    palette.surface_subtle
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
                                    .py_3()
                                    .rounded(px(12.0))
                                    .bg(card_bg)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            row_copy_text.clone(),
                                        ));
                                        let client = this.client.clone();
                                        let text_daemon = row_copy_text.clone();
                                        cx.background_executor()
                                            .spawn(async move {
                                                let _ = client.call(
                                                    "clipboard.write_text",
                                                    serde_json::json!({ "text": text_daemon }),
                                                );
                                            })
                                            .detach();
                                        this.show_toast("已复制通知内容", cx);
                                    }))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3p5()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .items_start()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .mt(px(1.0))
                                                    .w(px(36.0))
                                                    .h(px(36.0))
                                                    .rounded(px(9.0))
                                                    .overflow_hidden()
                                                    .bg(avatar_bg)
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(14.5))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(if has_code {
                                                        palette.accent
                                                    } else {
                                                        palette.text_primary
                                                    })
                                                    .when_some(
                                                        item.app_icon_path.clone(),
                                                        |avatar, path| {
                                                            avatar.child(
                                                                img(path)
                                                                    .w_full()
                                                                    .h_full()
                                                                    .object_fit(
                                                                        gpui::ObjectFit::Contain,
                                                                    ),
                                                            )
                                                        },
                                                    )
                                                    .when(item.app_icon_path.is_none(), |avatar| {
                                                        avatar.child(badge_char)
                                                    }),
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
                                                            .w_full()
                                                            .flex()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .truncate()
                                                                    .text_size(px(13.5))
                                                                    .font_weight(
                                                                        gpui::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(
                                                                        palette.text_primary,
                                                                    )
                                                                    .child(item.title.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .text_size(px(11.5))
                                                                    .text_color(palette.text_muted)
                                                                    .child(meta_line),
                                                            ),
                                                    )
                                                    .when(!item.content.is_empty(), |col| {
                                                        col.child(
                                                            div()
                                                                .w_full()
                                                                .text_ellipsis()
                                                                .line_clamp(2)
                                                                .text_size(px(12.5))
                                                                .text_color(palette.text_secondary)
                                                                .child(item.content.clone()),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .when(has_code, |row| {
                                                let code_val = code_to_copy.clone();
                                                let code_lbl = format!("验证码 {code_val}");
                                                row.child(
                                                    ui_button(
                                                        ("notif-copy-code", idx),
                                                        code_lbl,
                                                        ButtonVariant::AccentTint,
                                                        ButtonSize::Sm,
                                                        palette,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                code_val.clone(),
                                                            ),
                                                        );
                                                        let client = this.client.clone();
                                                        let code_daemon = code_val.clone();
                                                        cx.background_executor()
                                                            .spawn(async move {
                                                                let _ = client.call(
                                                                    "clipboard.write_text",
                                                                    serde_json::json!({
                                                                        "text": code_daemon
                                                                    }),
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
                                                ui_icon_button(
                                                    ("notif-del-row", idx),
                                                    "icons/trash.svg",
                                                    palette.text_muted,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    let client = this.client.clone();
                                                    this.snapshot
                                                        .notifications
                                                        .retain(|n| n.id != item_id);
                                                    cx.notify();
                                                    cx.spawn(async move |this, cx| {
                                                        let snap = cx
                                                            .background_executor()
                                                            .spawn(async move {
                                                                let _ = client
                                                                    .delete_notification(item_id);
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
                    )),
            )
    }
}
