//! 全屏媒体预览与信息面板。

use super::super::{
    display_album_name, format_bytes, format_duration_sec, format_official_date_group,
    format_timestamp_ms, icon_svg,
};
use super::{CloudGalleryView, PageLayout};
use crate::application_api::{CloudMediaView, SystemApi};
use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_BODY_LG, FONT_BODY_SM, FONT_TITLE, RADIUS_DIALOG,
};
use crate::gpui_app::components::{
    ui_button, ui_kv_row, ui_popover_backdrop, ui_popover_surface, ButtonSize, ButtonVariant,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};
use chrono::{Local, TimeZone, Timelike};
use gpui::{
    div, img, point, prelude::*, px, BoxShadow, Context, InteractiveElement, IntoElement,
    MouseButton, ParentElement, StatefulInteractiveElement, Styled, StyledImage,
};

impl CloudGalleryView {
    /// 全屏媒体预览灯箱（翻页顺序严格遵循当前激活的筛选/相册/回收站列表，支持视频播放提示与窗口拖拽）。
    pub(super) fn render_gallery_lightbox_overlay(
        &self,
        media: CloudMediaView,
        palette: ThemePalette,
        layout: PageLayout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snapshot = self.cloud_snapshot(cx);
        let neighbor = |delta| self.index.media(&snapshot, &media.file_id, delta)
            .map(|m| m.file_id.clone());
        let prev_id = neighbor(-1);
        let next_id = neighbor(1);

        let date_top = format_official_date_group(media.date_taken);
        let time_bottom = Local
            .timestamp_millis_opt(media.date_taken)
            .single()
            .map(|dt| format!("{:02}:{:02}", dt.hour(), dt.minute()))
            .unwrap_or_else(|| "00:00".to_string());

        let is_video = media.media_type == "video";
        let in_trash = media.delete_time > 0;
        let is_downloading = self.gallery_busy_id.as_deref() == Some(media.file_id.as_str());
        let downloaded_file = media.local_download_path.clone().filter(|p| p.is_file());

        let dl_media = media.clone();
        let dl_media_cta = media.clone();
        let del_id = media.file_id.clone();
        let del_tag = media.tag.clone();
        let purge_id = media.file_id.clone();
        let purge_tag = media.tag.clone();
        let rec_id = media.file_id.clone();
        let rec_tag = media.tag.clone();
        let purge_confirm_key = format!("media_purge:{del_id}");
        let purge_confirming = self.confirm.as_deref() == Some(purge_confirm_key.as_str());

        let preview_path = media
            .local_download_path
            .clone()
            .filter(|p| p.is_file() && !is_video)
            .map(gpui::ImageSource::from)
            .or_else(|| self.thumbnail(&media, cx));

        let nav_circle_bg = palette.nav_circle_bg;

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
                layout.bar()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                ui_button(
                                    "lightbox-back-button",
                                    tr("返回", "Back"),
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.lightbox_info_open = false;
                                        this.lightbox_media_id = None;
                                        this.confirm.clear();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(FONT_TITLE))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(palette.text_primary)
                                            .child(date_top),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(FONT_BODY_COMPACT))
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
                                    tr("信息", "Info"),
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.lightbox_info_open = !this.lightbox_info_open;
                                        cx.notify();
                                    },
                                )),
                            )
                            .when(!in_trash, |row| {
                                row.child(
                                    ui_button(
                                        "lightbox-action-download",
                                        if is_downloading {
                                            tr("下载中…", "Downloading…")
                                        } else {
                                            tr("下载", "Download")
                                        },
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.download_cloud_media(dl_media.clone(), cx);
                                        },
                                    )),
                                )
                                .child(
                                    ui_button(
                                        "lightbox-action-delete",
                                        tr("删除", "Delete"),
                                        ButtonVariant::DangerTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.lightbox_info_open = false;
                                            this.delete_cloud_media(
                                                del_id.clone(),
                                                del_tag.clone(),
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            })
                            .when(in_trash, |row| {
                                row.child(
                                    ui_button(
                                        "lightbox-action-recover",
                                        tr("还原", "Restore"),
                                        ButtonVariant::AccentTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.lightbox_media_id = None;
                                            this.recover_cloud_media(
                                                rec_id.clone(),
                                                rec_tag.clone(),
                                                cx,
                                            );
                                        },
                                    )),
                                )
                                .child(
                                    ui_button(
                                        "lightbox-action-purge",
                                        if purge_confirming {
                                            tr("确认永久删除", "Confirm Permanent Delete")
                                        } else {
                                            tr("永久删除", "Delete Permanently")
                                        },
                                        ButtonVariant::DangerTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            if this.request_confirm(purge_confirm_key.clone(), cx) {
                                                this.purge_cloud_media(
                                                    purge_id.clone(),
                                                    purge_tag.clone(),
                                                    cx,
                                                );
                                            }
                                        },
                                    )),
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
                            .text_size(px(FONT_BODY_LG))
                            .text_color(palette.text_muted)
                            .child(if is_video {
                                tr(
                                    "云端视频文件（下载到本地后即可调用系统播放器播放）",
                                    "Cloud video (download locally to play in your system player)",
                                )
                            } else {
                                tr(
                                    "点击右上角「下载」即可获取完整高清原图到本地预览",
                                    "Click Download in the top right to save and preview the full-resolution image",
                                )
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
                                .shadow(vec![BoxShadow {
                                    color: palette.shadow_md,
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
                                        .text_size(px(FONT_BODY_SM))
                                        .text_color(palette.text_secondary)
                                        .child(match current_locale() {
                                            Locale::ZhCn => format!(
                                                "视频时长 {}",
                                                format_duration_sec(media.duration)
                                            ),
                                            Locale::EnUs => format!(
                                                "Duration {}",
                                                format_duration_sec(media.duration)
                                            ),
                                        }),
                                )
                                .child(if let Some(video_path) = open_video {
                                    ui_button(
                                        "lightbox-video-open-btn",
                                        tr("使用系统播放器打开", "Open in System Player"),
                                        ButtonVariant::Primary,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            SystemApi::open_local_path(&video_path)
                                        {
                                            this.show_toast(
                                                match current_locale() {
                                                    Locale::ZhCn => format!("打开视频失败：{err}"),
                                                    Locale::EnUs => {
                                                        format!("Failed to open video: {err}")
                                                    }
                                                },
                                                cx,
                                            );
                                        }
                                    }))
                                    .into_any_element()
                                } else {
                                    ui_button(
                                        "lightbox-video-dl-btn",
                                        if is_downloading {
                                            tr("正在下载视频…", "Downloading video…")
                                        } else {
                                            tr("下载视频到本地", "Download Video")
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
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                let weak = cx.weak_entity();
                root.child(
                    ui_popover_backdrop("lightbox-info-modal-backdrop", move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.lightbox_info_open = false;
                            cx.notify();
                        });
                    })
                    .bg(palette.scrim_light)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        ui_popover_surface("lightbox-info-modal-card", palette)
                            .w(px(336.0))
                            .p_6()
                            .rounded(px(RADIUS_DIALOG))
                            .gap_2()
                            .child(
                                div()
                                    .pb_1()
                                    .text_size(px(18.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_primary)
                                    .child(tr("信息", "Info")),
                            )
                            .child(ui_kv_row(
                                tr("名称", "Name"),
                                &media.file_name,
                                palette,
                                false,
                            ))
                            .child(ui_kv_row(
                                tr("拍摄时间", "Captured"),
                                &format_timestamp_ms(media.date_taken),
                                palette,
                                false,
                            ))
                            .child(ui_kv_row(
                                tr("文件大小", "File Size"),
                                &format_bytes(media.size),
                                palette,
                                false,
                            ))
                            .child(ui_kv_row(
                                tr("所属相册", "Album"),
                                display_album_name(&media.album_name),
                                palette,
                                true,
                            ))
                            .child(
                                div().pt_2().w_full().child(
                                    ui_button(
                                        "lightbox-info-ok-btn",
                                        tr("知道了", "OK"),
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
}
