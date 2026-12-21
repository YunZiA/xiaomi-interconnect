//! 照片、视频、相册和回收站网格。

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_CAPTION_COMPACT, FONT_MD, FONT_XS, RADIUS_CARD, RADIUS_CARD_SM, RADIUS_MD, RADIUS_SM, RADIUS_XS};
use crate::gpui_app::components::{InputFrameStyle, ui_input_frame};
use super::{CloudGalleryTab, CloudGalleryView};
use super::super::{
    format_duration_sec, format_official_date_group, icon_svg, remain_days_from_delete_time,
};
use crate::gpui_app::assets::sidebar_icon;
use crate::gpui_app::backend::CloudMediaView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, SIDEBAR_WIDTH_PX, card_bg as comp_card_bg, reset_scroll,
    scroll_view, ui_button, ui_empty_state_card,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    Context, Focusable, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, StyledImage, div, img, prelude::*, px,
};

impl CloudGalleryView {
    pub(super) fn render_gallery_timeline_grid(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let only_videos = self.gallery_subtab == CloudGalleryTab::Videos;
        let filtered = self.active_gallery_media_list(cx);

        let mut groups: Vec<(String, Vec<CloudMediaView>)> = Vec::new();
        for media in &filtered {
            let day_label = format_official_date_group(media.date_taken);
            if let Some(last) = groups.last_mut().filter(|(d, _)| d == &day_label) {
                last.1.push(media.clone());
            } else {
                groups.push((day_label, vec![media.clone()]));
            }
        }

        let avail_w = (window_width - SIDEBAR_WIDTH_PX - 52.0).max(520.0);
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
                            .text_size(px(FONT_BODY_LG))
                            .text_color(palette.text_muted)
                            .child(if self.cloud_syncing(cx) {
                                "正在同步云相册…"
                            } else if only_videos {
                                "暂无视频"
                            } else {
                                "暂无照片"
                            }),
                    )
                })
                .children(
                    groups
                        .into_iter()
                        .enumerate()
                        .map(|(g_idx, (day_title, items))| {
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
                                                .text_size(px(FONT_BODY_LG))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(palette.text_primary)
                                                .child(day_title),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(FONT_CAPTION))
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
                                        .children(items.into_iter().enumerate().map(
                                            |(m_idx, media)| {
                                                self.render_gallery_square_tile(
                                                    g_idx * 1000 + m_idx,
                                                    tile_px,
                                                    media,
                                                    palette,
                                                    cx,
                                                )
                                            },
                                        )),
                                )
                        }),
                ),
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
            .rounded(px(RADIUS_XS))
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
            .child(if let Some(ref thumb_path) = media.local_thumb_path {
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
            })
            .when(is_video, |tile| {
                tile.child(
                    div()
                        .absolute()
                        .bottom_1()
                        .left_1()
                        .px_1p5()
                        .py_0p5()
                        .rounded_full()
                        .bg(palette.media_badge_scrim)
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(FONT_XS))
                        .text_color(gpui::white())
                        .child(icon_svg("icons/play.svg", 9.5, gpui::white()))
                        .child(format_duration_sec(media.duration)),
                )
            })
    }

    pub(super) fn render_gallery_albums_wall(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let albums = &self.cloud_snapshot(cx).albums;

        let avail_w = (window_width - SIDEBAR_WIDTH_PX - 52.0).max(520.0);
        let cols: usize = if avail_w >= 860.0 { 5 } else { 4 };
        let card_w = ((avail_w - 16.0 * (cols as f32 - 1.0)) / cols as f32).floor() - 1.0;
        let cover_w = (card_w - 20.0).max(112.0);

        div()
            .size_full()
            .flex()
            .flex_col()
            .when(self.album_create_open, |col| {
                col.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px_6()
                        .pt_1()
                        .pb_2p5()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            ui_input_frame(
                                InputFrameStyle::Compact,
                                palette,
                            )
                                .w(px(200.0))
                                .px_2p5()
                                .text_color(palette.text_primary)
                                .child(self.album_new_input.clone()),
                        )
                        .child(
                            ui_button(
                                "gal-wall-create-album-btn",
                                "创建",
                                ButtonVariant::Primary,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.create_cloud_album(cx);
                            })),
                        )
                        .child(
                            ui_button(
                                "gal-wall-cancel-album-btn",
                                "取消",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.album_create_open = false;
                                cx.notify();
                            })),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "gal-albums-wall-scroll",
                        div().w_full().px_6().pb_6().pt_1().gap_4().child(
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
                                    let confirming =
                                        self.confirm.as_deref() == Some(confirm_key.as_str());

                                    let cover_thumb = self
                                        .cloud_snapshot(cx)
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
                                        .rounded(px(RADIUS_CARD))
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
                                                .rounded(px(RADIUS_MD))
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
                                                        .text_size(px(FONT_MD))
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
                                                            .rounded(px(RADIUS_XS))
                                                            .hover(move |s| s.bg(palette.danger_bg))
                                                            .text_size(px(FONT_CAPTION_COMPACT))
                                                            .text_color(palette.danger)
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                |_, _, cx| cx.stop_propagation(),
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
                                                .text_size(px(FONT_CAPTION_COMPACT))
                                                .text_color(palette.text_muted)
                                                .child(format!("{} 项", alb.count)),
                                        )
                                })),
                        ),
                    )),
            )
    }

    pub(super) fn render_gallery_trash_grid(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let deleted = &self.cloud_snapshot(cx).deleted_medias;
        let card_bg = comp_card_bg(palette);

        let avail_w = (window_width - SIDEBAR_WIDTH_PX - 52.0).max(520.0);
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
                .when(!deleted.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(FONT_BODY_SM))
                            .text_color(palette.text_muted)
                            .child("最近删除内容最多保留 30 天，逾期将自动永久删除"),
                    )
                })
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
                            let confirming = self.confirm.as_deref() == Some(confirm_key.as_str());
                            let remain = remain_days_from_delete_time(media.delete_time);

                            div()
                                .id(("gal-trash-card", idx))
                                .w(px(card_w))
                                .p_2()
                                .rounded(px(RADIUS_CARD_SM))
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
                                        .rounded(px(RADIUS_SM))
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
                                                .text_size(px(FONT_CAPTION_COMPACT))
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
                                                .bg(palette.media_video_scrim)
                                                .text_size(px(FONT_XS))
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
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.recover_cloud_media(
                                                        rec_id.clone(),
                                                        rec_tag.clone(),
                                                        cx,
                                                    );
                                                }),
                                            ),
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
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    if this.request_confirm(confirm_key.clone(), cx)
                                                    {
                                                        this.purge_cloud_media(
                                                            purge_id.clone(),
                                                            purge_tag.clone(),
                                                            cx,
                                                        );
                                                    }
                                                }),
                                            ),
                                        ),
                                )
                        })),
                ),
        )
    }
}
