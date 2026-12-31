//! 窗口尺寸切换、边框、主容器和全局反馈绘制。

use super::*;
use crate::gpui_app::components::tokens::FONT_BODY_COMPACT;
use crate::gpui_app::components::{ui_a11y_inert, ui_floating_window_controls, FocusScopeExt};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page_layout::PageLayout;
use gpui::{
    div, point, px, BoxShadow, CursorStyle, InteractiveElement, IntoElement, ParentElement, Render,
    Styled, Window,
};
#[cfg(not(target_os = "macos"))]
use gpui::{Div, MouseButton, ResizeEdge, Stateful};

#[cfg(not(target_os = "macos"))]
impl InterconnectWorkspace {
    /// 客户端自绘窗口 (`WindowDecorations::Client`) 四边与四角八向隐式缩放拖拽热区。
    /// macOS 使用原生 NSWindow 边缘缩放与圆角，不挂载手动缩放热区。
    fn render_window_resize_handles() -> [Stateful<Div>; 8] {
        let edge_strip = |id: &'static str,
                          edge: ResizeEdge,
                          cursor: CursorStyle,
                          builder: fn(Stateful<Div>) -> Stateful<Div>| {
            builder(div().id(id).absolute().cursor(cursor).on_mouse_down(
                MouseButton::Left,
                move |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(edge);
                },
            ))
        };
        [
            edge_strip(
                "resize-edge-top",
                ResizeEdge::Top,
                CursorStyle::ResizeUpDown,
                |d| d.top_0().left(px(10.0)).right(px(10.0)).h(px(5.0)),
            ),
            edge_strip(
                "resize-edge-bottom",
                ResizeEdge::Bottom,
                CursorStyle::ResizeUpDown,
                |d| d.bottom_0().left(px(10.0)).right(px(10.0)).h(px(5.0)),
            ),
            edge_strip(
                "resize-edge-left",
                ResizeEdge::Left,
                CursorStyle::ResizeLeftRight,
                |d| d.left_0().top(px(10.0)).bottom(px(10.0)).w(px(5.0)),
            ),
            edge_strip(
                "resize-edge-right",
                ResizeEdge::Right,
                CursorStyle::ResizeLeftRight,
                |d| d.right_0().top(px(10.0)).bottom(px(10.0)).w(px(5.0)),
            ),
            edge_strip(
                "resize-corner-tl",
                ResizeEdge::TopLeft,
                CursorStyle::ResizeUpLeftDownRight,
                |d| d.top_0().left_0().w(px(10.0)).h(px(10.0)),
            ),
            edge_strip(
                "resize-corner-tr",
                ResizeEdge::TopRight,
                CursorStyle::ResizeUpRightDownLeft,
                |d| d.top_0().right_0().w(px(10.0)).h(px(10.0)),
            ),
            edge_strip(
                "resize-corner-bl",
                ResizeEdge::BottomLeft,
                CursorStyle::ResizeUpRightDownLeft,
                |d| d.bottom_0().left_0().w(px(10.0)).h(px(10.0)),
            ),
            edge_strip(
                "resize-corner-br",
                ResizeEdge::BottomRight,
                CursorStyle::ResizeUpLeftDownRight,
                |d| d.bottom_0().right_0().w(px(10.0)).h(px(10.0)),
            ),
        ]
    }
}

