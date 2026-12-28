//! 日期分组与单条通知的绘制。单击卡片展开完整正文，复制、验证码与删除操作独立拦截点击。

use super::{presentation::NotificationRow, NotificationsView};
use crate::application_api::events::Domain;
use crate::gpui_app::components::{
    record_delete_button, record_meta, record_row, record_text, record_title, ui_button,
    ui_icon_button, ButtonSize, ButtonVariant, IconButtonExt, FONT_BODY_COMPACT, FONT_CAPTION,
    FONT_CAPTION_COMPACT, FONT_TITLE, RADIUS_CARD_SM, RADIUS_CONTROL, RECORD_GAP_PX,
    RECORD_ICON_PX, RECORD_SIDE_PADDING_PX,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{
    div, img, prelude::*, px, Context, Div, FontWeight, MouseButton, Role, Stateful, StyledImage,
    Window,
};

fn app_icon(row: &NotificationRow, palette: ThemePalette) -> Div {
    let icon = div()
        .size(px(RECORD_ICON_PX))
        .flex_shrink_0()
        .rounded(px(RADIUS_CARD_SM));
    if let Some(path) = &row.item.app_icon_path {
        // GPUI 的父容器只按矩形裁剪，图标自身也需要圆角。描边让白底图标与列表分开。
        return icon
            .relative()
            .child(
                img(path.clone())
                    .size_full()
                    .rounded(px(RADIUS_CARD_SM))
                    .object_fit(gpui::ObjectFit::Contain),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(RADIUS_CARD_SM))
                    .border_1()
                    .border_color(palette.surface_hover),
            );
    }
    let has_code = !row.item.verify_code.is_empty();
    icon.flex()
        .items_center()
        .justify_center()
        .bg(if has_code {
            palette.accent_bg
        } else {
            palette.surface_hover
        })
        .text_size(px(FONT_TITLE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if has_code {
            palette.accent
        } else {
            palette.text_secondary
        })
        .child(row.badge_char.to_string())
}

fn title(idx: usize, row: &NotificationRow, palette: ThemePalette) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap_1p5()
        .child(
            record_title(palette)
                .debug_selector(|| format!("notif-title-{idx}"))
                .child(row.title.to_string()),
        )
        .when_some(row.message_count.as_ref(), |el, count| {
            el.child(
                div()
                    .debug_selector(|| format!("notif-count-{idx}"))
                    .flex_shrink_0()
                    .min_w(px(18.0))
                    .px_1p5()
                    .rounded_full()
                    .bg(palette.subtle_btn_hover)
                    .text_color(palette.text_secondary)
                    .text_size(px(FONT_CAPTION_COMPACT))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_center()
                    .child(count.clone()),
            )
        })
        .when_some(row.app_tag, |el, app| {
            el.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(96.0))
                    .truncate()
                    .text_color(palette.text_muted)
                    .text_size(px(FONT_CAPTION))
                    .line_height(px(18.0))
                    .child(app.to_string()),
            )
        })
}

/// 长列表滚过日期标题之后，仍可悬停查看该条通知的本地日期。
struct DateHint(chrono::NaiveDate, ThemePalette);

impl Render for DateHint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(px(RADIUS_CONTROL))
            .bg(self.1.toast_bg)
            .text_color(gpui::white())
            .text_size(px(FONT_CAPTION))
            .child(match current_locale() {
                Locale::ZhCn => self.0.format("%Y年%-m月%-d日").to_string(),
                Locale::EnUs => self.0.format("%b %-d, %Y").to_string(),
            })
    }
}

fn timestamp(idx: usize, row: &NotificationRow, palette: ThemePalette) -> Div {
    record_meta(palette)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_1p5()
        .when_some(row.device_label, |el, device| {
            el.child(div().max_w(px(112.0)).truncate().child(device.to_string()))
                .child("·")
        })
        .child(
            div()
                .id(("notif-time", idx))
                .debug_selector(|| format!("notif-time-{idx}"))
                .when_some(row.day, |time, day| {
                    time.tooltip(move |_, cx| cx.new(|_| DateHint(day, palette)).into())
                })
                .whitespace_nowrap()
                .child(row.time_label.clone()),
        )
}

