//! 照片、视频、相册和回收站网格。

use super::super::{
    display_album_name, format_duration_sec, format_official_date_group, icon_svg,
    remain_days_from_delete_time,
};
use super::{CloudGalleryTab, CloudGalleryView, PageLayout};
use crate::application_api::CloudMediaView;
use crate::gpui_app::assets::sidebar_icon;
use crate::gpui_app::components::tokens::{
    FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_CAPTION_COMPACT, FONT_MD, FONT_XS, RADIUS_CARD,
    RADIUS_CARD_SM, RADIUS_MD, RADIUS_SM, RADIUS_XS,
};
use crate::gpui_app::components::{
    card_bg as comp_card_bg, ui_button, ui_empty_state_card, virtual_scroll_list, ButtonSize,
    ButtonVariant,
};
use crate::gpui_app::components::{ui_input_frame, InputFrameStyle};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{
    div, img, prelude::*, px, Context, Focusable, InteractiveElement, IntoElement, MouseButton,
    ParentElement, StatefulInteractiveElement, Styled, StyledImage,
};

impl CloudGalleryView {
    pub(super) fn render_gallery_timeline_grid(
        &mut self,
        palette: ThemePalette,
        layout: PageLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let avail_w = layout.content_width.max(160.0);
        let cols: usize = if avail_w >= 920.0 {
            6
        } else if avail_w >= 640.0 {
            5
        } else {
            4
        };
        let gap_px = 4.0_f32;
        let tile_px = ((avail_w - gap_px * (cols as f32 - 1.0)) / cols as f32).floor() - 1.0;

        let anchor = self.timeline.state.logical_scroll_top();
        let first = self.index.rows.get(anchor.item_ix).map(|r| r.items.start);
        let changed = self.index.reflow(cols, tile_px);
        self.timeline.update(self.index.rows.len(), tile_px + gap_px, changed);
        if changed {
            if let Some(first) = first {
                let item_ix = self.index.rows.partition_point(|row| row.items.end <= first);
                self.timeline.state.scroll_to(gpui::ListOffset { item_ix, ..anchor });
            }
        }
        if self.index.rows.is_empty() {
            let title = if self.cloud_syncing(cx) {
                tr("正在同步云相册…", "Syncing cloud photos…")
            } else if self.gallery_subtab == CloudGalleryTab::Videos {
                tr("暂无视频", "No videos")
            } else {
                tr("暂无照片", "No photos")
            };
            return div()
                .w_full()
                .px(layout.inset)
                .child(ui_empty_state_card(title, "", true, palette))
                .into_any_element();
        }
        let snapshot = self.cloud_snapshot(cx);
        self.timeline.render("gal-timeline-grid-scroll", cx.processor(move |this, idx: usize, _, cx| {
            let row = &this.index.rows[idx];
            let media = |pos: usize| &snapshot.medias[this.index.order[pos]];
            div().w_full().px(layout.inset).pb(px(gap_px)).flex().flex_col()
                .when_some(row.group_count, |col, count| {
                    let day = format_official_date_group(media(row.items.start).date_taken);
                    let count_text = match current_locale() {
                        Locale::ZhCn => format!("{count} 项"),
                        Locale::EnUs => {
                            if count == 1 {
                                "1 item".into()
                            } else {
                                format!("{count} items")
                            }
                        }
                    };
                    col.child(
                        div().w_full().h(px(38.0)).flex().items_center().gap_2()
                            .child(div().text_size(px(FONT_BODY_LG))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.text_primary).child(day))
                            .child(div().text_size(px(FONT_CAPTION))
                                .text_color(palette.text_muted).child(count_text)),
                    )
                })
                .child(div().w_full().flex().gap(px(gap_px))
                    .children(row.items.clone().map(|pos| {
                        this.render_gallery_square_tile(pos, tile_px, media(pos), palette, cx)
                    })))
                .into_any_element()
        })).into_any_element()
    }

    fn render_gallery_square_tile(
        &self,
        tile_idx: usize,
        tile_px: f32,
        media: &CloudMediaView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        #[cfg(test)]
        self.tiles_built.set(self.tiles_built.get() + 1);
        let fid_click = media.file_id.clone();
        let is_video = media.media_type == "video";

        div()
            .id(("gal-sq-tile", tile_idx))
            .debug_selector(|| format!("gal-tile-{tile_idx}"))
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
            .child(if let Some(thumb) = self.thumbnail(media, cx) {
                img(thumb)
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
        layout: PageLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let snapshot = self.cloud_snapshot(cx);

        let avail_w = layout.content_width.max(160.0);
        let cols = if avail_w >= 860.0 {
            5
        } else {
            (avail_w / 144.0).floor().clamp(1.0, 4.0) as usize
        };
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
                        .px(layout.inset)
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
                                tr("创建", "Create"),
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
                                tr("取消", "Cancel"),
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
            .when(snapshot.albums.is_empty(), |col| {
                let title = if self.cloud_syncing(cx) {
                    tr("正在同步云相册…", "Syncing cloud photos…")
                } else {
                    tr("暂无相册", "No albums")
                };
                col.child(div().w_full().px(layout.inset).child(ui_empty_state_card(
                    title, "", true, palette,
                )))
            })
            .when(!snapshot.albums.is_empty(), |col| {
                col.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(virtual_scroll_list(
                        "gal-albums-wall-scroll",
                        snapshot.albums.len().div_ceil(cols),
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            range.map(|row| {
                                let end = ((row + 1) * cols).min(snapshot.albums.len());
                                let cards = (row * cols..end).map(|idx| {
                                    let alb = &snapshot.albums[idx];
                                    let aid = alb.album_id.clone();
                                    let del_aid = alb.album_id.clone();
                                    let del_tag = alb.tag.clone();
                                    let is_sys = alb.is_system;
                                    let confirm_key = format!("album_del:{del_aid}");
                                    let confirming =
                                        this.confirm.as_deref() == Some(confirm_key.as_str());

                                    let cover_thumb = this.index.covers.get(&aid)
                                        .and_then(|&i| snapshot.medias.get(i))
                                        .and_then(|media| this.thumbnail(media, cx));

                                    div()
                                        .id(("gal-album-card", idx))
                                        .debug_selector(|| format!("gal-album-{idx}"))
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
                                            this.timeline.top();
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
                                                        .child(
                                                            display_album_name(&alb.name)
                                                                .to_owned(),
                                                        ),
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
                                                                    cx.stop_propagation();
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
                                                                tr("确认删除", "Confirm")
                                                            } else {
                                                                tr("删除", "Delete")
                                                            }),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(FONT_CAPTION_COMPACT))
                                                .text_color(palette.text_muted)
                                                .child(match current_locale() {
                                                    Locale::ZhCn => format!("{} 项", alb.count),
                                                    Locale::EnUs => {
                                                        if alb.count == 1 {
                                                            "1 item".into()
                                                        } else {
                                                            format!("{} items", alb.count)
                                                        }
                                                    }
                                                }),
                                        )
                                });
                                div()
                                    .w_full()
                                    .px(layout.inset)
                                    .h(px(cover_w + 98.0))
                                    .flex()
                                    .items_start()
                                    .gap_4()
                                    .children(cards)
                                    .into_any_element()
                            }).collect()
                        }),
                    )),
                )
            })
    }

    pub(super) fn render_gallery_trash_grid(
        &self,
        palette: ThemePalette,
        layout: PageLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snapshot = self.cloud_snapshot(cx);
        let count = snapshot.deleted_medias.len();
        let card_bg = comp_card_bg(palette);

        let avail_w = layout.content_width.max(160.0);
        let cols = if avail_w >= 860.0 {
            5
        } else {
            (avail_w / 160.0).floor().clamp(1.0, 4.0) as usize
        };
        let card_w = ((avail_w - 12.0 * (cols as f32 - 1.0)) / cols as f32).floor() - 1.0;
        let thumb_w = (card_w - 16.0).max(108.0);

        let panel = div().size_full().flex().flex_col().pb_3().gap_4();
        if count == 0 {
            return panel.px(layout.inset).child(ui_empty_state_card(
                tr("暂无删除的内容", "No Deleted Items"),
                tr(
                    "最近删除的照片和视频将在此保留 30 天",
                    "Deleted photos and videos are kept here for 30 days",
                ),
                false,
                palette,
            ));
        }
        let list = virtual_scroll_list(
            "gal-trash-grid-scroll",
            count.div_ceil(cols),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|row| {
                        let end = ((row + 1) * cols).min(count);
                        let cards = (row * cols..end).map(|idx| {
                            let media = &snapshot.deleted_medias[idx];
                            let view_id = media.file_id.clone();
                            let rec_id = media.file_id.clone();
                            let rec_tag = media.tag.clone();
                            let purge_id = media.file_id.clone();
                            let purge_tag = media.tag.clone();
                            let confirm_key = format!("media_purge:{purge_id}");
                            let confirming = this.confirm.as_deref() == Some(confirm_key.as_str());
                            let remain = remain_days_from_delete_time(media.delete_time);

                            div()
                                .id(("gal-trash-card", idx))
                                .debug_selector(|| format!("gal-trash-{idx}"))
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
                                        .child(if let Some(thumb) = this.thumbnail(media, cx) {
                                            img(thumb)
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
                                                .child(match current_locale() {
                                                    Locale::ZhCn => format!("还剩 {remain} 天"),
                                                    Locale::EnUs => format!("{remain}d left"),
                                                }),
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
                                                tr("还原", "Restore"),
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
                                                if confirming {
                                                    tr("确认", "Confirm")
                                                } else {
                                                    tr("永久删除", "Delete")
                                                },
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
                        });
                        div()
                            .w_full()
                            .px(layout.inset)
                            .h(px(thumb_w + 68.0))
                            .flex()
                            .items_start()
                            .gap_3()
                            .children(cards)
                            .into_any_element()
                    })
                    .collect()
            }),
        );
        panel
            .child(
                div()
                    .px(layout.inset)
                    .flex_shrink_0()
                    .text_size(px(FONT_BODY_SM))
                    .text_color(palette.text_muted)
                    .child(tr(
                        "最近删除内容最多保留 30 天，逾期将自动永久删除",
                        "Recently deleted items are kept for up to 30 days before permanent removal",
                    )),
            )
            .child(div().flex_1().min_h_0().w_full().child(list))
    }
}
