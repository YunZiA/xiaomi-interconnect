//! 剪贴板历史记录的后台操作及乐观更新。

use super::*;

impl ClipboardView {
    pub(crate) fn copy_record(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        let is_plain_text = !item.is_file() && !item.is_image();
        let text_for_wayland = item.content.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.copy_item(&item) })
                .await;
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
        self.update_snapshot(cx, |snapshot| {
            for item in &mut snapshot.history {
                if item.id == id {
                    item.is_favorite = !item.is_favorite;
                }
            }
        });
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (result, snap) = cx
                .background_executor()
                .spawn(async move {
                    (client.toggle_favorite(id), client.fetch_snapshot())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
                if let Err(error) = result { this.show_toast(format!("更新收藏失败：{error}"), cx); }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_record(&mut self, id: i64, cx: &mut Context<Self>) {
        self.update_snapshot(cx, |snapshot| {
            snapshot.history.retain(|item| item.id != id);
        });
        if self.detail_id == Some(id) {
            self.detail_id = None;
            cx.emit(PageEvent::CloseItemDetail);
        }
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (result, snap) = cx
                .background_executor()
                .spawn(async move {
                    (client.delete_record(id), client.fetch_snapshot())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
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
        self.update_snapshot(cx, |snapshot| {
            snapshot.history.retain(|item| item.is_favorite);
        });
        cx.notify();
        let client = self.client.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (result, snap) = cx
                .background_executor()
                .spawn(async move {
                    (client.clear_history(), client.fetch_snapshot())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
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
