//! 二级设置模态弹窗壳层与左侧分类导航。

pub mod about;
pub mod account;
pub mod diagnostics;
pub mod general;
pub mod interconnect;

use crate::gpui_app::components::tokens::{FONT_MD, RADIUS_CARD_LG, RADIUS_MD};
use std::collections::VecDeque;
use gpui::{
    BoxShadow, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, deferred, div, point, prelude::*, px, transparent_black,
};

use crate::gpui_app::assets::app_icon;
use crate::application_api::{events::Domain, AppResult, AppSnapshot, AppClient};
use crate::gpui_app::components::{FocusScopeExt, reset_scroll};
use crate::gpui_app::components::{
    HEADER_HEIGHT_PX, WindowDragExt, ui_icon_button, ui_popover_backdrop, ui_window_controls,
};
use crate::gpui_app::store::{ConfirmGuard, SnapshotCommand, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{PageEvent, WorkspacePage, impl_page_services};
use crate::gpui_app::{components::scroll_view, workspace::ControlTab};
use gpui::{AppContext, Entity, FocusHandle, PathPromptOptions, Render};

pub(crate) struct ControlCenterModal {
    services: ViewServices,
    confirm: ConfirmGuard,
    focus_handle: FocusHandle,
    control_tab: ControlTab,
    ttl_dropdown_open: bool,
    last_synced_device_name: String,
    device_name_input: Entity<TextInput>,
    device_name_saving: bool,
    pending_settings: VecDeque<SettingCommand>,
    setting_in_progress: bool,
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
            revision, write: Box::new(move |client| Box::pin(write(client))), success, failure,
        });
        cx.notify();
        self.run_next_setting(cx);
    }

    /// 后台写入按点击顺序串行执行，避免连续切换时较旧的设置反而最后落盘。
    fn run_next_setting(&mut self, cx: &mut Context<Self>) {
        if self.setting_in_progress { return; }
        let Some(SettingCommand { revision, write, success, failure }) = self.pending_settings.pop_front() else {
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
                    Err(error) => this.show_toast(format!("{failure}：{error}"), cx),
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
            let mut input = TextInput::new(cx, "请输入本机名称", false).with_tab_index(4);
            input.set_text(initial_device_name, cx);
            input
        });
        cx.subscribe(
            &device_name_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::Submitted(_) => this.save_device_name(cx),
            },
        )
        .detach();
        cx.subscribe(&services.runtime, |this, _, domain, cx| {
            if !matches!(domain, Domain::Account | Domain::Device | Domain::Settings) { return; }
            let snapshot_name = this.snapshot(cx).device_name.clone();
            // 用户正在编辑时保留未提交的草稿；只同步仍等于上次已知值的输入框。
            if snapshot_name != this.last_synced_device_name
                && this.device_name_input.read(cx).text() == this.last_synced_device_name
            {
                this.last_synced_device_name = snapshot_name.clone();
                this.device_name_input.update(cx, |input, cx| input.set_text_silent(snapshot_name, cx));
            }
            cx.notify();
        }).detach();
        Self {
            services,
            confirm: Default::default(),
            focus_handle: cx.focus_handle(),
            control_tab: ControlTab::Account,
            ttl_dropdown_open: false,
            last_synced_device_name,
            device_name_input,
            device_name_saving: false,
            pending_settings: VecDeque::new(),
            setting_in_progress: false,
        }
    }
    pub(crate) fn tab(&self) -> ControlTab {
        self.control_tab
    }
    pub(crate) fn select_tab(&mut self, tab: ControlTab, cx: &mut Context<Self>) {
        self.control_tab = tab;
        self.close_popovers(cx);
        self.clear_confirmation(cx);
        reset_scroll("control-center-scroll");
        cx.notify();
    }
    fn close_control_modal(&mut self, cx: &mut Context<Self>) {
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
            prompt: Some("选择小米互传接收文件保存位置".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(dir) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        let display = dir.to_string_lossy().into_owned();
                        this.update_setting(
                            |snapshot| snapshot.mishare_save_dir = display,
                            move |client| async move { client.settings().set_mishare_save_dir(dir).await },
                            Some("已更新小米互传保存位置"), "设置保存目录失败", cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}
impl WorkspacePage for ControlCenterModal {
    fn has_open_popover(&self) -> bool {
        self.ttl_dropdown_open
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.has_open_popover() {
            self.ttl_dropdown_open = false;
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_open_popover() {
            self.close_popovers(cx);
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
        self.render_control_center_overlay(palette, window.scale_factor(), cx)
    }
}

impl ControlCenterModal {
    /// 渲染居中于半透明遮罩之上的二级设置模态弹窗（最大 `680×460px`，自适应窗口高度）：
    /// - 左侧分类导航（`148px`）：`我的账号`、`通用`、`设备互联` | `诊断`、`关于`
    /// - 右侧单轴紧凑顶栏与滚动内容区（切换分页时自动重置滚动偏移与展开菜单）
    pub(crate) fn render_control_center_overlay(
        &self,
        palette: ThemePalette,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let sidebar_bg = palette.bg_sidebar;
        let right_bg = if palette.is_dark {
            palette.bg_canvas
        } else {
            palette.elevated_bg
        };

        let tab_content = match self.control_tab {
            ControlTab::Account => self
                .render_control_tab_account(palette, scale_factor, cx)
                .into_any_element(),
            ControlTab::General => self
                .render_control_tab_general(palette, cx)
                .into_any_element(),
            ControlTab::Interconnect => self
                .render_control_tab_interconnect(palette, cx)
                .into_any_element(),
            ControlTab::Diagnostics => self
                .render_control_tab_diagnostics(palette, cx)
                .into_any_element(),
            ControlTab::About => self
                .render_control_tab_about(palette, cx)
                .into_any_element(),
        };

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
            .child(
                div()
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
                    })
                    .child(div().flex_1().h_full().window_drag_area())
                    .child(ui_window_controls("modal-win", palette)),
            )
            .child(
                div()
                    .id("control-center-backdrop-body")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.close_control_modal(cx);
                        }),
                    )
                    .child(
                        div()
                            .id("control-center-card")
                            .occlude()
                            .w(px(680.0))
                            .max_w_full()
                            .h(px(460.0))
                            .max_h_full()
                            .rounded(px(RADIUS_CARD_LG))
                            .bg(right_bg)
                            .shadow(vec![BoxShadow {
                                color: palette.shadow_lg,
                                blur_radius: px(32.0),
                                spread_radius: px(0.0),
                                offset: point(px(0.0), px(10.0)),
                                inset: false,
                            }])
                            .on_scroll(|_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .flex()
                            .flex_row()
                            .child(
                                div()
                                    .w(px(148.0))
                                    .flex_shrink_0()
                                    .h_full()
                                    .rounded_l(px(14.0))
                                    .bg(sidebar_bg)
                                    .pt_4()
                                    .px_2p5()
                                    .pb_4()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-account",
                                        ControlTab::Account,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-general",
                                        ControlTab::General,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-interconnect",
                                        ControlTab::Interconnect,
                                        palette,
                                        cx,
                                    ))
                                    .child(div().mx_2().my_1p5().h(px(8.0)))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-diagnostics",
                                        ControlTab::Diagnostics,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-about",
                                        ControlTab::About,
                                        palette,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .rounded_r(px(14.0))
                                    .bg(right_bg)
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("control-center-header")
                                            .w_full()
                                            .h(px(50.0))
                                            .flex_shrink_0()
                                            // 左侧 32px（滚动区 px_4 + 卡片 px_4）与页内文字共线；右侧 pr_6 使 28px 关闭按钮内的 15px 图标与内容右缘光学对齐。
                                            .pl_8()
                                            .pr_6()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(16.5))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(palette.text_primary)
                                                    .child(self.control_tab.title()),
                                            )
                                            .child(
                                                ui_icon_button(
                                                    "control-center-close-btn",
                                                    "icons/close.svg",
                                                    palette.text_secondary,
                                                    palette,
                                                )
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.close_control_modal(cx);
                                                })),
                                            ),
                                    )
                                    .child(div().flex_1().min_h_0().w_full().child(scroll_view(
                                        "control-center-scroll",
                                        div().px_4().pt_0p5().pb_5().gap_3p5().child(tab_content),
                                    ))),
                            ),
                    ),
            )
            .when(self.control_tab == ControlTab::General && self.snapshot(cx).history_persistence_enabled && self.ttl_dropdown_open, |root| {
                let weak = cx.weak_entity();
                root.child(deferred(ui_popover_backdrop("ctrl-ttl-backdrop", move |_, cx| {
                    let _ = weak.update(cx, |this, cx| this.close_popovers(cx));
                })))
            })
    }

    fn render_control_nav_item(
        &self,
        id: &'static str,
        tab: ControlTab,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.control_tab == tab;
        let selected_bg = palette.surface_subtle;
        let hover_bg = palette.surface_hover;
        let text_col = if selected {
            palette.text_primary
        } else {
            palette.text_secondary
        };

        div()
            .id(id)
            .w_full()
            .h(px(34.0))
            .px_3()
            .rounded(px(RADIUS_MD))
            .bg(if selected {
                selected_bg
            } else {
                transparent_black()
            })
            .cursor_pointer()
            .hover(move |s| if selected { s } else { s.bg(hover_bg) })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.control_tab = tab;
                this.ttl_dropdown_open = false;
                this.confirm.clear();
                crate::gpui_app::components::reset_scroll("control-center-scroll");
                window.focus(&this.focus_handle, cx);
                cx.notify();
            }))
            .flex()
            .items_center()
            .text_size(px(FONT_MD))
            .font_weight(if selected {
                gpui::FontWeight::SEMIBOLD
            } else {
                gpui::FontWeight::NORMAL
            })
            .text_color(text_col)
            .child(tab.title())
    }
}
