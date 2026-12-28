//! 剪贴板历史记录的后台操作及乐观更新。

use super::*;
use crate::i18n::{current_locale, tr, Locale};

impl ClipboardView {
    pub(crate) fn copy_record(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        let is_plain_text = !item.is_file() && !item.is_image();
        let text_for_wayland = item.content.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.clipboard().copy_item(item).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        if is_plain_text {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                text_for_wayland.clone(),
                            ));
                        }
                        this.show_toast(tr("已复制到本机剪贴板", "Copied to clipboard"), cx);
                    }
                    Err(e) => this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("复制失败：{e}"),
                            Locale::EnUs => format!("Copy failed: {e}"),
                        },
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_favorite(&mut self, id: i64, cx: &mut Context<Self>) {
        self.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            let mut became_favorite = None;
            for item in snapshot.history.iter_mut() {
                if item.id == id {
                    item.is_favorite = !item.is_favorite;
                    became_favorite = Some(item.is_favorite);
                }
            }
            if snapshot.history_more {
                if let Some(is_fav) = became_favorite {
                    if is_fav {
                        snapshot.history_clearable_count =
                            snapshot.history_clearable_count.saturating_sub(1);
                        snapshot.history_has_favorites = true;
                    } else {
                        snapshot.history_clearable_count =
                            snapshot.history_clearable_count.saturating_add(1);
                    }
                }
            } else {
                snapshot.history_clearable_count =
                    snapshot.history.iter().filter(|i| !i.is_favorite).count();
                snapshot.history_has_favorites = snapshot.history.iter().any(|i| i.is_favorite);
            }
        });
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(Domain::Clipboard, cx);
        cx.spawn(async move |this, cx| {
            let result = client.clipboard().toggle_favorite(id).await;
            drop(command);
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("更新收藏失败：{error}"),
                            Locale::EnUs => format!("Failed to update favorite: {error}"),
                        },
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_record(&mut self, id: i64, cx: &mut Context<Self>) {
        self.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            let removed_was_favorite = snapshot
                .history
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.is_favorite);
            snapshot.history.retain(|item| item.id != id);
            if snapshot.history_more {
                if removed_was_favorite == Some(false) {
                    snapshot.history_clearable_count =
                        snapshot.history_clearable_count.saturating_sub(1);
                }
            } else {
                snapshot.history_clearable_count =
                    snapshot.history.iter().filter(|i| !i.is_favorite).count();
                snapshot.history_has_favorites = snapshot.history.iter().any(|i| i.is_favorite);
            }
        });
        if self.detail_id == Some(id) {
            self.detail_id = None;
            cx.emit(PageEvent::CloseItemDetail);
        }
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(Domain::Clipboard, cx);
        cx.spawn(async move |this, cx| {
            let result = client.clipboard().delete_record(id).await;
            drop(command);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.show_toast(tr("已删除记录", "Item deleted"), cx),
                    Err(error) => this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("删除记录失败：{error}"),
                            Locale::EnUs => format!("Failed to delete item: {error}"),
                        },
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            snapshot.history.retain(|item| item.is_favorite);
            snapshot.history_clearable_count = 0;
            if !snapshot.history_more {
                snapshot.history_has_favorites = snapshot.history.iter().any(|i| i.is_favorite);
            }
        });
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(Domain::Clipboard, cx);
        cx.spawn(async move |this, cx| {
            let result = client.clipboard().clear_history().await;
            drop(command);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.show_toast(
                        tr("已清空非收藏剪贴板历史", "Cleared non-favorited clipboard history"),
                        cx,
                    ),
                    Err(error) => this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("清空剪贴板历史失败：{error}"),
                            Locale::EnUs => {
                                format!("Failed to clear clipboard history: {error}")
                            }
                        },
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
