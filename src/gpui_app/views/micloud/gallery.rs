//! 小米云相册视图（时间线网格墙、相册管理、最近删除、传输列表与全屏灯箱预览）。

#[cfg(test)]
use gpui::px;
use gpui::{
    div, prelude::*, App, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, StatefulInteractiveElement, Styled, StyledImage, Window,
};

use super::{
    display_album_name, format_bytes, format_duration_sec, format_timestamp_ms,
    render_cloud_error_banner,
};
use crate::application_api::{CloudContentScope, CloudMediaView};
use crate::gpui_app::assets::sidebar_icon;
use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_CAPTION, RADIUS_CARD_SM, RADIUS_SM,
};
use crate::gpui_app::components::{
    render_popover_menu_row, reset_scroll, ui_a11y_inert, ui_button, ui_confirm_dialog,
    ui_icon_button, ui_scope_button, ButtonSize, ButtonVariant, ConfirmDialogProps, IconButtonExt,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;

mod actions;
mod grid;
mod index;
mod lightbox;
#[cfg(test)]
mod tests;
mod thumbnails;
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
    content_scope: CloudContentScope,
    thumbnails: std::cell::RefCell<thumbnails::Thumbnails>,
    focus_handle: FocusHandle,
    selected_album_id: Option<String>,
    album_create_open: bool,
    album_new_input: Entity<TextInput>,
    gallery_busy_id: Option<String>,
    /// 区分文件选择器和上传回调，旧任务不得清掉新账号或新授权下的上传提示。
    upload_generation: u64,
    gallery_subtab: CloudGalleryTab,
    lightbox_media_id: Option<String>,
    lightbox_info_open: bool,
    /// 回收站永久删除的待确认目标；非空时显示独立确认弹窗。
    pending_purge_media: Option<CloudMediaView>,
    purge_dialog_focus: FocusHandle,
    purge_cancel_focus: FocusHandle,
    purge_confirm_focus: FocusHandle,
    transfer_subtab: u8,
    gallery_scope_menu_open: bool,
    index: index::GalleryIndex,
    timeline: crate::gpui_app::components::MeasuredList,
    #[cfg(test)]
    tiles_built: std::cell::Cell<usize>,
    #[cfg(test)]
    purged_file_ids: Vec<String>,
}

impl_page_services!(CloudGalleryView);

impl CloudGalleryView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let album_new_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr!(gallery::album_name), false).with_tab_index(10)
        });
        cx.subscribe(&album_new_input, |this, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                this.create_cloud_album(cx);
            }
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        let content_scope = services.cloud_snapshot(cx).content_scope();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            let scope = cloud.read(cx).snapshot().content_scope();
            if this.account_generation != generation || this.content_scope != scope {
                this.account_generation = generation;
                this.content_scope = scope;
                this.thumbnails = Default::default();
                this.index = Default::default();
                this.timeline.top();
                reset_scroll("gal-albums-wall-scroll");
                reset_scroll("gal-trash-grid-scroll");
                this.selected_album_id = None;
                this.lightbox_media_id = None;
                this.lightbox_info_open = false;
                this.pending_purge_media = None;
                this.gallery_busy_id = None;
                this.upload_generation = this.upload_generation.wrapping_add(1);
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
            content_scope,
            thumbnails: Default::default(),
            focus_handle: cx.focus_handle(),
            selected_album_id: None,
            album_create_open: false,
            album_new_input,
            gallery_busy_id: None,
            upload_generation: 0,
            gallery_subtab: CloudGalleryTab::Photos,
            lightbox_media_id: None,
            lightbox_info_open: false,
            pending_purge_media: None,
            purge_dialog_focus: cx.focus_handle(),
            purge_cancel_focus: cx.focus_handle(),
            purge_confirm_focus: cx.focus_handle(),
            transfer_subtab: 2,
            gallery_scope_menu_open: false,
            index: Default::default(),
            timeline: Default::default(),
            #[cfg(test)]
            tiles_built: Default::default(),
            #[cfg(test)]
            purged_file_ids: Vec::new(),
        }
    }

    /// 打开回收站永久删除独立确认弹窗，并将初始焦点落在「取消」按钮以防误确认。
    pub(super) fn open_purge_dialog(
        &mut self,
        media: CloudMediaView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_purge_media = Some(media);
        window.focus(&self.purge_cancel_focus, cx);
        cx.notify();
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
        self.pending_purge_media = None;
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
        if self.pending_purge_media.is_some() {
            self.pending_purge_media = None;
        } else if self.lightbox_info_open {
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
        let purge_open = self.pending_purge_media.is_some();
        let base = self.render_cloud_gallery_view(
            palette,
            f32::from(window.bounds().size.width),
            cx,
        );
        let purge_dialog = self
            .pending_purge_media
            .clone()
            .map(|media| self.render_purge_confirm_dialog(media, palette, window, cx));
        div()
            .id("cloud-gallery-page")
            .relative()
            .size_full()
            .track_focus(&self.focus_handle(cx))
            .when(self.lightbox_media_id.is_some() && !purge_open, |el| {
                el.key_context("GalleryLightbox")
            })
            .child(ui_a11y_inert("cloud-gallery-base-inert", purge_open, base))
            .children(purge_dialog)
    }
}

