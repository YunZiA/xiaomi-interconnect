//! 确认窗的鼠标和键盘共用操作入口。每次激活都从当前阶段读取路径，避免沿用上一帧的结果。

use std::path::PathBuf;

use gpui::{div, prelude::*, px, Context, Div, SharedString, Window};

use super::{ConfirmPhase, MiShareConfirmWindow};
use crate::gpui_app::components::{
    ui_button, ButtonSize, ButtonVariant, FocusableControlExt, FONT_BODY_COMPACT, RADIUS_CARD_SM,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::mishare_window::AcceptOrOpenMiShare;
use crate::i18n::tr;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Dismiss,
    AcceptOrOpen,
    OpenFolder,
    History,
}

impl MiShareConfirmWindow {
    pub(super) fn activate(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        // 接受后按钮会退出焦点树，先将快捷键交还给窗口。
        window.focus(&self.focus_handle, cx);
        match (action, &self.phase) {
            (Action::Dismiss, _) => self.reject_and_quit(cx),
            (Action::AcceptOrOpen, ConfirmPhase::Confirming) => self.accept_and_track_progress(cx),
            (Action::AcceptOrOpen | Action::OpenFolder, ConfirmPhase::Completed { saved_path }) => {
                let dir = saved_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.current_save_dir());
                let target = match action {
                    Action::OpenFolder => dir.clone(),
                    _ => saved_path.clone(),
                };
                self.open_path_or_fail(&target, Some(saved_path.clone()), dir, true, cx);
            }
            (
                Action::AcceptOrOpen,
                ConfirmPhase::Failed {
                    saved_path: Some(file),
                    save_dir,
                    ..
                },
            ) => {
                let file = file.clone();
                self.open_path_or_fail(&file, Some(file.clone()), save_dir.clone(), true, cx);
            }
            (
                Action::OpenFolder,
                ConfirmPhase::Failed {
                    saved_path,
                    save_dir,
                    ..
                },
            ) => {
                let dir = save_dir.clone();
                self.open_path_or_fail(&dir, saved_path.clone(), dir.clone(), false, cx);
            }
            (
                Action::History,
                ConfirmPhase::Failed {
                    saved_path,
                    save_dir,
                    ..
                },
            ) => {
                self.view_records(save_dir.clone(), saved_path.clone(), cx);
            }
            _ => {}
        }
    }

    pub(super) fn action_row(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let compact = matches!(self.phase, ConfirmPhase::Failed { .. });
        let button = |index: usize,
                      id: &'static str,
                      label: SharedString,
                      variant: ButtonVariant,
                      action: Action| {
            let weak = cx.weak_entity();
            let primary = variant == ButtonVariant::Primary;
            ui_button(id, label, variant, ButtonSize::Lg, palette)
                .debug_selector(move || id.into())
                .flex_1()
                .min_w_0()
                .px_1()
                .h_full()
                .rounded(px(RADIUS_CARD_SM))
                .when(!compact, |b| b.text_size(px(FONT_BODY_COMPACT)))
                .when(!primary, |b| {
                    b.bg(palette.surface).text_color(palette.text_primary)
                })
                .when(primary, |b| {
                    b.bg(palette
                        .accent_solid
                        .blend(palette.accent_hover.opacity(0.6)))
                })
                .active(move |s| {
                    s.bg(if primary {
                        palette.accent_hover.blend(gpui::black().opacity(0.1))
                    } else {
                        palette.list_control.blend(palette.surface_hover)
                    })
                })
                .focusable_control(
                    &self.action_focus[index],
                    index as isize + 1,
                    if primary {
                        palette.text_primary
                    } else {
                        palette.accent
                    },
                    window,
                    move |window, cx| {
                        let _ = weak.update(cx, |this, cx| this.activate(action, window, cx));
                    },
                )
                .on_action(
                    cx.listener(move |this, _: &AcceptOrOpenMiShare, window, cx| {
                        this.activate(action, window, cx);
                    }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activate(action, window, cx);
                }))
        };

        use ButtonVariant::{Primary, Subtle};
        let row = div().size_full().flex().items_center().gap_2p5();
        match &self.phase {
            ConfirmPhase::Confirming => {
                let decline = format!("{} ({}s)", tr("拒绝", "Decline"), self.remaining_secs);
                let accept = if self.network_switch {
                    tr("仅允许这一次", "Allow Once")
                } else {
                    tr("接受", "Accept")
                };
                row.child(button(
                    0,
                    "mishare-confirm-reject",
                    decline.into(),
                    Subtle,
                    Action::Dismiss,
                ))
                .child(button(
                    1,
                    "mishare-confirm-accept",
                    accept.into(),
                    Primary,
                    Action::AcceptOrOpen,
                ))
            }
            ConfirmPhase::Completed { .. } => row
                .child(button(
                    0,
                    "mishare-open-folder",
                    tr("打开文件夹", "Open Folder").into(),
                    Subtle,
                    Action::OpenFolder,
                ))
                .child(button(
                    1,
                    "mishare-open-file",
                    tr("打开文件", "Open File").into(),
                    Primary,
                    Action::AcceptOrOpen,
                )),
            ConfirmPhase::Failed { saved_path, .. } => row
                .debug_selector(|| "mishare-confirm-failed-actions".into())
                .gap_1p5()
                .child(button(
                    0,
                    "mishare-failed-open-dir",
                    tr("打开目录", "Folder").into(),
                    Subtle,
                    Action::OpenFolder,
                ))
                .child(button(
                    1,
                    "mishare-failed-view-records",
                    tr("查看记录", "History").into(),
                    Subtle,
                    Action::History,
                ))
                .child(button(
                    2,
                    "mishare-failed-close",
                    tr("关闭", "Close").into(),
                    if saved_path.is_some() {
                        Subtle
                    } else {
                        Primary
                    },
                    Action::Dismiss,
                ))
                .when(saved_path.is_some(), |row| {
                    row.child(button(
                        3,
                        "mishare-failed-retry-open",
                        tr("重试打开", "Retry").into(),
                        Primary,
                        Action::AcceptOrOpen,
                    ))
                }),
            ConfirmPhase::Receiving { .. } => row,
        }
    }
}
