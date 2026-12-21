//! 小米云相册视图（时间线网格墙、相册管理、最近删除、传输列表与全屏灯箱预览）。

use chrono::{Local, TimeZone, Timelike};
use gpui::{
    BoxShadow, Context, Focusable, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, StyledImage, deferred, div, img, point, prelude::*, px,
    rgba,
};

use super::{
    format_bytes, format_duration_sec, format_official_date_group, format_timestamp_ms, icon_svg,
    remain_days_from_delete_time,
};
use crate::gpui_app::backend::{CloudMediaView, save_cached_cloud_snapshot};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, WindowDragExt, card_bg as comp_card_bg, reset_scroll, ui_button,
    ui_empty_state_card, ui_icon_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    CloudGalleryTab, InterconnectWorkspace, scroll_view, sidebar_icon,
};

impl InterconnectWorkspace {
    pub(crate) fn render_cloud_gallery_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let subtab = self.gallery_subtab;
        let active_album_name = self.selected_album_id.as_ref().and_then(|aid| {
            self.cloud_snapshot
                .albums
                .iter()
                .find(|a| &a.album_id == aid)
                .map(|a| a.name.clone())
        });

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
            CloudGalleryTab::Albums if self.selected_album_id.is_none() => {
                self.render_gallery_albums_wall(palette, cx).into_any_element()
            }
            CloudGalleryTab::Trash => self
                .render_gallery_trash_grid(palette, cx)
                .into_any_element(),
            CloudGalleryTab::Transfers => self
                .render_gallery_transfers_panel(palette, cx)
                .into_any_element(),
            CloudGalleryTab::Photos | CloudGalleryTab::Videos | CloudGalleryTab::Albums => self
                .render_gallery_timeline_grid(palette, cx)
                .into_any_element(),
        };

        let lightbox_media = self.lightbox_media_id.as_ref().and_then(|fid| {
            self.cloud_snapshot
                .medias
                .iter()
                .find(|m| &m.file_id == fid)
                .or_else(|| {
                    self.cloud_snapshot
                        .deleted_medias
                        .iter()
                        .find(|m| &m.file_id == fid)
                })
                .cloned()
        });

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
                    .h(px(46.0))
                    .pl_6()
                    .pr(px(136.0))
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.selected_album_id = None;
                                        this.gallery_subtab = CloudGalleryTab::Albums;
                                        reset_scroll("gal-albums-wall-scroll");
                                        cx.notify();
                                    })),
                                )
                            })
                            .child(
                                div()
                                    .id("gallery-scope-btn")
                                    .px_2()
                                    .py_1()
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.gallery_scope_menu_open =
                                            !this.gallery_scope_menu_open;
                                        cx.notify();
                                    }))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .max_w(px(220.0))
                                            .truncate()
                                            .text_size(px(15.5))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child(scope_title),
                                    )
                                    .child(icon_svg(
                                        "icons/chevron_down.svg",
                                        13.5,
                                        palette.text_secondary,
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                ui_button(
                                    "gal-circle-upload-btn",
                                    "上传",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.prompt_and_upload_cloud_media(cx);
                                })),
                            )
                            .child(
                                ui_icon_button(
                                    "gal-circle-refresh-btn",
                                    "icons/refresh.svg",
                                    if self.cloud_syncing {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sync_cloud_all(cx);
                                })),
                            ),
                    ),
            )
            .when_some(
                self.render_cloud_error_banner("gal-err", palette, cx),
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
                root.child(deferred(
                    div()
                        .id("gallery-scope-backdrop")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_scope_popovers(cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_scope_popovers(cx);
                            }),
                        )
                        .on_scroll(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .id("gallery-scope-popover")
                                .occlude()
                                .absolute()
                                .top(px(50.0))
                                .left(px(16.0))
                                .w(px(210.0))
                                .p_2p5()
                                .rounded(px(16.0))
                                .bg(palette.elevated_bg)
                                .border_1()
                                .border_color(palette.border)
                                .shadow(vec![BoxShadow {
                                    color: rgba(0x00000024).into(),
                                    blur_radius: px(28.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(8.0)),
                                    inset: false,
                                }])
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .flex()
                                .flex_col()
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
                                        self.render_popover_menu_row(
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
                                                this.confirm_token = None;
                                                reset_scroll("gal-timeline-grid-scroll");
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

    fn render_gallery_timeline_grid(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let only_videos = self.gallery_subtab == CloudGalleryTab::Videos;
        let filtered = self.active_gallery_media_list();

        let mut groups: Vec<(String, Vec<CloudMediaView>)> = Vec::new();
        for media in &filtered {
            let day_label = format_official_date_group(media.date_taken);
            if let Some(last) = groups.last_mut().filter(|(d, _)| d == &day_label) {
                last.1.push(media.clone());
            } else {
                groups.push((day_label, vec![media.clone()]));
            }
        }

        let avail_w = (self.window_width - 232.0 - 52.0).max(520.0);
        let cols: usize = if avail_w >= 920.0 {
            6
        } else if avail_w >= 640.0 {
            5
        } else {
            4
        };
        let gap_px = 4.0_f32;
        let tile_px = ((avail_w - gap_px * (cols as f32 - 1.0)) / cols as f32).floor() - 1.0;

        scroll_view(
            "gal-timeline-grid-scroll",
            div()
                .w_full()
                .px_6()
                .pb_6()
                .gap_3()
                .when(groups.is_empty(), |col| {
                    col.child(
                        div()
                            .w_full()
                            .py_24()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(14.0))
                            .text_color(palette.text_muted)
                            .child(if self.cloud_syncing {
                                "正在同步云相册…"
                            } else if only_videos {
                                "暂无视频"
                            } else {
                                "暂无照片"
                            }),
                    )
                })
                .children(groups.into_iter().enumerate().map(|(g_idx, (day_title, items))| {
                    let count_str = format!("{} 项", items.len());
                    div()
                        .id(("gal-date-group", g_idx))
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .h(px(38.0))
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(14.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(palette.text_primary)
                                        .child(day_title),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_muted)
                                        .child(count_str),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(gap_px))
                                .children(items.into_iter().enumerate().map(|(m_idx, media)| {
                                    self.render_gallery_square_tile(
                                        g_idx * 1000 + m_idx,
                                        tile_px,
                                        media,
                                        palette,
                                        cx,
                                    )
                                })),
                        )
                })),
        )
    }

    fn render_gallery_square_tile(
        &self,
        tile_idx: usize,
        tile_px: f32,
        media: CloudMediaView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let fid_click = media.file_id.clone();
        let is_video = media.media_type == "video";

        div()
            .id(("gal-sq-tile", tile_idx))
            .relative()
            .w(px(tile_px))
            .h(px(tile_px))
            .rounded(px(4.0))
            .bg(palette.surface_subtle)
            .overflow_hidden()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.gallery_scope_menu_open = false;
                this.lightbox_media_id = Some(fid_click.clone());
                window.focus(&this.focus_handle(cx), cx);
                cx.notify();
            }))
            .child(
                if let Some(ref thumb_path) = media.local_thumb_path {
                    img(thumb_path.clone())
                        .w(px(tile_px))
                        .h(px(tile_px))
                        .object_fit(gpui::ObjectFit::Cover)
                        .into_any_element()
                } else {
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(sidebar_icon(if is_video {
                                "file_type_video.png"
                            } else {
                                "file_type_image.png"
                            }))
                            .w(px(28.0))
                            .h(px(28.0))
                            .object_fit(gpui::ObjectFit::Contain),
                        )
                        .into_any_element()
                },
            )
            .when(is_video, |tile| {
                tile.child(
                    div()
                        .absolute()
                        .bottom_1()
                        .left_1()
                        .px_1p5()
                        .py_0p5()
                        .rounded_full()
                        .bg(rgba(0x00000073))
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.0))
                        .text_color(gpui::white())
                        .child(icon_svg("icons/play.svg", 9.5, gpui::white()))
                        .child(format_duration_sec(media.duration)),
                )
            })
    }

    fn render_gallery_albums_wall(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let albums = &self.cloud_snapshot.albums;

        let avail_w = (self.window_width - 232.0 - 52.0).max(520.0);
        let cols: usize = if avail_w >= 860.0 { 5 } else { 4 };
        let card_w = ((avail_w - 16.0 * (cols as f32 - 1.0)) / cols as f32).floor() - 1.0;
        let cover_w = (card_w - 20.0).max(112.0);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_6()
                    .pt_1()
                    .pb_2p5()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .w(px(184.0))
                            .h(px(28.0))
                            .px_2p5()
                            .rounded(px(7.0))
                            .bg(palette.input_bg)
                            .flex()
                            .items_center()
                            .text_size(px(12.5))
                            .text_color(palette.text_primary)
                            .child(self.album_new_input.clone()),
                    )
                    .child(
                        ui_button(
                            "gal-wall-create-album-btn",
                            "新建相册",
                            ButtonVariant::Primary,
                            ButtonSize::Sm,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.create_cloud_album(cx);
                        })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "gal-albums-wall-scroll",
                        div()
                            .w_full()
                            .px_6()
                            .pb_6()
                            .pt_1()
                            .gap_4()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap_4()
                                    .children(albums.iter().enumerate().map(|(idx, alb)| {
                                        let aid = alb.album_id.clone();
                                        let del_aid = alb.album_id.clone();
                                        let del_tag = alb.tag.clone();
                                        let is_sys = alb.is_system;
                                        let confirm_key = format!("album_del:{del_aid}");
                                        let confirming = self.confirm_token.as_deref()
                                            == Some(confirm_key.as_str());

                                        let cover_thumb = self
                                            .cloud_snapshot
                                            .medias
                                            .iter()
                                            .find(|m| {
                                                (if aid == "100" {
                                                    m.media_type == "video"
                                                } else {
                                                    m.group_id == aid
                                                }) && m.local_thumb_path.is_some()
                                            })
                                            .and_then(|m| m.local_thumb_path.clone());

                                        div()
                                            .id(("gal-album-card", idx))
                                            .w(px(card_w))
                                            .p_2p5()
                                            .rounded(px(12.0))
                                            .bg(card_bg)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.selected_album_id = Some(aid.clone());
                                                this.gallery_subtab = CloudGalleryTab::Photos;
                                                reset_scroll("gal-timeline-grid-scroll");
                                                cx.notify();
                                            }))
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w(px(cover_w))
                                                    .h(px(cover_w))
                                                    .rounded(px(8.0))
                                                    .bg(palette.surface_subtle)
                                                    .overflow_hidden()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(if let Some(cover) = cover_thumb {
                                                        img(cover)
                                                            .w(px(cover_w))
                                                            .h(px(cover_w))
                                                            .object_fit(gpui::ObjectFit::Cover)
                                                            .into_any_element()
                                                    } else {
                                                        img(sidebar_icon("photos.png"))
                                                            .w(px(36.0))
                                                            .h(px(36.0))
                                                            .object_fit(gpui::ObjectFit::Contain)
                                                            .into_any_element()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(13.5))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(palette.text_primary)
                                                            .child(alb.name.clone()),
                                                    )
                                                    .when(!is_sys, |row| {
                                                        row.child(
                                                            div()
                                                                .id(("del-alb-wall", idx))
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded(px(4.0))
                                                                .hover(move |s| {
                                                                    s.bg(palette.danger_bg)
                                                                })
                                                                .text_size(px(11.5))
                                                                .text_color(palette.danger)
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| {
                                                                        cx.stop_propagation()
                                                                    },
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        if this.request_confirm(
                                                                            confirm_key.clone(),
                                                                            cx,
                                                                        ) {
                                                                            this.delete_cloud_album(
                                                                                del_aid.clone(),
                                                                                del_tag.clone(),
                                                                                cx,
                                                                            );
                                                                        }
                                                                    },
                                                                ))
                                                                .child(if confirming {
                                                                    "确认删除"
                                                                } else {
                                                                    "删除"
                                                                }),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(palette.text_muted)
                                                    .child(format!("{} 项", alb.count)),
                                            )
                                    })),
                            ),
                    )),
            )
    }

    fn render_gallery_trash_grid(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let deleted = &self.cloud_snapshot.deleted_medias;
        let card_bg = comp_card_bg(palette);

        let avail_w = (self.window_width - 232.0 - 52.0).max(520.0);
        let cols: usize = if avail_w >= 860.0 { 5 } else { 4 };
        let card_w = ((avail_w - 12.0 * (cols as f32 - 1.0)) / cols as f32).floor() - 1.0;
        let thumb_w = (card_w - 16.0).max(108.0);

        scroll_view(
            "gal-trash-grid-scroll",
            div()
                .w_full()
                .px_6()
                .py_3()
                .gap_4()
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(palette.text_muted)
                        .child("最近删除内容最多保留 30 天，逾期将自动永久删除"),
                )
                .when(deleted.is_empty(), |col| {
                    col.child(ui_empty_state_card(
                        "暂无删除的内容",
                        "最近删除的照片和视频将在此保留 30 天",
                        false,
                        palette,
                    ))
                })
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_3()
                        .children(deleted.iter().enumerate().map(|(idx, media)| {
                            let view_id = media.file_id.clone();
                            let rec_id = media.file_id.clone();
                            let rec_tag = media.tag.clone();
                            let purge_id = media.file_id.clone();
                            let purge_tag = media.tag.clone();
                            let confirm_key = format!("media_purge:{purge_id}");
                            let confirming =
                                self.confirm_token.as_deref() == Some(confirm_key.as_str());
                            let remain = remain_days_from_delete_time(media.delete_time);

                            div()
                                .id(("gal-trash-card", idx))
                                .w(px(card_w))
                                .p_2()
                                .rounded(px(10.0))
                                .bg(card_bg)
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .id(("gal-trash-thumb", idx))
                                        .relative()
                                        .w(px(thumb_w))
                                        .h(px(thumb_w))
                                        .rounded(px(6.0))
                                        .bg(palette.surface_subtle)
                                        .overflow_hidden()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.lightbox_media_id = Some(view_id.clone());
                                            window.focus(&this.focus_handle(cx), cx);
                                            cx.notify();
                                        }))
                                        .child(if let Some(ref thumb) = media.local_thumb_path {
                                            img(thumb.clone())
                                                .w(px(thumb_w))
                                                .h(px(thumb_w))
                                                .object_fit(gpui::ObjectFit::Cover)
                                                .into_any_element()
                                        } else {
                                            div()
                                                .size_full()
                                                .p_2()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(11.5))
                                                .text_color(palette.text_muted)
                                                .child(media.file_name.clone())
                                                .into_any_element()
                                        })
                                        .child(
                                            div()
                                                .absolute()
                                                .bottom_0()
                                                .left_0()
                                                .right_0()
                                                .px_2()
                                                .py_1()
                                                .bg(rgba(0x00000080))
                                                .text_size(px(11.0))
                                                .text_color(gpui::white())
                                                .child(format!("还剩 {remain} 天")),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_1()
                                        .child(
                                            ui_button(
                                                ("gal-trash-recover", idx),
                                                "还原",
                                                ButtonVariant::AccentTint,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .px_2()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.recover_cloud_media(
                                                    rec_id.clone(),
                                                    rec_tag.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                        .child(
                                            ui_button(
                                                ("gal-trash-purge", idx),
                                                if confirming { "确认" } else { "永久删除" },
                                                ButtonVariant::DangerTint,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .px_2()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if this.request_confirm(confirm_key.clone(), cx) {
                                                    this.purge_cloud_media(
                                                        purge_id.clone(),
                                                        purge_tag.clone(),
                                                        cx,
                                                    );
                                                }
                                            })),
                                        ),
                                )
                        })),
                ),
        )
    }

    fn render_gallery_transfers_panel(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_tab = self.transfer_subtab;
        let transfers: Vec<_> = self
            .cloud_snapshot
            .transfers
            .iter()
            .filter(|t| match active_tab {
                0 => !t.is_upload && t.status != "completed",
                1 => t.is_upload && t.status != "completed",
                _ => t.status == "completed",
            })
            .cloned()
            .collect();
        let done_count = self
            .cloud_snapshot
            .transfers
            .iter()
            .filter(|t| t.status == "completed")
            .count();

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px_7()
                    .pb_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_7()
                            .children(
                                [
                                    (0u8, "正在下载".to_string()),
                                    (1u8, "正在上传".to_string()),
                                    (
                                        2u8,
                                        if done_count > 0 {
                                            format!("传输完成 ({done_count})")
                                        } else {
                                            "传输完成".to_string()
                                        },
                                    ),
                                ]
                                .into_iter()
                                .map(|(idx, label)| {
                                    let sel = active_tab == idx;
                                    div()
                                        .id(("transfer-tab", idx as usize))
                                        .cursor_pointer()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.transfer_subtab = idx;
                                            cx.notify();
                                        }))
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(15.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(if sel {
                                                    palette.text_primary
                                                } else {
                                                    palette.text_muted
                                                })
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .mt_1()
                                                .w(px(36.0))
                                                .h(px(2.0))
                                                .rounded_full()
                                                .bg(if sel {
                                                    palette.accent_solid
                                                } else {
                                                    gpui::transparent_black()
                                                }),
                                        )
                                }),
                            ),
                    )
                    .when(!self.cloud_snapshot.transfers.is_empty(), |row| {
                        row.child(
                            ui_button(
                                "gal-transfers-clear-btn",
                                "清空列表",
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cloud_snapshot.transfers.clear();
                                save_cached_cloud_snapshot(&this.cloud_snapshot);
                                this.show_toast("已清空传输记录", cx);
                                cx.notify();
                            })),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "gal-transfers-scroll",
                        div()
                            .w_full()
                            .px_7()
                            .py_3()
                            .gap_1()
                            .when(transfers.is_empty(), |col| {
                                col.child(
                                    div()
                                        .w_full()
                                        .py_24()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(13.5))
                                        .text_color(palette.text_muted)
                                        .child(match active_tab {
                                            0 => "暂无下载记录",
                                            1 => "暂无上传记录",
                                            _ => "暂无传输记录",
                                        }),
                                )
                            })
                            .children(transfers.into_iter().enumerate().map(|(idx, task)| {
                                let local_file =
                                    task.local_path.clone().filter(|p| p.exists());
                                div()
                                    .id(("gal-transfer-row", idx))
                                    .w_full()
                                    .h(px(52.0))
                                    .border_b_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(14.0))
                                            .text_color(palette.text_primary)
                                            .child(task.file_name),
                                    )
                                    .child(
                                        div()
                                            .w(px(84.0))
                                            .text_size(px(13.0))
                                            .text_color(palette.text_muted)
                                            .child(format_bytes(task.size)),
                                    )
                                    .child(
                                        div()
                                            .w(px(76.0))
                                            .text_size(px(13.0))
                                            .text_color(palette.text_secondary)
                                            .child(if task.is_upload {
                                                "上传完成"
                                            } else {
                                                "下载完成"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .w(px(130.0))
                                            .text_size(px(12.5))
                                            .text_color(palette.text_muted)
                                            .child(format_timestamp_ms(task.finished_at)),
                                    )
                                    .when_some(local_file, |row, path| {
                                        row.child(
                                            ui_button(
                                                ("gal-transfer-open", idx),
                                                "打开",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(err) =
                                                    crate::host::file_manager::open_path(&path)
                                                {
                                                    this.show_toast(
                                                        format!("打开文件失败：{err}"),
                                                        cx,
                                                    );
                                                }
                                            })),
                                        )
                                    })
                            })),
                    )),
            )
    }

    /// 全屏媒体预览灯箱（翻页顺序严格遵循当前激活的筛选/相册/回收站列表，支持视频播放提示与窗口拖拽）。
    fn render_gallery_lightbox_overlay(
        &self,
        media: CloudMediaView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_list = self.active_gallery_media_list();
        let cur_idx = active_list
            .iter()
            .position(|m| m.file_id == media.file_id);
        let prev_id = cur_idx
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| active_list.get(i))
            .map(|m| m.file_id.clone());
        let next_id = cur_idx
            .and_then(|i| active_list.get(i + 1))
            .map(|m| m.file_id.clone());

        let date_top = format_official_date_group(media.date_taken);
        let time_bottom = Local
            .timestamp_millis_opt(media.date_taken)
            .single()
            .map(|dt| format!("{:02}:{:02}", dt.hour(), dt.minute()))
            .unwrap_or_else(|| "00:00".to_string());

        let is_video = media.media_type == "video";
        let in_trash = media.delete_time > 0;
        let is_downloading = self.gallery_busy_id.as_deref() == Some(media.file_id.as_str());
        let downloaded_file = media
            .local_download_path
            .clone()
            .filter(|p| p.is_file());

        let dl_media = media.clone();
        let dl_media_cta = media.clone();
        let del_id = media.file_id.clone();
        let del_tag = media.tag.clone();
        let purge_id = media.file_id.clone();
        let purge_tag = media.tag.clone();
        let rec_id = media.file_id.clone();
        let rec_tag = media.tag.clone();
        let purge_confirm_key = format!("media_purge:{del_id}");
        let purge_confirming =
            self.confirm_token.as_deref() == Some(purge_confirm_key.as_str());

        let preview_path = media
            .local_download_path
            .clone()
            .filter(|p| p.is_file() && !is_video)
            .or_else(|| media.local_thumb_path.clone());

        let nav_circle_bg: gpui::Hsla = if palette.is_dark {
            rgba(0x2C2C2ECC).into()
        } else {
            rgba(0xF5F5F5D9).into()
        };

        div()
            .id("gal-lightbox-overlay")
            .occlude()
            .absolute()
            .inset_0()
            .bg(palette.bg_canvas)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            // 1. 顶部栏（保留窗口拖拽区域与右侧窗口三键安全边距）
            .child(
                div()
                    .w_full()
                    .h(px(46.0))
                    .pl_4()
                    .pr(px(136.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .window_drag_area()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                ui_button(
                                    "lightbox-back-button",
                                    "返回",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.lightbox_info_open = false;
                                    this.lightbox_media_id = None;
                                    this.confirm_token = None;
                                    cx.notify();
                                })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(palette.text_primary)
                                            .child(date_top),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(palette.text_muted)
                                            .child(time_bottom),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                ui_button(
                                    "lightbox-action-info",
                                    "信息",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.lightbox_info_open = !this.lightbox_info_open;
                                    cx.notify();
                                })),
                            )
                            .when(!in_trash, |row| {
                                row.child(
                                    ui_button(
                                        "lightbox-action-download",
                                        if is_downloading { "下载中…" } else { "下载" },
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.download_cloud_media(dl_media.clone(), cx);
                                    })),
                                )
                                .child(
                                    ui_button(
                                        "lightbox-action-delete",
                                        "删除",
                                        ButtonVariant::DangerTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.lightbox_info_open = false;
                                        this.delete_cloud_media(
                                            del_id.clone(),
                                            del_tag.clone(),
                                            cx,
                                        );
                                    })),
                                )
                            })
                            .when(in_trash, |row| {
                                row.child(
                                    ui_button(
                                        "lightbox-action-recover",
                                        "还原",
                                        ButtonVariant::AccentTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.lightbox_media_id = None;
                                        this.recover_cloud_media(
                                            rec_id.clone(),
                                            rec_tag.clone(),
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    ui_button(
                                        "lightbox-action-purge",
                                        if purge_confirming {
                                            "确认永久删除"
                                        } else {
                                            "永久删除"
                                        },
                                        ButtonVariant::DangerTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.request_confirm(purge_confirm_key.clone(), cx) {
                                            this.purge_cloud_media(
                                                purge_id.clone(),
                                                purge_tag.clone(),
                                                cx,
                                            );
                                        }
                                    })),
                                )
                            }),
                    ),
            )
            // 2. 中央媒体画布 + 左右圆形翻页按钮
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_12()
                    .pb_4()
                    .child(if let Some(p) = preview_path {
                        img(p)
                            .size_full()
                            .object_fit(gpui::ObjectFit::Contain)
                            .into_any_element()
                    } else {
                        div()
                            .text_size(px(14.0))
                            .text_color(palette.text_muted)
                            .child(if is_video {
                                "云端视频文件（下载到本地后即可调用系统播放器播放）"
                            } else {
                                "点击右上角「下载」即可获取完整高清原图到本地预览"
                            })
                            .into_any_element()
                    })
                    // 视频专属操作胶囊（避免将视频误提示为原图）
                    .when(is_video && !in_trash, |canvas| {
                        let open_video = downloaded_file.clone();
                        canvas.child(
                            div()
                                .absolute()
                                .bottom(px(28.0))
                                .px_4()
                                .py_2p5()
                                .rounded_full()
                                .bg(palette.elevated_bg)
                                .border_1()
                                .border_color(palette.border)
                                .shadow(vec![BoxShadow {
                                    color: rgba(0x00000028).into(),
                                    blur_radius: px(18.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(6.0)),
                                    inset: false,
                                }])
                                .flex()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(palette.text_secondary)
                                        .child(format!(
                                            "视频时长 {}",
                                            format_duration_sec(media.duration)
                                        )),
                                )
                                .child(if let Some(video_path) = open_video {
                                    ui_button(
                                        "lightbox-video-open-btn",
                                        "使用系统播放器打开",
                                        ButtonVariant::Primary,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            crate::host::file_manager::open_path(&video_path)
                                        {
                                            this.show_toast(
                                                format!("打开视频失败：{err}"),
                                                cx,
                                            );
                                        }
                                    }))
                                    .into_any_element()
                                } else {
                                    ui_button(
                                        "lightbox-video-dl-btn",
                                        if is_downloading {
                                            "正在下载视频…"
                                        } else {
                                            "下载视频到本地"
                                        },
                                        ButtonVariant::Primary,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.download_cloud_media(dl_media_cta.clone(), cx);
                                    }))
                                    .into_any_element()
                                }),
                        )
                    })
                    .when_some(prev_id, |canvas, pid| {
                        canvas.child(
                            div()
                                .id("lightbox-prev-circle")
                                .absolute()
                                .left(px(36.0))
                                .w(px(52.0))
                                .h(px(52.0))
                                .rounded_full()
                                .bg(nav_circle_bg)
                                .border_1()
                                .border_color(palette.border)
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.lightbox_media_id = Some(pid.clone());
                                    cx.notify();
                                }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon_svg(
                                    "icons/chevron_left.svg",
                                    20.0,
                                    palette.text_primary,
                                )),
                        )
                    })
                    .when_some(next_id, |canvas, nid| {
                        canvas.child(
                            div()
                                .id("lightbox-next-circle")
                                .absolute()
                                .right(px(36.0))
                                .w(px(52.0))
                                .h(px(52.0))
                                .rounded_full()
                                .bg(nav_circle_bg)
                                .border_1()
                                .border_color(palette.border)
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.lightbox_media_id = Some(nid.clone());
                                    cx.notify();
                                }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon_svg(
                                    "icons/chevron_right.svg",
                                    20.0,
                                    palette.text_primary,
                                )),
                        )
                    }),
            )
            // 3. 居中《信息》模态弹窗
            .when(self.lightbox_info_open, |root| {
                root.child(
                    div()
                        .id("lightbox-info-modal-backdrop")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x00000038))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.lightbox_info_open = false;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .id("lightbox-info-modal-card")
                                .occlude()
                                .w(px(336.0))
                                .p_6()
                                .rounded(px(16.0))
                                .bg(palette.elevated_bg)
                                .border_1()
                                .border_color(palette.border)
                                .shadow(vec![BoxShadow {
                                    color: rgba(0x0000002B).into(),
                                    blur_radius: px(28.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(8.0)),
                                    inset: false,
                                }])
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .text_size(px(18.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.text_primary)
                                        .child("信息"),
                                )
                                .child(Self::render_lightbox_kv(
                                    "名称",
                                    &media.file_name,
                                    palette,
                                ))
                                .child(Self::render_lightbox_kv(
                                    "拍摄时间",
                                    &format_timestamp_ms(media.date_taken),
                                    palette,
                                ))
                                .child(Self::render_lightbox_kv(
                                    "文件大小",
                                    &format_bytes(media.size),
                                    palette,
                                ))
                                .child(Self::render_lightbox_kv(
                                    "所属相册",
                                    &media.album_name,
                                    palette,
                                ))
                                .child(
                                    div()
                                        .pt_2()
                                        .w_full()
                                        .child(
                                            ui_button(
                                                "lightbox-info-ok-btn",
                                                "知道了",
                                                ButtonVariant::Primary,
                                                ButtonSize::Lg,
                                                palette,
                                            )
                                            .w_full()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.lightbox_info_open = false;
                                                cx.notify();
                                            })),
                                        ),
                                ),
                        ),
                )
            })
    }

    fn render_lightbox_kv(k: &str, v: &str, palette: ThemePalette) -> impl IntoElement {
        div()
            .w_full()
            .pb_2()
            .border_b_1()
            .border_color(palette.border)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .w(px(72.0))
                    .flex_shrink_0()
                    .text_size(px(12.5))
                    .text_color(palette.text_muted)
                    .child(k.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(palette.text_primary)
                    .child(v.to_string()),
            )
    }
}
