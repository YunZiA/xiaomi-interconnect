//! 弹窗固定标题和操作区，仅让跨版本更新日志在面板内滚动。

use gpui::{
    div, img, prelude::*, px, Context, Div, FontWeight, Render, Stateful, StyledImage, Window,
};

use super::UpdateModal;
use crate::application_api::{
    format_bytes, AvailableUpdate, InstallCapability, SystemApi, UpdateAvailabilityKind,
    UpdaterPhase, UpdaterView, VersionNoteBlock,
};
use crate::gpui_app::assets::app_icon;
use crate::gpui_app::components::{
    ui_button, ui_fraction_bar, ui_icon_button, ui_modal_dialog, ui_popover_backdrop,
    ui_popover_surface, ButtonSize, ButtonVariant, FocusScopeExt, IconButtonExt,
    FONT_BODY_COMPACT, FONT_CAPTION, FONT_PAGE_TITLE, RADIUS_CARD_SM, RADIUS_DIALOG,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::PageEvent;

impl Render for UpdateModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot(cx);
        let updater = &snapshot.updater;
        let Some(target) = updater.phase.target() else {
            return div().into_any_element();
        };
        if !self.shown_builds.contains(&target.build_id) {
            self.shown_builds.insert(target.build_id.clone());
        }
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let in_app = target.capability == InstallCapability::InAppRestart;
        let confirming = self.confirm.is_confirming(&target.build_id);
        let mut panel = ui_popover_surface("update-dialog", palette)
            .debug_selector(|| "update-dialog".into())
            .relative()
            .w(px(448.0))
            .rounded(px(RADIUS_DIALOG))
            .p_5()
            .gap_4()
            .text_size(px(FONT_BODY_COMPACT))
            .text_color(palette.text_secondary)
            .child(header(
                target,
                &updater.phase,
                &snapshot.app_version,
                palette,
            ))
            .child(
                ui_icon_button(
                    "update-close",
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .with_hint(
                    tr!(update::close_update_dialog),
                    palette,
                )
                .debug_selector(|| "update-close".into())
                .absolute()
                .top(px(10.))
                .right(px(10.))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::CloseUpdate))),
            );

        if !target.release_notes.is_empty() {
            panel = panel.child(notes(&target.release_notes, palette));
        }
        match &updater.phase {
            UpdaterPhase::Downloading {
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                panel = panel.child(progress(*downloaded_bytes, *total_bytes, palette));
            }
            UpdaterPhase::ReadyToInstall {
                install_command_hint,
                ..
            } => {
                let description = if confirming {
                    tr!(update::restart_warning)
                } else if in_app {
                    tr!(update::restart_to_update)
                } else {
                    tr!(update::open_package)
                };
                panel = panel
                    .child(
                        div()
                            .debug_selector(move || {
                                if confirming {
                                    "update-confirm"
                                } else {
                                    "update-ready"
                                }
                                .into()
                            })
                            .when(confirming, |line| line.text_color(palette.danger))
                            .child(description),
                    )
                    .when_some(install_command_hint.clone(), |el, hint| {
                        el.child(
                            div()
                                .id("update-copy-command")
                                .debug_selector(|| "update-copy-command".into())
                                .flex()
                                .gap_2()
                                .items_center()
                                .cursor_pointer()
                                .text_size(px(FONT_CAPTION))
                                .child(div().flex_1().min_w_0().truncate().child(hint.clone()))
                                .child(
                                    div()
                                        .text_color(palette.accent)
                                        .child(tr!(update::copy_install_command)),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_text_with_toast(
                                        hint.clone(),
                                        tr!(update::install_command_copied),
                                        cx,
                                    );
                                })),
                        )
                    });
            }
            _ => {}
        }

        let actions = self.actions(target, updater, palette, cx);
        let weak = cx.weak_entity();
        ui_popover_backdrop("update-backdrop", move |_, cx| {
            let _ = weak.update(cx, |_, cx| cx.emit(PageEvent::CloseUpdate));
        })
        .debug_selector(|| "update-backdrop".into())
        .bg(palette.scrim_light)
        .flex()
        .items_center()
        .justify_center()
        .focus_trap_scope(20, &self.trap_focus, cx)
        .child(ui_modal_dialog(
            "update-modal-dialog",
            tr!(common::software_update),
            panel.child(actions),
        ))
        .into_any_element()
    }
}

impl UpdateModal {
    fn actions(
        &self,
        target: &AvailableUpdate,
        updater: &UpdaterView,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let downloading = matches!(updater.phase, UpdaterPhase::Downloading { .. });
        let ready = matches!(updater.phase, UpdaterPhase::ReadyToInstall { .. });
        let in_app = target.capability == InstallCapability::InAppRestart;
        let show_ignore = !downloading
            && target.availability == UpdateAvailabilityKind::Upgrade
            && updater.ignored_build_id.as_deref() != Some(target.build_id.as_str());
        let (label, variant) = if downloading {
            (tr!(update::cancel_download), ButtonVariant::Subtle)
        } else if self.applying {
            (tr!(update::applying), ButtonVariant::Subtle)
        } else if ready && !in_app {
            (tr!(update::open_installer), ButtonVariant::Primary)
        } else if ready && self.confirm.is_confirming(&target.build_id) {
            (
                tr!(update::confirm_restart),
                ButtonVariant::DangerTint,
            )
        } else if ready {
            (
                tr!(update::restart_update),
                ButtonVariant::Primary,
            )
        } else if in_app {
            (tr!(update::update_now), ButtonVariant::Primary)
        } else {
            (
                tr!(update::download_installer),
                ButtonVariant::Primary,
            )
        };
        let later = ui_button(
            "update-later",
            if downloading {
                tr!(update::download_in_background)
            } else {
                tr!(update::later)
            },
            if downloading {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Subtle
            },
            ButtonSize::Lg,
            palette,
        )
        .debug_selector(|| "update-later".into())
        .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::CloseUpdate)));
        let action = ui_button("update-action", label, variant, ButtonSize::Lg, palette)
            .debug_selector(|| "update-action".into())
            .on_click(cx.listener(move |this, _, window, cx| {
                if downloading {
                    this.cancel_download(cx);
                } else if ready {
                    this.apply(window, cx);
                } else {
                    this.download(cx);
                }
            }));
        div()
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .when(show_ignore, |row| {
                row.child(
                    div()
                        .id("update-ignore")
                        .debug_selector(|| "update-ignore".into())
                        .cursor_pointer()
                        .text_size(px(FONT_CAPTION))
                        .hover(move |s| s.text_color(palette.text_primary))
                        .on_click(cx.listener(|this, _, _, cx| this.ignore(cx)))
                        .child(tr!(update::skip_this_version)),
                )
            })
            .child(div().flex_1())
            .children(if downloading {
                [action, later]
            } else {
                [later, action]
            })
    }
}

