//! 工作台全局键盘动作：按当前路由和最上层模态分发，不直接操作页面内部字段。

use super::*;
use gpui::{App, Context, KeyBinding, Window, actions};

actions!(
    interconnect_workspace,
    [
        FocusSearch,
        RefreshState,
        CancelOrBack,
        SaveNote,
        HideWindow,
        LightboxPrev,
        LightboxNext,
        SwitchNav1,
        SwitchNav2,
        SwitchNav3,
        SwitchNav4,
        SwitchNav5,
        SwitchNav6,
        SwitchNav7,
        SwitchNav8,
        SwitchNav9,
        SwitchSettings,
        SwitchDiagnostics,
        QuitWindow,
    ]
);

pub fn bind_workspace_keys(cx: &mut App) {
    fn bind<A: gpui::Action>(keystrokes: &str, action: A, cx: &App) -> KeyBinding {
        crate::gpui_app::platform_key_binding(keystrokes, action, None, cx)
    }
    cx.bind_keys([
        bind("secondary-f", FocusSearch, cx),
        bind("secondary-r", RefreshState, cx),
        KeyBinding::new("escape", CancelOrBack, None),
        bind("secondary-s", SaveNote, cx),
        bind("secondary-w", HideWindow, cx),
        KeyBinding::new("left", LightboxPrev, Some("GalleryLightbox")),
        KeyBinding::new("right", LightboxNext, Some("GalleryLightbox")),
        bind("secondary-1", SwitchNav1, cx),
        bind("secondary-2", SwitchNav2, cx),
        bind("secondary-3", SwitchNav3, cx),
        bind("secondary-4", SwitchNav4, cx),
        bind("secondary-5", SwitchNav5, cx),
        bind("secondary-6", SwitchNav6, cx),
        bind("secondary-7", SwitchNav7, cx),
        bind("secondary-8", SwitchNav8, cx),
        bind("secondary-9", SwitchNav9, cx),
        bind("secondary-,", SwitchSettings, cx),
        bind("secondary-shift-d", SwitchDiagnostics, cx),
        bind("secondary-q", QuitWindow, cx),
    ]);
}

impl InterconnectWorkspace {
    pub(super) fn on_focus_search(
        &mut self,
        _: &FocusSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_escape_layer(cx) != EscapeLayer::Page || self.route.detail.is_some() {
            return;
        }
        let item = self.route.nav;
        let _ = page_update!(self, item, cx, focus_search, window);
    }

    pub(super) fn on_refresh_state(
        &mut self,
        _: &RefreshState,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_escape_layer(cx) != EscapeLayer::Page {
            return;
        }
        page_update!(self, self.route.page(), cx, refresh);
    }

    pub(super) fn on_save_note(&mut self, _: &SaveNote, _: &mut Window, cx: &mut Context<Self>) {
        if self.route.page() == SidebarNavItem::CloudNotes
            && self.active_escape_layer(cx) == EscapeLayer::Page
        {
            self.cloud_notes
                .update(cx, |page, cx| page.save_current_cloud_note(cx));
        }
    }

    pub(super) fn on_hide_window(
        &mut self,
        _: &HideWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_window_hidden(cx);
        crate::gpui_app::hide_active_workspace_window(window);
    }

    pub(super) fn on_lightbox_prev(
        &mut self,
        _: &LightboxPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.route.page() == SidebarNavItem::CloudGallery
            && self.active_escape_layer(cx) == EscapeLayer::Page
        {
            self.cloud_gallery
                .update(cx, |page, cx| page.step_lightbox_media(-1, cx));
        }
    }

    pub(super) fn on_lightbox_next(
        &mut self,
        _: &LightboxNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.route.page() == SidebarNavItem::CloudGallery
            && self.active_escape_layer(cx) == EscapeLayer::Page
        {
            self.cloud_gallery
                .update(cx, |page, cx| page.step_lightbox_media(1, cx));
        }
    }

