//! 设置弹窗维护分页、编辑草稿与串行写入队列。工作台只负责弹窗的打开与关闭。

pub mod about;
pub mod account;
pub mod diagnostics;
mod device_profile;
mod join_code;
pub mod general;
pub mod interconnect;
mod layout;
mod logs;
#[cfg(all(test, debug_assertions))]
mod layout_tests;

use gpui::{
    deferred, div, prelude::*, px, Context, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Styled, Window,
};
use std::collections::VecDeque;

use crate::application_api::{events::Domain, AppClient, AppResult, AppSnapshot};
use crate::gpui_app::components::{reset_scroll, FocusScopeExt};
use crate::gpui_app::components::{
    ui_popover_backdrop, ui_window_controls, WindowDragExt, HEADER_HEIGHT_PX,
};
use crate::gpui_app::store::{ConfirmGuard, SnapshotCommand, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};
use crate::gpui_app::workspace::ControlTab;
use gpui::{AppContext, Entity, FocusHandle, Focusable, PathPromptOptions, Render};

pub(crate) struct ControlCenterModal {
    services: ViewServices,
    confirm: ConfirmGuard,
    focus_handle: FocusHandle,
    control_tab: ControlTab,
    /// 仅为本次在「关于」中主动发起的检查打开结果弹窗，切页或关闭设置即失效。
    pending_update_check: Option<crate::application_api::UpdateChannel>,
    ttl_dropdown_open: bool,
    last_synced_device_name: String,
    device_name_input: Entity<TextInput>,
    device_name_saving: bool,
    pending_settings: VecDeque<SettingCommand>,
    setting_in_progress: bool,
    /// 无线网卡兼容性自检是否正在执行（用于控制按钮禁用与取消态）。
    wifi_self_test_running: bool,
    join_code: join_code::JoinPanel,
    logs: logs::LogPanel,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpui_app::store::test_support::TestBackend;
    use std::sync::{Arc, Mutex};

    #[gpui::test]
    fn consecutive_settings_are_written_in_click_order(cx: &mut gpui::TestAppContext) {
        let backend = TestBackend::new();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let view = cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            ControlCenterModal::new(services, cx)
        });
        view.update(cx, |view, cx| {
            for (id, enabled) in [(1, true), (2, false), (3, true)] {
                let writes = writes.clone();
                view.update_setting(
                    |snapshot| snapshot.spoof_as_pad = enabled,
                    move |_| async move {
                        writes.lock().unwrap().push(id);
                        Ok(())
                    },
                    None,
                    "测试写入失败",
                    cx,
                );
            }
            assert!(view.snapshot(cx).spoof_as_pad);
            assert!(view.setting_in_progress);
            assert_eq!(view.pending_settings.len(), 2);
        });
        cx.run_until_parked();
        assert_eq!(*writes.lock().unwrap(), vec![1, 2, 3]);
        view.update(cx, |view, _| {
            assert!(!view.setting_in_progress);
            assert!(view.pending_settings.is_empty());
        });
    }
}

type SettingWrite = std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<()>>>>;

struct SettingCommand {
    revision: SnapshotCommand,
    write: Box<dyn FnOnce(AppClient) -> SettingWrite>,
    success: Option<&'static str>,
    failure: &'static str,
}

impl_page_services!(ControlCenterModal);

