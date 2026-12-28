//! `关于`分页：品牌与服务状态、软件更新、项目开源信息及后台退出控制。

use gpui::{
    div, img, point, prelude::*, px, svg, App, BoxShadow, ClickEvent, Context, Div,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, StyledImage, Svg, Window,
};

use super::{
    layout::{card, card_action_button},
    ControlCenterModal,
};
use crate::application_api::{
    SystemApi, UpdateAvailabilityKind, UpdateChannel, UpdaterPhase, UpdaterView,
    PROJECT_AUTHOR_NAME, PROJECT_AUTHOR_URL,
    PROJECT_CONTRIBUTORS_URL, PROJECT_LICENSE_NAME, PROJECT_LICENSE_URL, PROJECT_RELEASES_URL,
    PROJECT_REPO_DISPLAY, PROJECT_REPO_URL,
};
use crate::gpui_app::assets::{app_icon, embedded_image_source};
use crate::gpui_app::components::tokens::{
    FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_CAPTION_COMPACT, FONT_DEVICE_NAME,
    RADIUS_CARD_SM,
};
use crate::gpui_app::components::{
    ui_section_label, ui_segmented_control, ui_switch_row, SegmentedOption, SegmentedSize,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::PageEvent;

/// 品牌卡右侧的后台协同服务状态，集中派生胶囊文案、圆点与底色。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServiceBadgeState {
    Running,
    Paused,
    Stopped,
}