impl NotificationsView {
    pub(super) fn render_notification_row(
        &self,
        idx: usize,
        row: NotificationRow,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        #[cfg(test)]
        self.cards_built.set(self.cards_built.get() + 1);
        let item = row.item;
        let item_id = item.id;
        let expanded = self.expanded_ids.contains(&item_id);
        let can_expand = !item.content.is_empty() || row.title.chars().count() > 18;
        let show_expanded_title = expanded && item.content.is_empty() && !row.title.is_empty();
        let single_line =
            item.content.is_empty() && item.verify_code.is_empty() && !show_expanded_title;
        let text = row.copy_text().to_string();
        let summary = record_text()
            .child(
                div()
                    .w_full()
                    .h(px(20.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(title(idx, &row, palette))
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(self.copy_button(idx, text, palette, cx))
                            .child(self.delete_button(idx, item_id, palette, cx)),
                    )
                    .child(timestamp(idx, &row, palette)),
            )
            .when(!item.content.is_empty(), |col| {
                col.child(
                    div()
                        .debug_selector(|| format!("notif-preview-{idx}"))
                        .w_full()
                        .when(!expanded, |el| el.text_ellipsis().line_clamp(2))
                        .text_size(px(FONT_BODY_COMPACT))
                        .line_height(px(20.0))
                        .text_color(palette.text_secondary)
                        .child(item.content.clone()),
                )
            })
            .when(show_expanded_title, |col| {
                col.child(
                    div()
                        .debug_selector(|| format!("notif-preview-{idx}"))
                        .w_full()
                        .text_size(px(FONT_BODY_COMPACT))
                        .line_height(px(20.0))
                        .text_color(palette.text_secondary)
                        .child(item.title.clone()),
                )
            })
            .when(!item.verify_code.is_empty(), |col| {
                let code = item.verify_code.clone();
                col.child(
                    div().pt_1().flex().child(
                        ui_button(
                            ("notif-copy-code", idx),
                            match current_locale() {
                                Locale::ZhCn => format!("复制验证码  {code}"),
                                Locale::EnUs => format!("Copy Code  {code}"),
                            },
                            ButtonVariant::AccentTint,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| format!("notif-copy-code-{idx}"))
                        .role(Role::Button)
                        .rounded_full()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.copy_notification(
                                &code,
                                match current_locale() {
                                    Locale::ZhCn => format!("已复制验证码 {code}"),
                                    Locale::EnUs => format!("Copied code {code}"),
                                },
                                cx,
                            );
                        })),
                    ),
                )
            });

        let card = record_row(("notif-history-row", idx), palette)
            .debug_selector(|| format!("notif-card-{idx}"))
            .py_2p5()
            .when(can_expand, |el| {
                el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_expanded(item_id, cx);
                }))
            })
            .when(!single_line, |el| el.items_start())
            .child(
                app_icon(&row, palette)
                    .debug_selector(|| format!("notif-icon-{idx}"))
                    .when(!single_line, |icon| icon.mt(px(3.0))),
            )
            .child(summary);

        div()
            .w_full()
            .flex()
            .flex_col()
            .when_some(row.day_heading, |group, heading| {
                group.child(
                    div()
                        .debug_selector(|| format!("notif-day-{idx}"))
                        .ml(px(RECORD_SIDE_PADDING_PX))
                        .pb_2()
                        .text_size(px(FONT_BODY_COMPACT))
                        .line_height(px(18.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_secondary)
                        .child(heading),
                )
            })
            .child(card)
            .pb(px(if row.last_in_day {
                2.0 * RECORD_GAP_PX
            } else {
                RECORD_GAP_PX
            }))
    }

    fn toggle_expanded(&mut self, id: i64, cx: &mut Context<Self>) {
        if !self.expanded_ids.remove(&id) {
            self.expanded_ids.insert(id);
        }
        self.list_dirty = true;
        cx.notify();
    }

    fn copy_button(
        &self,
        idx: usize,
        text: String,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        ui_icon_button(
            ("notif-copy", idx),
            "icons/copy.svg",
            palette.text_secondary,
            palette,
        )
        .with_hint(tr("复制通知内容", "Copy notification"), palette)
        .debug_selector(|| format!("notif-copy-{idx}"))
        .size(px(24.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.copy_notification(&text, tr("已复制通知内容", "Notification copied"), cx);
        }))
    }

    fn delete_button(
        &self,
        idx: usize,
        id: i64,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        record_delete_button(
            ("notif-del-row", idx),
            tr("删除这条通知", "Delete notification"),
            palette,
        )
        .with_hint(tr("删除这条通知", "Delete notification"), palette)
        .debug_selector(|| format!("notif-delete-{idx}"))
        .size(px(24.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.delete_notification(id, cx);
        }))
    }

    fn copy_notification(&self, text: &str, toast: impl Into<String>, cx: &mut Context<Self>) {
        self.services.copy_text_with_toast(text, toast, cx);
        let client = self.client.clone();
        let text = text.to_string();
        cx.background_executor()
            .spawn(async move {
                let _ = client.clipboard().write_text(text).await;
            })
            .detach();
    }

    fn delete_notification(&mut self, id: i64, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.expanded_ids.remove(&id);
        self.list_dirty = true;
        self.update_snapshot(Domain::Notification, cx, |snapshot| {
            snapshot.notifications.retain(|n| n.id != id);
            snapshot.notification_sources.retain(|n| n.id != id);
        });
        cx.notify();
        let command = self.begin_snapshot_command(Domain::Notification, cx);
        cx.spawn(async move |this, cx| {
            let result = client.notification().delete(vec![id]).await;
            drop(command);
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = result {
                    this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("删除通知失败：{err}"),
                            Locale::EnUs => format!("Failed to delete notification: {err}"),
                        },
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }
}