impl ControlCenterModal {
    /// 设置变更统一使用 Store 的命令租约：先展示乐观值，再由后台写入及读取确认状态。
    fn update_setting<F: std::future::Future<Output = AppResult<()>> + 'static>(
        &mut self,
        optimistic: impl FnOnce(&mut AppSnapshot),
        write: impl FnOnce(AppClient) -> F + 'static,
        success: Option<&'static str>,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.update_snapshot(Domain::Settings, cx, optimistic);
        let revision = self.begin_snapshot_command(Domain::Settings, cx);
        self.pending_settings.push_back(SettingCommand {
            revision,
            write: Box::new(move |client| Box::pin(write(client))),
            success,
            failure,
        });
        cx.notify();
        self.run_next_setting(cx);
    }

    /// 后台写入按点击顺序串行执行，避免连续切换时较旧的设置反而最后落盘。
    fn run_next_setting(&mut self, cx: &mut Context<Self>) {
        if self.setting_in_progress {
            return;
        }
        let Some(SettingCommand {
            revision,
            write,
            success,
            failure,
        }) = self.pending_settings.pop_front()
        else {
            return;
        };
        self.setting_in_progress = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = write(client).await;
            drop(revision);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if let Some(message) = success {
                            this.show_toast(message, cx);
                        }
                    }
                    Err(error) => {
                        let msg = match crate::i18n::current_locale() {
                            crate::i18n::Locale::ZhCn => format!("{failure}：{error}"),
                            crate::i18n::Locale::EnUs => format!("{failure}: {error}"),
                        };
                        this.show_toast(msg, cx);
                    }
                }
                this.setting_in_progress = false;
                this.run_next_setting(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let initial_device_name = services.snapshot(cx).device_name.clone();
        let last_synced_device_name = initial_device_name.clone();
        let device_name_input = cx.new(|cx| {
            let mut input = TextInput::new_localized(
                cx,
                || crate::i18n::tr("请输入本机名称", "Enter device name"),
                false,
            )
            .with_tab_index(4)
            .with_horizontal_scroll();
            input.set_text(initial_device_name, cx);
            input
        });
        cx.subscribe(&device_name_input, |_, _, _: &TextInputEvent, cx| {
            cx.notify()
        })
        .detach();
        cx.subscribe(&services.runtime, |this, _, domain, cx| {
            if !matches!(
                domain,
                Domain::Account | Domain::Device | Domain::Settings | Domain::Updater
            ) {
                return;
            }
            if *domain == Domain::Updater {
                this.finish_update_check(cx);
                cx.notify();
                return;
            }
            if matches!(domain, Domain::Account) || !this.can_show_join_code(cx) {
                this.join_code.hide();
            }
            let snapshot_name = this.snapshot(cx).device_name.clone();
            // 用户正在编辑时保留未提交的草稿；只同步仍等于上次已知值的输入框。
            if snapshot_name != this.last_synced_device_name
                && this.device_name_input.read(cx).text() == this.last_synced_device_name
            {
                this.last_synced_device_name = snapshot_name.clone();
                this.device_name_input
                    .update(cx, |input, cx| input.set_text_silent(snapshot_name, cx));
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            focus_handle: cx.focus_handle(),
            control_tab: ControlTab::Account,
            pending_update_check: None,
            ttl_dropdown_open: false,
            last_synced_device_name,
            device_name_input,
            device_name_saving: false,
            pending_settings: VecDeque::new(),
            setting_in_progress: false,
            wifi_self_test_running: false,
            join_code: Default::default(),
            logs: logs::LogPanel::new(cx),
        }
    }
    pub(crate) fn tab(&self) -> ControlTab {
        self.control_tab
    }
    pub(crate) fn select_tab(&mut self, tab: ControlTab, cx: &mut Context<Self>) {
        self.join_code.hide();
        self.logs.close();
        self.control_tab = tab;
        self.pending_update_check = None;
        self.close_popovers(cx);
        self.clear_confirmation(cx);
        reset_scroll("control-center-scroll");
        cx.notify();
    }
    fn close_control_modal(&mut self, cx: &mut Context<Self>) {
        self.join_code.hide();
        cx.emit(PageEvent::CloseControl);
    }
    fn open_login_view(&mut self, cx: &mut Context<Self>) {
        cx.emit(PageEvent::OpenLogin);
    }
    pub(crate) fn pick_mishare_save_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                crate::i18n::tr(
                    "选择小米互传接收文件保存位置",
                    "Choose MiShare download folder",
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(dir) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        let display = dir.to_string_lossy().into_owned();
                        this.update_setting(
                            |snapshot| snapshot.mishare_save_dir = display,
                            move |client| async move {
                                client.settings().set_mishare_save_dir(dir).await
                            },
                            Some(crate::i18n::tr(
                                "已更新小米互传保存位置",
                                "MiShare download folder updated",
                            )),
                            crate::i18n::tr("设置保存目录失败", "Failed to update download folder"),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}
impl WorkspacePage for ControlCenterModal {
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.pending_update_check = None;
        self.logs.close();
        self.close_popovers(cx);
        self.clear_confirmation(cx);
    }
    fn has_open_popover(&self) -> bool {
        self.ttl_dropdown_open
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.has_open_popover() {
            self.ttl_dropdown_open = false;
            cx.notify();
        }
    }
    fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.logs.open {
            self.close_log_layer(window, cx);
            return true;
        }
        if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        }
        if self.control_tab == ControlTab::Account
            && !self.device_name_saving
            && self
                .device_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            self.cancel_device_name_edit(window, cx);
            return true;
        }
        false
    }
}
impl Render for ControlCenterModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let panel = self.render_panel(palette, window, cx);

        div()
            .id("control-center-backdrop")
            .track_focus(&self.focus_handle)
            .focus_scope(20, cx)
            .occlude()
            .absolute()
            .inset_0()
            .bg(palette.scrim_light)
            .flex()
            .flex_col()
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .child({
                let strip = div()
                    .id("control-center-top-header-strip")
                    .w_full()
                    .h(px(HEADER_HEIGHT_PX))
                    .flex_shrink_0()
                    .pr(px(10.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .on_mouse_down(MouseButton::Right, |e, window, cx| {
                        cx.stop_propagation();
                        window.show_window_menu(e.position);
                    });
                #[cfg(target_os = "macos")]
                // macOS 左上角为原生红绿灯留出点击安全区，避免拖拽热区遮挡。
                let strip = strip.pl(px(88.0));
                strip
                    .child(div().flex_1().h_full().window_drag_area())
                    .child(ui_window_controls("modal-win", palette))
            })
            .child(
                div()
                    .id("control-center-backdrop-body")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_4()
                    .pt_2()
                    .pb_8()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.close_control_modal(cx);
                        }),
                    )
                    .child(panel),
            )
            .when(
                self.control_tab == ControlTab::General
                    && self.snapshot(cx).history_persistence_enabled
                    && self.ttl_dropdown_open,
                |root| {
                    let weak = cx.weak_entity();
                    root.child(deferred(ui_popover_backdrop(
                        "ctrl-ttl-backdrop",
                        move |_, cx| {
                            let _ = weak.update(cx, |this, cx| this.close_popovers(cx));
                        },
                    )))
                },
            )
    }
}
