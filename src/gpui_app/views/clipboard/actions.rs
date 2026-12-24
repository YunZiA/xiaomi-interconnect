//! 剪贴板历史记录的后台操作及乐观更新。

use super::*;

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
                        this.show_toast("已复制到本机剪贴板", cx);
                    }
                    Err(e) => this.show_toast(format!("复制失败：{e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_favorite(&mut self, id: i64, cx: &mut Context<Self>) {
        self.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            for item in snapshot.history.iter_mut() {
                if item.id == id {
                    item.is_favorite = !item.is_favorite;
                }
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
                    this.show_toast(format!("更新收藏失败：{error}"), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_record(&mut self, id: i64, cx: &mut Context<Self>) {
        self.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            snapshot.history.retain(|item| item.id != id);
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
                    Ok(()) => this.show_toast("已删除记录", cx),
                    Err(error) => this.show_toast(format!("删除记录失败：{error}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            snapshot.history.retain(|item| item.is_favorite);
        });
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(Domain::Clipboard, cx);
        cx.spawn(async move |this, cx| {
            let result = client.clipboard().clear_history().await;
            drop(command);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.show_toast("已清空非收藏剪贴板历史", cx),
                    Err(error) => this.show_toast(format!("清空剪贴板历史失败：{error}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