/// 品牌区后台运行状态胶囊，以语义圆点与简短标签区分服务状态。
fn status_pill(state: ServiceBadgeState, palette: ThemePalette) -> Div {
    let (label, bg, fg, dot) = match state {
        ServiceBadgeState::Running => (
            crate::i18n::tr("运行中", "Running"),
            palette.connected_bg,
            palette.connected,
            palette.connected,
        ),
        ServiceBadgeState::Paused => (
            crate::i18n::tr("已暂停", "Paused"),
            palette.subtle_btn_bg,
            palette.text_secondary,
            palette.offline_dot,
        ),
        ServiceBadgeState::Stopped => (
            crate::i18n::tr("未运行", "Stopped"),
            palette.subtle_btn_bg,
            palette.text_muted,
            palette.offline_dot,
        ),
    };

    div()
        .debug_selector(|| "about-service-status".into())
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(24.0))
        .px_2p5()
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .gap_1p5()
        .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(dot))
        .child(
            div()
                .text_size(px(FONT_CAPTION_COMPACT))
                .line_height(px(16.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(fg)
                .child(label),
        )
}

/// 整行点击项的行尾 16px 轻量图标，随行悬停同步提亮。
fn trailing_indicator(icon_path: &'static str, group_name: &'static str, palette: ThemePalette) -> Svg {
    svg()
        .path(icon_path)
        .size(px(16.))
        .flex_shrink_0()
        .text_color(palette.text_muted)
        .group_hover(group_name, move |s| s.text_color(palette.text_primary))
}

impl ControlCenterModal {
    pub(super) fn render_control_tab_about(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let quit_confirming = self.confirm.as_deref() == Some("ctrl_shutdown_daemon");
        let snapshot = self.snapshot(cx);
        let service_state = if !snapshot.cross_device_flow_enabled {
            ServiceBadgeState::Paused
        } else if snapshot.service_running {
            ServiceBadgeState::Running
        } else {
            ServiceBadgeState::Stopped
        };
        let brand_subtitle = format!("v{}", snapshot.app_version);
        let version_value = format!("v{} ({})", snapshot.app_version, snapshot.build_id);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(self.render_about_brand_card(service_state, brand_subtitle, palette, cx))
            .child(self.render_about_updater_section(&snapshot.updater, palette, cx))
            .child(self.render_about_project_section(version_value, palette, cx))
            .child(
                card_action_button(
                    "ctrl-shutdown-daemon-btn",
                    crate::i18n::tr("停止并退出", "Stop and Quit"),
                    crate::i18n::tr("确认退出", "Confirm Quit"),
                    quit_confirming,
                    palette,
                )
                .debug_selector(|| "settings-quit".into())
                .on_click(cx.listener(|this, _, window, cx| {
                    if !this.request_confirm("ctrl_shutdown_daemon", cx) {
                        return;
                    }
                    this.client.system().shutdown();
                    window.remove_window();
                    cx.quit();
                })),
            )
    }

    fn render_about_brand_card(
        &self,
        service_state: ServiceBadgeState,
        subtitle: String,
        palette: ThemePalette,
        cx: &App,
    ) -> Div {
        card(palette)
            .debug_selector(|| "about-brand-card".into())
            .h(px(76.0))
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .debug_selector(|| "about-brand-icon".into())
                            .size(px(44.0))
                            .flex_shrink_0()
                            .rounded(px(RADIUS_CARD_SM))
                            .border_1()
                            .border_color(palette.surface_hover)
                            .shadow(vec![BoxShadow {
                                color: palette.shadow_sm,
                                blur_radius: px(6.0),
                                spread_radius: px(0.0),
                                offset: point(px(0.0), px(2.0)),
                                inset: false,
                            }])
                            .child(
                                img(embedded_image_source(app_icon().as_ref(), cx))
                                    .size_full()
                                    .rounded(px(RADIUS_CARD_SM))
                                    .object_fit(gpui::ObjectFit::Cover),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .debug_selector(|| "about-brand-title".into())
                                    .truncate()
                                    .text_size(px(FONT_DEVICE_NAME))
                                    .line_height(px(22.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child(crate::i18n::common::app_name()),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "about-brand-version".into())
                                    .truncate()
                                    .text_size(px(FONT_CAPTION))
                                    .line_height(px(16.0))
                                    .text_color(palette.text_secondary)
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(status_pill(service_state, palette))
    }

    fn render_about_updater_section(
        &self,
        updater: &UpdaterView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let channel = updater.channel;
        let auto_check = updater.auto_check_enabled;
        let auto_download = updater.auto_download_enabled;

        let channel_options = [UpdateChannel::Release, UpdateChannel::Nightly]
            .into_iter()
            .enumerate()
            .map(|(idx, ch)| SegmentedOption {
                id: ("ctrl-update-channel-seg", idx).into(),
                label: ch.label().into(),
                selected: channel == ch,
                on_click: Box::new(cx.listener(move |this, _, _, cx| {
                    if this.snapshot(cx).updater.channel == ch {
                        return;
                    }
                    this.pending_update_check = Some(ch);
                    let client = this.client.clone();
                    cx.spawn(async move |this, cx| {
                        if let Err(err) = client.updater().set_channel(ch).await {
                            let _ = this.update(cx, |this, cx| {
                                this.pending_update_check = None;
                                let msg = match crate::i18n::current_locale() {
                                    crate::i18n::Locale::ZhCn => format!("切换更新通道失败：{err}"),
                                    crate::i18n::Locale::EnUs => {
                                        format!("Failed to switch update channel: {err}")
                                    }
                                };
                                this.show_toast(msg, cx);
                            });
                        }
                    })
                    .detach();
                })),
            })
            .collect();

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(
                crate::i18n::tr("软件更新", "Software Update"),
                palette,
            ))
            .child(
                card(palette)
                    .child(self.render_check_update_row(updater, palette, cx))
                    .child(
                        div()
                            .w_full()
                            .min_h(px(48.0))
                            .py_2()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .border_b_1()
                            .border_color(palette.surface_hover)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(FONT_BODY_LG))
                                            .text_color(palette.text_primary)
                                            .child(crate::i18n::tr("更新通道", "Update Channel")),
                                    )
                                    .when(updater.installed_is_dev_source, |col| {
                                        col.child(
                                            div()
                                                .truncate()
                                                .text_size(px(FONT_CAPTION))
                                                .text_color(palette.text_secondary)
                                                .child(crate::i18n::tr(
                                                    "当前为本地开发构建",
                                                    "Local development build",
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                ui_segmented_control(
                                    SegmentedSize::Md,
                                    false,
                                    palette,
                                    channel_options,
                                )
                                .debug_selector(|| "settings-update-channel".into())
                                .bg(palette.subtle_btn_hover),
                            ),
                    )
                    .child(ui_switch_row(
                        "ctrl-auto-check-update-switch",
                        crate::i18n::tr("自动检查更新", "Automatically Check for Updates"),
                        None,
                        auto_check,
                        false,
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            let next = !this.snapshot(cx).updater.auto_check_enabled;
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                if let Err(err) = client.updater().set_auto_check(next).await {
                                    let _ = this.update(cx, |this, cx| {
                                        let msg = match crate::i18n::current_locale() {
                                            crate::i18n::Locale::ZhCn => {
                                                format!("保存自动检查设置失败：{err}")
                                            }
                                            crate::i18n::Locale::EnUs => {
                                                format!("Failed to save auto-check setting: {err}")
                                            }
                                        };
                                        this.show_toast(msg, cx);
                                    });
                                }
                            })
                            .detach();
                        }),
                    ))
                    .child(ui_switch_row(
                        "ctrl-auto-download-update-switch",
                        crate::i18n::tr("后台自动下载更新", "Download Updates in Background"),
                        None,
                        auto_download,
                        true,
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            let next = !this.snapshot(cx).updater.auto_download_enabled;
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                if let Err(err) = client.updater().set_auto_download(next).await {
                                    let _ = this.update(cx, |this, cx| {
                                        let msg = match crate::i18n::current_locale() {
                                            crate::i18n::Locale::ZhCn => {
                                                format!("保存自动下载设置失败：{err}")
                                            }
                                            crate::i18n::Locale::EnUs => {
                                                format!(
                                                    "Failed to save auto-download setting: {err}"
                                                )
                                            }
                                        };
                                        this.show_toast(msg, cx);
                                    });
                                }
                            })
                            .detach();
                        }),
                    )),
            )
    }

    /// 手动检查也可能得到本地开发版、已忽略版本或切回正式版的结果，均允许主动查看。
    pub(super) fn finish_update_check(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.snapshot(cx);
        let updater = &snapshot.updater;
        if self.pending_update_check != Some(updater.channel)
            || matches!(updater.phase, UpdaterPhase::Idle | UpdaterPhase::Checking)
        {
            return;
        }
        self.pending_update_check = None;
        if updater.phase.target().is_some() {
            cx.emit(PageEvent::OpenUpdate);
        }
    }

    fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        self.pending_update_check = Some(self.snapshot(cx).updater.channel);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            if let Err(err) = client.updater().check_now().await {
                let _ = this.update(cx, |this, cx| {
                    this.pending_update_check = None;
                    let msg = match crate::i18n::current_locale() {
                        crate::i18n::Locale::ZhCn => format!("发起检查更新失败：{err}"),
                        crate::i18n::Locale::EnUs => format!("Failed to check for updates: {err}"),
                    };
                    this.show_toast(msg, cx);
                });
            }
        })
        .detach();
    }

    /// 有更新时整行重新打开弹窗，保留独立的重新检查入口，避免覆盖在途下载或就绪安装包。
    fn render_check_update_row(
        &self,
        updater: &UpdaterView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let checking = matches!(updater.phase, UpdaterPhase::Checking);
        let (status_text, status_color) = match &updater.phase {
            UpdaterPhase::Checking => (
                crate::i18n::tr("正在检查…", "Checking…"),
                palette.text_secondary,
            ),
            UpdaterPhase::UpToDate => (
                crate::i18n::tr("当前已是最新版本", "Up to date"),
                palette.connected,
            ),
            UpdaterPhase::NoPublishedRelease => (
                crate::i18n::tr("当前通道暂无发布版本", "No release on this channel"),
                palette.text_secondary,
            ),
            UpdaterPhase::Error { .. } => (
                crate::i18n::tr("重试", "Retry"),
                palette.text_secondary,
            ),
            UpdaterPhase::Idle => ("", palette.text_secondary),
            UpdaterPhase::Available(target) => match target.availability {
                UpdateAvailabilityKind::Upgrade => (
                    crate::i18n::tr("查看新版本", "View Update"),
                    palette.accent,
                ),
                UpdateAvailabilityKind::ChannelRollback => (
                    crate::i18n::tr("可切回正式版", "Switch to Stable"),
                    palette.accent,
                ),
            },
            UpdaterPhase::Downloading { .. } => (
                crate::i18n::tr("查看下载进度", "View Progress"),
                palette.accent,
            ),
            UpdaterPhase::ReadyToInstall { .. } => (
                crate::i18n::tr("更新已就绪", "Ready to Install"),
                palette.accent,
            ),
        };
        let error_info = match &updater.phase {
            UpdaterPhase::Error {
                message,
                fallback_url,
            } => Some((message.clone(), fallback_url.clone())),
            _ => None,
        };

        div()
            .id("ctrl-check-update-row")
            .debug_selector(|| "settings-check-update".into())
            .w_full()
            .min_h(px(48.0))
            .py_2p5()
            .border_b_1()
            .border_color(palette.surface_hover)
            .flex()
            .items_center()
            .gap_3()
            .when(!checking, |row| {
                row.group("about-check-row")
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.snapshot(cx).updater.phase.target().is_some() {
                            cx.emit(PageEvent::OpenUpdate);
                        } else {
                            this.check_for_updates(cx);
                        }
                    }))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(FONT_BODY_LG))
                            .text_color(palette.text_primary)
                            .child(crate::i18n::tr("检查更新", "Check for Updates")),
                    )
                    .when_some(error_info, |col, (message, fallback_url)| {
                        let err_line = match crate::i18n::current_locale() {
                            crate::i18n::Locale::ZhCn => format!("更新失败：{message}"),
                            crate::i18n::Locale::EnUs => format!("Update failed: {message}"),
                        };
                        col.child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap_1p5()
                                .text_size(px(FONT_CAPTION))
                                .child(div().text_color(palette.danger).child(err_line))
                                .child(
                                    div()
                                        .id("ctrl-open-releases-error")
                                        .cursor_pointer()
                                        .text_color(palette.accent)
                                        .hover(|s| s.opacity(0.8))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            SystemApi::open_external_url(&fallback_url);
                                        })
                                        .child(crate::i18n::tr("打开发布页", "Open Releases")),
                                ),
                        )
                    }),
            )
            .when(matches!(updater.phase, UpdaterPhase::Available(_)), |row| {
                row.child(
                    div()
                        .id("ctrl-recheck-update")
                        .cursor_pointer()
                        .text_size(px(FONT_BODY_SM))
                        .text_color(palette.text_secondary)
                        .hover(move |s| s.text_color(palette.text_primary))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.check_for_updates(cx);
                        }))
                        .child(crate::i18n::tr("重新检查", "Recheck")),
                )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .when(!status_text.is_empty(), |right| {
                        right.child(
                            div()
                                .text_size(px(FONT_BODY_SM))
                                .text_color(status_color)
                                .child(status_text),
                        )
                    })
                    .when(!checking, |right| {
                        right.child(trailing_indicator(
                            "icons/chevron_right.svg",
                            "about-check-row",
                            palette,
                        ))
                    }),
            )
    }

    fn render_about_project_section(
        &self,
        version_value: String,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let version_to_copy = version_value.clone();
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(
                crate::i18n::tr("项目", "Project"),
                palette,
            ))
            .child(
                card(palette)
                    .child(Self::about_action_row(
                        "about-version-row",
                        "about-version-group",
                        "about-version-copy",
                        crate::i18n::tr("当前版本", "Version"),
                        version_value,
                        "icons/copy.svg",
                        false,
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.services.copy_text_with_toast(
                                version_to_copy.clone(),
                                crate::i18n::tr("已复制版本信息", "Version copied"),
                                cx,
                            );
                        }),
                    ))
                    .child(Self::about_action_row(
                        "about-changelog-row",
                        "about-changelog-group",
                        "about-changelog-link",
                        crate::i18n::tr("更新日志", "Changelog"),
                        String::new(),
                        "icons/chevron_right.svg",
                        false,
                        palette,
                        |_, _, _| SystemApi::open_external_url(PROJECT_RELEASES_URL),
                    ))
                    .child(Self::about_action_row(
                        "about-repo-row",
                        "about-repo-group",
                        "about-repo-link",
                        crate::i18n::tr("开源仓库", "Repository"),
                        PROJECT_REPO_DISPLAY.to_owned(),
                        "icons/chevron_right.svg",
                        false,
                        palette,
                        |_, _, _| SystemApi::open_external_url(PROJECT_REPO_URL),
                    ))
                    .child(Self::about_action_row(
                        "about-license-row",
                        "about-license-group",
                        "about-license-link",
                        crate::i18n::tr("开源协议", "License"),
                        PROJECT_LICENSE_NAME.to_owned(),
                        "icons/chevron_right.svg",
                        false,
                        palette,
                        |_, _, _| SystemApi::open_external_url(PROJECT_LICENSE_URL),
                    ))
                    .child(Self::about_action_row(
                        "about-author-row",
                        "about-author-group",
                        "about-author-link",
                        crate::i18n::tr("作者", "Author"),
                        PROJECT_AUTHOR_NAME.to_owned(),
                        "icons/chevron_right.svg",
                        false,
                        palette,
                        |_, _, _| SystemApi::open_external_url(PROJECT_AUTHOR_URL),
                    ))
                    .child(Self::about_action_row(
                        "about-contributors-row",
                        "about-contributors-group",
                        "about-contributors-link",
                        crate::i18n::tr("贡献者", "Contributors"),
                        String::new(),
                        "icons/chevron_right.svg",
                        true,
                        palette,
                        |_, _, _| SystemApi::open_external_url(PROJECT_CONTRIBUTORS_URL),
                    )),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn about_action_row(
        row_id: &'static str,
        group_name: &'static str,
        selector: &'static str,
        label: &'static str,
        value: String,
        icon_path: &'static str,
        is_last: bool,
        palette: ThemePalette,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        div()
            .id(row_id)
            .debug_selector(move || selector.into())
            .group(group_name)
            .w_full()
            .h(px(48.0))
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .when(!is_last, |r| {
                r.border_b_1().border_color(palette.surface_hover)
            })
            .on_click(on_click)
            .child(
                div()
                    .flex_shrink_0()
                    .mr_1()
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .text_size(px(FONT_BODY_SM))
                    .text_color(palette.text_secondary)
                    .group_hover(group_name, move |s| s.text_color(palette.text_primary))
                    .child(value),
            )
            .child(trailing_indicator(icon_path, group_name, palette))
    }
}