impl Render for InterconnectWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        static LAST_TITLE_LOCALE: std::sync::atomic::AtomicU8 =
            std::sync::atomic::AtomicU8::new(u8::MAX);
        let locale_tag = crate::i18n::current_locale() as u8;
        if LAST_TITLE_LOCALE.swap(locale_tag, std::sync::atomic::Ordering::Relaxed) != locale_tag {
            window.set_window_title(crate::gpui_app::workspace_window_title());
        }
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );

        let cur_bounds = window.bounds();
        let undersized_logged_in = self.snapshot(cx).logged_in && cur_bounds.size.width < px(600.0);
        if !self.window_rebuild_pending && (self.last_window_logged_in != Some(self.snapshot(cx).logged_in) || undersized_logged_in) {
            let prev = self
                .last_window_logged_in
                .replace(self.snapshot(cx).logged_in);
            if prev.is_some() || undersized_logged_in {
                let logged_in = self.snapshot(cx).logged_in;
                let entity = cx.entity().clone();
                let old_window = window.window_handle();
                self.window_rebuild_pending = true;
                cx.defer(move |cx| {
                    // 先打开新尺寸窗口再销毁旧窗口，避免 `QuitMode::LastWindowClosed` 在短暂 0 窗口瞬间误退 `--ui`。
                    let reopen = crate::gpui_app::reopen_centered_workspace_window(
                        entity.clone(),
                        old_window,
                        logged_in,
                        cur_bounds,
                        cx,
                    );
                    cx.spawn(async move |cx| {
                        reopen.await;
                        let _ = entity
                            .update(cx, |workspace, _| workspace.window_rebuild_pending = false);
                    })
                    .detach();
                });
            }
        }

        if !self.snapshot(cx).logged_in {
            return div()
                .id("window-root")
                .track_focus(&self.focus_handle(cx))
                .focus_scope(0, cx)
                .on_action(cx.listener(Self::on_hide_window))
                .on_action(cx.listener(Self::on_quit_window))
                .when_some(self.ui_font.clone(), |root, family| root.font_family(family))
                .text_color(palette.text_primary)
                .cursor(CursorStyle::Arrow)
                .relative()
                .size_full()
                .bg(palette.bg_canvas)
                .border_1()
                .border_color(palette.border)
                .overflow_hidden()
                .child(self.login.clone())
                .when_some(self.feedback.read(cx).message(), |el, msg| {
                    el.child(self.render_feedback_toast(msg, palette))
                });
        }

        // 只在工作台空闲或「关于」页自动提示。其它弹窗关闭后再判断，避免覆盖登录和编辑流程。
        let can_prompt = match self.active_escape_layer(cx) {
            EscapeLayer::Page => !self.has_open_scope_popover(cx),
            EscapeLayer::Control => {
                self.control.read(cx).tab() == ControlTab::About
                    && !self.control.read(cx).has_submodal_open()
            }
            _ => false,
        };
        if can_prompt && self.update_modal.read(cx).should_prompt(&self.snapshot(cx).updater) {
            self.route.update_open = true;
        }
        let active_layer = self.active_escape_layer(cx);
        let has_modal = active_layer != EscapeLayer::Page;
        let show_update = active_layer == EscapeLayer::Update;
        if show_update {
            if self.focus_before_update.is_none() {
                self.focus_before_update = window.focused(cx).or_else(|| Some(self.focus_handle.clone()));
            }
            let update_focus = self.update_modal.read(cx).trap_focus();
            window.focus(&update_focus, cx);
        } else if let Some(focus) = self.focus_before_update.take() {
            window.focus(&focus, cx);
        } else if active_layer == EscapeLayer::CloudAuth {
            if let Some(focus) = self.cloud.update(cx, |s, cx| s.take_pending_auth_focus(cx)) {
                window.focus(&focus, cx);
            }
        }
        let active_body = self.active_body();

        let base_workspace = div()
            .size_full()
            .flex()
            .flex_row()
            .child(self.render_sidebar_pane(palette, window.scale_factor(), cx))
            .child({
                let show_subpage_header = self.route.detail.is_some() && !self.route.login_open;
                let show_floating_controls = !self.route.login_open;
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(palette.bg_canvas)
                    .flex()
                    .flex_col()
                    .when(show_subpage_header, |col| {
                        let layout = PageLayout::new(cur_bounds.size.width.into());
                        col.child(self.render_subpage_header_bar(layout, palette, cx))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(active_body),
                    )
                    .when(show_floating_controls, |col| {
                        col.child(ui_floating_window_controls("float-win", palette))
                    })
            });

        let root = div()
            .id("window-root")
            .track_focus(&self.focus_handle(cx))
            .when(!has_modal, |root| root.focus_scope(0, cx))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_refresh_state))
            .on_action(cx.listener(Self::on_cancel_or_back))
            .on_action(cx.listener(Self::on_save_note))
            .on_action(cx.listener(Self::on_hide_window))
            .on_action(cx.listener(Self::on_lightbox_prev))
            .on_action(cx.listener(Self::on_lightbox_next))
            .on_action(cx.listener(Self::on_switch_nav_1))
            .on_action(cx.listener(Self::on_switch_nav_2))
            .on_action(cx.listener(Self::on_switch_nav_3))
            .on_action(cx.listener(Self::on_switch_nav_4))
            .on_action(cx.listener(Self::on_switch_nav_5))
            .on_action(cx.listener(Self::on_switch_nav_6))
            .on_action(cx.listener(Self::on_switch_nav_7))
            .on_action(cx.listener(Self::on_switch_nav_8))
            .on_action(cx.listener(Self::on_switch_nav_9))
            .on_action(cx.listener(Self::on_switch_settings))
            .on_action(cx.listener(Self::on_switch_diagnostics))
            .on_action(cx.listener(Self::on_quit_window))
            .when_some(self.ui_font.clone(), |root, family| root.font_family(family))
            .text_color(palette.text_primary)
            .cursor(CursorStyle::Arrow)
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .border_1()
            .border_color(palette.border)
            .overflow_hidden()
            .flex()
            .flex_row()
            .child(ui_a11y_inert("workspace-base-inert", has_modal, base_workspace))
            .when(active_layer == EscapeLayer::DeviceInfo, |el| {
                let workspace = cx.weak_entity();
                let interconnect = self.interconnect.clone();
                el.children(InterconnectView::device_info_modal(
                    &interconnect,
                    palette,
                    cx,
                    move |cx| {
                        let _ = workspace.update(cx, |root, cx| root.close_device_info(cx));
                    },
                ))
            })
            .when(active_layer == EscapeLayer::CloudPeer, |el| {
                let workspace = cx.weak_entity();
                let interconnect = self.interconnect.clone();
                el.children(InterconnectView::cloud_peer_modal(
                    &interconnect,
                    palette,
                    cx,
                    move |cx| {
                        let _ = workspace.update(cx, |root, cx| root.close_cloud_peer(cx));
                    },
                ))
            })
            .when(active_layer == EscapeLayer::CloudAuth, |el| {
                el.children(crate::gpui_app::views::micloud::render_cloud_auth_modal(
                    &self.services,
                    palette,
                    cx,
                ))
            })
            .when(self.route.control_open && !self.route.login_open, |el| {
                el.child(self.control.clone())
            })
            .when(show_update, |el| el.child(self.update_modal.clone()))
            .when_some(self.feedback.read(cx).message(), |el, msg| {
                el.child(self.render_feedback_toast(msg, palette))
            });

        #[cfg(not(target_os = "macos"))]
        let root = root.children(Self::render_window_resize_handles());

        root
    }
}

impl InterconnectWorkspace {
    /// 绘制底部悬浮操作反馈 Toast（已登录与未登录视图共享）。
    pub(crate) fn render_feedback_toast(
        &self,
        msg: String,
        palette: ThemePalette,
    ) -> impl IntoElement {
        div()
            .id("workspace-feedback-toast")
            .debug_selector(|| "workspace-feedback-toast".into())
            .absolute()
            .bottom(px(22.0))
            .left_0()
            .right_0()
            .px_6()
            .flex()
            .justify_center()
            .child(
                div()
                    .max_w(px(560.0))
                    .px_4()
                    .py_2()
                    .rounded_full()
                    .bg(palette.toast_bg)
                    .shadow(vec![BoxShadow {
                        color: palette.shadow_lg,
                        blur_radius: px(14.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(4.0)),
                        inset: false,
                    }])
                    .truncate()
                    .text_size(px(FONT_BODY_COMPACT))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .child(msg),
            )
    }
}
