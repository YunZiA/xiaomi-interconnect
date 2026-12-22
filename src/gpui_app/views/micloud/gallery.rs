//! 小米云相册视图（时间线网格墙、相册管理、最近删除、传输列表与全屏灯箱预览）。

use crate::gpui_app::components::tokens::RADIUS_DIALOG;
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, StatefulInteractiveElement, Styled, Window, deferred, div, prelude::*, px,
};

use super::render_cloud_error_banner;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, WIN_CONTROLS_SAFE_RIGHT_PX,
    WindowDragExt, render_popover_menu_row, reset_scroll, ui_button, ui_icon_button,
    ui_popover_backdrop, ui_popover_surface, ui_scope_button,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::views::page::{WorkspacePage, impl_page_services};

mod actions;
mod grid;
mod index;
mod lightbox;
#[cfg(test)]
mod tests;
mod transfers;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CloudGalleryTab {
    #[default]
    Photos,
    Albums,
    Videos,
    Trash,
    Transfers,
}

pub(crate) struct CloudGalleryView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    focus_handle: FocusHandle,
    selected_album_id: Option<String>,
    album_create_open: bool,
    album_new_input: Entity<TextInput>,
    gallery_busy_id: Option<String>,
    gallery_subtab: CloudGalleryTab,
    lightbox_media_id: Option<String>,
    lightbox_info_open: bool,
    transfer_subtab: u8,
    gallery_scope_menu_open: bool,
    index: index::GalleryIndex,
    timeline: crate::gpui_app::components::MeasuredList,
    #[cfg(test)]
    tiles_built: std::cell::Cell<usize>,
}

impl_page_services!(CloudGalleryView);

impl CloudGalleryView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let album_new_input = cx.new(|cx| TextInput::new(cx, "相册名称", false).with_tab_index(10));
        cx.subscribe(&album_new_input, |this, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                this.create_cloud_album(cx);
            }
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            if this.account_generation != generation {
                this.account_generation = generation;
                this.index = Default::default();
                this.timeline.top();
                reset_scroll("gal-albums-wall-scroll");
                reset_scroll("gal-trash-grid-scroll");
                this.selected_album_id = None;
                this.lightbox_media_id = None;
                this.lightbox_info_open = false;
                this.gallery_busy_id = None;
                this.gallery_scope_menu_open = false;
                this.album_create_open = false;
                this.confirm.clear();
                this.set_busy_message(None, cx);
                this.album_new_input.update(cx, |i, cx| i.clear(cx));
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            focus_handle: cx.focus_handle(),
            selected_album_id: None,
            album_create_open: false,
            album_new_input,
            gallery_busy_id: None,
            gallery_subtab: CloudGalleryTab::Photos,
            lightbox_media_id: None,
            lightbox_info_open: false,
            transfer_subtab: 2,
            gallery_scope_menu_open: false,
            index: Default::default(),
            timeline: Default::default(),
            #[cfg(test)]
            tiles_built: Default::default(),
        }
    }
}

impl Focusable for CloudGalleryView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
impl CloudGalleryView {
    pub(crate) fn open_lightbox_info_for_test(&mut self, media_id: &str, cx: &mut Context<Self>) {
        self.lightbox_media_id = Some(media_id.into());
        self.lightbox_info_open = true;
        cx.notify();
    }

    pub(crate) fn lightbox_state_for_test(&self) -> (Option<&str>, bool) {
        (self.lightbox_media_id.as_deref(), self.lightbox_info_open)
    }
}

impl WorkspacePage for CloudGalleryView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        if self.cloud_snapshot(cx).synced_at_ms == 0 {
            self.sync_cloud_all(cx);
        }
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.close_popovers(cx);
        self.clear_confirmation(cx);
        self.album_create_open = false;
        self.lightbox_media_id = None;
        self.lightbox_info_open = false;
        cx.notify();
    }
    fn has_open_popover(&self) -> bool {
        self.gallery_scope_menu_open
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.gallery_scope_menu_open {
            self.gallery_scope_menu_open = false;
            self.clear_confirmation(cx);
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.lightbox_info_open {
            self.lightbox_info_open = false;
        } else if self.lightbox_media_id.is_some() {
            self.lightbox_media_id = None;
        } else if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        } else if self.album_create_open {
            self.album_create_open = false;
        } else {
            return false;
        }
        cx.notify();
        true
    }
    fn focus_after_escape(&self, _: &App) -> Option<FocusHandle> {
        // 图片信息面板关闭后，灯箱仍需要 GalleryLightbox 上下文接收方向键。
        self.lightbox_media_id
            .as_ref()
            .map(|_| self.focus_handle.clone())
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_cloud_all(cx);
    }
}

impl Render for CloudGalleryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        div()
            .id("cloud-gallery-page")
            .size_full()
            .track_focus(&self.focus_handle(cx))
            .when(self.lightbox_media_id.is_some(), |el| {
                el.key_context("GalleryLightbox")
            })
            .child(self.render_cloud_gallery_view(
                palette,
                f32::from(window.bounds().size.width),
                cx,
            ))
    }
}