impl CloudGalleryView {
    pub(crate) fn render_cloud_gallery_view(
        &mut self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let layout = PageLayout::new(window_width);
        let subtab = self.gallery_subtab;
        let snapshot = self.cloud_snapshot(cx);
        let can_upload = self.can_upload(cx);
        self.refresh_index(&snapshot);
        let active_album_name = self.index.album_name.clone();

        let scope_title = if let Some(ref aname) = active_album_name {
            display_album_name(aname).to_string()
        } else {
            match subtab {
                CloudGalleryTab::Photos => tr!(gallery::photos).to_string(),
                CloudGalleryTab::Albums => tr!(gallery::all_albums).to_string(),
                CloudGalleryTab::Videos => tr!(common::videos).to_string(),
                CloudGalleryTab::Trash => tr!(common::recently_deleted).to_string(),
                CloudGalleryTab::Transfers => tr!(gallery::transfers).to_string(),
            }
        };

        let body_element = match subtab {
            CloudGalleryTab::Albums if self.selected_album_id.is_none() => self
                .render_gallery_albums_wall(palette, layout, cx)
                .into_any_element(),
            CloudGalleryTab::Trash => self
                .render_gallery_trash_grid(palette, layout, cx)
                .into_any_element(),
            CloudGalleryTab::Transfers => self
                .render_gallery_transfers_panel(palette, layout, cx)
                .into_any_element(),
            CloudGalleryTab::Photos | CloudGalleryTab::Videos | CloudGalleryTab::Albums => self
                .render_gallery_timeline_grid(palette, layout, cx)
                .into_any_element(),
        };

        let lightbox_media = self
            .lightbox_media_id
            .as_deref()
            .and_then(|fid| self.index.media(&snapshot, fid, 0))
            .cloned();

        let menu = self
            .gallery_scope_menu_open
            .then(|| self.gallery_menu(palette, cx));
        layout
            .scoped_page(
                SidebarNavItem::CloudGallery,
                palette,
                div()
                    .child(ui_scope_button(
                        "gallery-scope-btn",
                        scope_title,
                        220.0,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            this.gallery_scope_menu_open = !this.gallery_scope_menu_open;
                            cx.notify();
                        }),
                    ))
                    .child(
                        PageLayout::actions()
                            .ml_auto()
                            .when(self.selected_album_id.is_some(), |row| {
                                row.child(
                                    ui_button(
                                        "gal-back-btn",
                                        tr!(gallery::back_to_albums),
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .debug_selector(|| "gallery-back".into())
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
                            .when(
                                subtab == CloudGalleryTab::Albums
                                    && self.selected_album_id.is_none(),
                                |row| {
                                    row.child(
                                        ui_button(
                                            "gal-toggle-create-album-btn",
                                            tr!(gallery::new_album),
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
                                    tr!(gallery::upload),
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .when(!can_upload, |button| button.opacity(0.4).cursor_default())
                                .when(can_upload, |button| {
                                    button.on_click(cx.listener(|this, _, _, cx| {
                                        this.prompt_and_upload_cloud_media(cx);
                                    }))
                                }),
                            )
                            .child(PageLayout::trailing_icon(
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
                                .with_hint(
                                    if self.cloud_syncing(cx) {
                                        tr!(common::syncing_status)
                                    } else {
                                        tr!(gallery::refresh_cloud_photos)
                                    },
                                    palette,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.sync_cloud_all(cx);
                                    },
                                )),
                            )),
                    ),
                menu,
                cx,
            )
            .when_some(
                render_cloud_error_banner(&self.services, "gal-err", palette, cx),
                |col, banner| col.child(div().px(layout.inset).pb_2().child(banner)),
            )
            .child(PageLayout::body().child(body_element))
            .when_some(lightbox_media, |root, media| {
                root.child(self.render_gallery_lightbox_overlay(media, palette, layout, cx))
            })
    }

    fn gallery_menu(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        PageLayout::menu("gallery-scope-popover", palette).children(
            [
                ("gpop-photos", tr!(gallery::photos), CloudGalleryTab::Photos),
                (
                    "gpop-albums",
                    tr!(gallery::all_albums),
                    CloudGalleryTab::Albums,
                ),
                ("gpop-videos", tr!(common::videos), CloudGalleryTab::Videos),
                (
                    "gpop-trash",
                    tr!(common::recently_deleted),
                    CloudGalleryTab::Trash,
                ),
                (
                    "gpop-transfers",
                    tr!(gallery::transfers),
                    CloudGalleryTab::Transfers,
                ),
            ]
            .into_iter()
            .map(|(id, label, tab)| {
                render_popover_menu_row(
                    id,
                    label,
                    self.gallery_subtab == tab
                        && (tab != CloudGalleryTab::Photos || self.selected_album_id.is_none()),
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
        )
    }

    /// 渲染回收站永久删除独立确认弹窗，展示 56×56 缩略图、文件名、元信息与不可恢复说明。
    fn render_purge_confirm_dialog(
        &self,
        media: CloudMediaView,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_video = media.media_type == "video";
        let type_label = if is_video {
            tr!(common::video)
        } else {
            tr!(gallery::photo)
        };
        let display_name = if media.file_name.trim().is_empty() {
            format!("{} · {}", type_label, format_timestamp_ms(media.date_taken))
        } else {
            media.file_name.clone()
        };
        let mut meta_parts = vec![type_label.to_owned()];
        if is_video && media.duration > 0 {
            meta_parts.push(format_duration_sec(media.duration));
        }
        if media.size > 0 {
            meta_parts.push(format_bytes(media.size));
        }
        let thumb_source = media
            .local_download_path
            .clone()
            .filter(|p| p.is_file() && !is_video)
            .map(gpui::ImageSource::from)
            .or_else(|| self.thumbnail(&media, cx));

        let preview = div()
            .debug_selector(|| "gal-purge-preview".into())
            .w_full()
            .p_2p5()
            .rounded(gpui::px(RADIUS_CARD_SM))
            .bg(palette.surface_subtle)
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .size(gpui::px(56.0))
                    .flex_shrink_0()
                    .rounded(gpui::px(RADIUS_SM))
                    .bg(palette.card_bg)
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if let Some(thumb) = thumb_source {
                        gpui::img(thumb)
                            .size(gpui::px(56.0))
                            .object_fit(gpui::ObjectFit::Cover)
                            .into_any_element()
                    } else {
                        gpui::img(sidebar_icon(if is_video {
                            "file_type_video.png"
                        } else {
                            "file_type_image.png"
                        }))
                        .size(gpui::px(28.0))
                        .object_fit(gpui::ObjectFit::Contain)
                        .into_any_element()
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(gpui::px(FONT_BODY_COMPACT))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child(display_name),
                    )
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(gpui::px(FONT_CAPTION))
                            .text_color(palette.text_muted)
                            .child(meta_parts.join(" · ")),
                    ),
            )
            .into_any_element();

        let weak_cancel = cx.weak_entity();
        let weak_confirm = cx.weak_entity();
        let file_id = media.file_id.clone();
        let tag = media.tag.clone();

        ui_confirm_dialog(
            ConfirmDialogProps {
                backdrop_id: "gal-purge-backdrop".into(),
                dialog_id: "gal-purge-dialog-modal".into(),
                dialog_selector: "gal-purge-dialog",
                cancel_selector: "gal-purge-cancel",
                confirm_selector: "gal-purge-confirm",
                group_index: 50,
                trap_focus: self.purge_dialog_focus.clone(),
                cancel_focus: self.purge_cancel_focus.clone(),
                confirm_focus: self.purge_confirm_focus.clone(),
                title: tr!(gallery::permanently_delete_item).into(),
                preview: Some(preview),
                body: tr!(gallery::permanent_delete_warning).into(),
                cancel_label: tr!(common::cancel).into(),
                confirm_label: tr!(common::delete_permanently).into(),
                destructive: true,
                palette,
            },
            window,
            cx,
            move |window, cx| {
                let _ = weak_cancel.update(cx, |this, cx| {
                    this.pending_purge_media = None;
                    if this.lightbox_media_id.is_some() {
                        window.focus(&this.focus_handle, cx);
                    }
                    cx.notify();
                });
            },
            move |_, cx| {
                let _ = weak_confirm.update(cx, |this, cx| {
                    this.pending_purge_media = None;
                    this.purge_cloud_media(file_id.clone(), tag.clone(), cx);
                    cx.notify();
                });
            },
        )
    }
}