    pub(super) fn on_cancel_or_back(
        &mut self,
        _: &CancelOrBack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.active_escape_layer(cx) {
            EscapeLayer::Login => {
                if !self
                    .login
                    .update(cx, |page, cx| page.clear_confirmation(cx))
                {
                    self.close_login_view(cx);
                }
            }
            EscapeLayer::Update => {
                if !self.update_modal.update(cx, |modal, cx| modal.clear_confirmation(cx)) {
                    self.close_update_modal(cx);
                }
            }
            EscapeLayer::Control => {
                if !self.control.update(cx, |modal, cx| {
                    modal.clear_confirmation(cx) || modal.handle_escape(window, cx)
                }) {
                    self.close_control_modal(cx);
                }
            }
            EscapeLayer::CloudAuth => {
                self.cloud.update(cx, |store, cx| store.close_auth_modal(cx));
                window.focus(&self.focus_handle, cx);
            }
            EscapeLayer::CloudPeer => {
                if !self
                    .interconnect
                    .update(cx, |page, cx| page.clear_confirmation(cx))
                {
                    self.close_cloud_peer(cx);
                    window.focus(&self.focus_handle, cx);
                }
            }
            EscapeLayer::DeviceInfo => self.close_device_info(cx),
            EscapeLayer::Page => {
                let active = self.route.page();
                if page_update!(self, active, cx, clear_confirmation) {
                    return;
                }
                if page_update!(self, active, cx, handle_escape, window) {
                    let focus = page_update!(self, active, cx, focus_after_escape)
                        .unwrap_or_else(|| self.focus_handle.clone());
                    window.focus(&focus, cx);
                    return;
                }
                if self.route.detail.is_some() {
                    self.close_inline_detail(cx);
                    window.focus(&self.focus_handle, cx);
                }
            }
        }
    }

    fn switch_nav_shortcut(
        &mut self,
        item: SidebarNavItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_escape_layer(cx) != EscapeLayer::Page { return; }
        self.select_sidebar_item(item, cx);
        window.focus(&self.focus_handle, cx);
    }

    pub(super) fn on_switch_nav_1(
        &mut self,
        _: &SwitchNav1,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::FindDevice, window, cx);
    }

    pub(super) fn on_switch_nav_2(
        &mut self,
        _: &SwitchNav2,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::Clipboard, window, cx);
    }

    pub(super) fn on_switch_nav_3(
        &mut self,
        _: &SwitchNav3,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::MiShare, window, cx);
    }

    pub(super) fn on_switch_nav_4(
        &mut self,
        _: &SwitchNav4,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::Notifications, window, cx);
    }

    pub(super) fn on_switch_nav_5(
        &mut self,
        _: &SwitchNav5,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::RemoteFiles, window, cx);
    }

    pub(super) fn on_switch_nav_6(
        &mut self,
        _: &SwitchNav6,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::CloudGallery, window, cx);
    }

    pub(super) fn on_switch_nav_7(
        &mut self,
        _: &SwitchNav7,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::CloudNotes, window, cx);
    }

    pub(super) fn on_switch_nav_8(
        &mut self,
        _: &SwitchNav8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::CloudTodos, window, cx);
    }

    pub(super) fn on_switch_nav_9(
        &mut self,
        _: &SwitchNav9,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_nav_shortcut(SidebarNavItem::CloudFind, window, cx);
    }

    pub(super) fn on_switch_settings(
        &mut self,
        _: &SwitchSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.route.login_open || self.route.update_open {
            return;
        }
        if self.route.control_open {
            self.close_control_modal(cx);
            return;
        }
        self.open_control_modal(ControlTab::Account, cx);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(super) fn on_switch_diagnostics(
        &mut self,
        _: &SwitchDiagnostics,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.route.login_open || self.route.update_open {
            return;
        }
        if self.route.control_open && self.control.read(cx).tab() == ControlTab::Diagnostics {
            self.close_control_modal(cx);
            return;
        }
        self.open_control_modal(ControlTab::Diagnostics, cx);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(super) fn on_quit_window(
        &mut self,
        _: &QuitWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_window_hidden(cx);
        if crate::gpui_app::should_shutdown_daemon_on_ui_quit(crate::gpui_app::is_dev_attach_mode())
        {
            self.client.system().shutdown();
        }
        window.remove_window();
        cx.quit();
    }
}