impl CloudGalleryView {
    pub(crate) fn render_cloud_gallery_view(
        &mut self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let subtab = self.gallery_subtab;
        let snapshot = self.cloud_snapshot(cx);
        self.refresh_index(&snapshot);
        let active_album_name = self.index.album_name.clone();

        let scope_title = if let Some(ref aname) = active_album_name {
            aname.clone()
        } else {
            match subtab {
                CloudGalleryTab::Photos => "照片".to_string(),
                CloudGalleryTab::Albums => "相册".to_string(),
                CloudGalleryTab::Videos => "视频".to_string(),
                CloudGalleryTab::Trash => "最近删除".to_string(),
                CloudGalleryTab::Transfers => "传输列表".to_string(),
            }
        };

        let body_element = match subtab {
            CloudGalleryTab::Albums if self.selected_album_id.is_none() => self
                .render_gallery_albums_wall(palette, window_width, cx)
                .into_any_element(),
            CloudGalleryTab::Trash => self
                .render_gallery_trash_grid(palette, window_width, cx)
                .into_any_element(),
            CloudGalleryTab::Transfers => self
                .render_gallery_transfers_panel(palette, cx)
                .into_any_element(),
            CloudGalleryTab::Photos | CloudGalleryTab::Videos | CloudGalleryTab::Albums => self
                .render_gallery_timeline_grid(palette, window_width, cx)
                .into_any_element(),
        };

        let lightbox_media = self.lightbox_media_id.as_deref()
            .and_then(|fid| self.index.media(&snapshot, fid, 0)).cloned();

        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // 顶部相册标题与工具按钮栏
            .child(
                div()
                    .w_full()
                    .h(px(HEADER_HEIGHT_PX))
                    .pl_6()
                    .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                    .flex()
                    .items_center()
                    .justify_between()
                    .window_drag_area()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(self.selected_album_id.is_some(), |row| {
                                row.child(
                                    ui_icon_button(
                                        "gal-back-circle-btn",
                                        "icons/arrow_left.svg",
                                        palette.text_primary,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.selected_album_id = None;
                                            this.gallery_subtab = CloudGalleryTab::Albums;
                                            reset_scroll("gal-albums-wall-scroll");
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .child(
                                ui_scope_button("gallery-scope-btn", scope_title, 220.0, false, palette,
                                    cx.listener(|this, _, _, cx| {
                                        this.gallery_scope_menu_open =
                                            !this.gallery_scope_menu_open;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(
                                subtab == CloudGalleryTab::Albums
                                    && self.selected_album_id.is_none(),
                                |row| {
                                    row.child(
                                        ui_button(
                                            "gal-toggle-create-album-btn",
                                            "新建相册",
                                            if self.album_create_open {
                                                ButtonVariant::AccentTint
                                            } else {
                                                ButtonVariant::Subtle
                                            },
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.album_create_open = !this.album_create_open;
                                                if this.album_create_open {
                                                    let h = this
                                                        .album_new_input
                                                        .read(cx)
                                                        .focus_handle(cx);
                                                    window.focus(&h, cx);
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                },
                            )
                            .child(
                                ui_button(
                                    "gal-circle-upload-btn",
                                    "上传",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.prompt_and_upload_cloud_media(cx);
                                    },
                                )),
                            )
                            .child(
                                ui_icon_button(
                                    "gal-circle-refresh-btn",
                                    "icons/refresh.svg",
                                    if self.cloud_syncing(cx) {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.sync_cloud_all(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .when_some(
                render_cloud_error_banner(&self.services, "gal-err", palette, cx),
                |col, banner| col.child(div().px_6().pb_2().child(banner)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body_element),
            )
            .when(self.gallery_scope_menu_open, |root| {
                let weak = cx.weak_entity();
                root.child(deferred(
                    ui_popover_backdrop("gallery-scope-backdrop", move |_, cx| {
                        let _ = weak.update(cx, |this, cx| this.close_popovers(cx));
                    })
                    .child(
                        ui_popover_surface("gallery-scope-popover", palette)
                            .absolute()
                            .top(px(46.0))
                            .left(px(16.0))
                            .w(px(210.0))
                            .p_2p5()
                            .rounded(px(RADIUS_DIALOG))
                                .gap_1()
                                .children(
                                    [
                                        ("gpop-photos", "照片", CloudGalleryTab::Photos),
                                        ("gpop-albums", "相册", CloudGalleryTab::Albums),
                                        ("gpop-videos", "视频", CloudGalleryTab::Videos),
                                        ("gpop-trash", "最近删除", CloudGalleryTab::Trash),
                                        ("gpop-transfers", "传输列表", CloudGalleryTab::Transfers),
                                    ]
                                    .into_iter()
                                    .map(|(id, label, tab)| {
                                        render_popover_menu_row(
                                            id,
                                            label,
                                            self.gallery_subtab == tab
                                                && (tab != CloudGalleryTab::Photos
                                                    || self.selected_album_id.is_none()),
                                            palette,
                                            cx.listener(move |this, _, _, cx| {
                                                this.gallery_scope_menu_open = false;
                                                this.gallery_subtab = tab;
                                                this.selected_album_id = None;
                                                this.confirm.clear();
                                                this.timeline.top();
                                                reset_scroll("gal-albums-wall-scroll");
                                                reset_scroll("gal-trash-grid-scroll");
                                                cx.notify();
                                            }),
                                        )
                                    }),
                                ),
                        ),
                ))
            })
            .when_some(lightbox_media, |root, media| {
                root.child(self.render_gallery_lightbox_overlay(media, palette, cx))
            })
    }
}