fn header(
    target: &AvailableUpdate,
    phase: &UpdaterPhase,
    current: &str,
    palette: ThemePalette,
) -> Div {
    let title = match phase {
        UpdaterPhase::Downloading { .. } => tr!(update::downloading_update),
        UpdaterPhase::ReadyToInstall { .. } => tr!(update::update_ready),
        _ if target.availability == UpdateAvailabilityKind::ChannelRollback => {
            tr!(common::switch_to_stable)
        }
        _ => tr!(update::update_available),
    };
    let url = target.html_url.clone();
    let published =
        chrono::NaiveDateTime::parse_from_str(&target.published_at, "%Y-%m-%d %H:%M:%S UTC")
            .map(|utc| {
                let local = utc.and_utc().with_timezone(&chrono::Local);
                local.format(tr!(date::published_on)).to_string()
            })
            .unwrap_or_else(|_| target.published_at.clone());
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .pr_8()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    img(app_icon())
                        .size(px(44.))
                        .rounded(px(RADIUS_CARD_SM))
                        .object_fit(gpui::ObjectFit::Contain),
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
                                .debug_selector(|| "update-heading".into())
                                .line_clamp(2)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(FONT_PAGE_TITLE))
                                .text_color(palette.text_primary)
                                .child(format!("{title} v{}", target.release_version)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_4()
                                .text_size(px(FONT_CAPTION))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .child(tr!(update::current_version, current)),
                                )
                                .when(target.asset_size > 0, |row| {
                                    row.child(div().flex_shrink_0().child(tr!(
                                        update::package_size,
                                        format_bytes(target.asset_size)
                                    )))
                                }),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(FONT_CAPTION))
                .child(div().truncate().child(published))
                .child(
                    div()
                        .id("update-release-notes-link")
                        .cursor_pointer()
                        .text_color(palette.accent)
                        .hover(|s| s.opacity(0.8))
                        .on_click(move |_, _, _| SystemApi::open_external_url(&url))
                        .child(tr!(update::release_notes)),
                ),
        )
}

fn progress(downloaded: u64, total: u64, palette: ThemePalette) -> Div {
    let mut bar = div()
        .debug_selector(|| "update-progress".into())
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .text_size(px(FONT_CAPTION));
    if total == 0 {
        return bar.child(tr!(update::downloaded_size, format_bytes(downloaded)));
    }
    let ratio = (downloaded as f32 / total as f32).min(1.);
    bar = bar.child(ui_fraction_bar(ratio, palette));
    bar.child(
        div()
            .flex()
            .justify_between()
            .child(format!(
                "{} / {}",
                format_bytes(downloaded),
                format_bytes(total)
            ))
            .child(format!("{:.0}%", ratio * 100.)),
    )
}

fn notes(blocks: &[VersionNoteBlock], palette: ThemePalette) -> Stateful<Div> {
    let mut list = div()
        .id("update-notes")
        .debug_selector(|| "update-notes".into())
        .w_full()
        .max_h(px(230.))
        .overflow_y_scroll()
        .p_3()
        .rounded(px(RADIUS_CARD_SM))
        .bg(palette.surface_subtle)
        .flex()
        .flex_col()
        .gap_1p5()
        .line_height(px(20.));
    for block in blocks {
        if blocks.len() > 1 {
            list = list.child(
                div()
                    .flex_shrink_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(block.version_label.clone()),
            );
        }
        for (index, group) in block.groups.iter().enumerate() {
            let category_label = match group.category.as_str() {
                "新增" => tr!(update::added).to_owned(),
                "修复" => tr!(update::fixed).to_owned(),
                "优化" => tr!(update::improved).to_owned(),
                "更新" => tr!(update::changed).to_owned(),
                other => other.to_owned(),
            };
            list = list.child(
                div()
                    .flex_shrink_0()
                    .when(index > 0, |heading| heading.mt_1p5())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if group.category == "新增" {
                        palette.accent
                    } else {
                        palette.text_primary
                    })
                    .child(category_label),
            );
            for item in &group.items {
                list = list.child(div().w_full().flex_shrink_0().child(item.clone()));
            }
        }
        if block.omitted_count > 0 {
            list = list.child(
                div()
                    .debug_selector(|| "update-notes-more".into())
                    .flex_shrink_0()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_muted)
                    .child(tr!(update::omitted_changes, block.omitted_count)),
            );
        }
    }
    list
}
