//! 页面与工作台的协调契约；导航事件不会让页面直接修改工作台字段。

use crate::gpui_app::store::Confirmable;
use crate::application_api::{Business, ClipboardItemView, DeviceMode, DeviceProfileState};
use crate::gpui_app::workspace::SidebarNavItem;
use gpui::{App, Context, FocusHandle, Render, Window};

/// 主身份仍沿用各页原有的登录和认证提示。副身份未就绪时，该业务的入口不能回退到主身份。
pub(super) fn available_owner(profile: DeviceProfileState, business: Business) -> Option<DeviceMode> {
    profile.identity_plan.owner(profile.mode, business)
        .filter(|&mode| mode == profile.mode || profile.secondary_ready)
}

#[derive(Clone)]
pub(crate) enum PageEvent {
    Navigate(SidebarNavItem),
    OpenDeviceDetail(String),
    OpenDeviceInfo,
    OpenCloudPeer,
    OpenItemDetail(ClipboardItemView),
    CopyClipboard(ClipboardItemView),
    ToggleClipboardFavorite(i64),
    CloseItemDetail,
    OpenRemoteFiles(String),
    SendFiles(Option<String>),
    OpenControl(
        crate::gpui_app::workspace::ControlTab,
        gpui::AnyWindowHandle,
    ),
    OpenJoinCode(gpui::AnyWindowHandle),
    OpenLogin,
    CloseLogin,
    CloseControl,
    OpenUpdate,
    CloseUpdate,
}

pub(crate) trait WorkspacePage: Render + Confirmable {
    fn on_activate(&mut self, _cx: &mut Context<Self>) {}
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.close_popovers(cx);
        self.clear_confirmation(cx);
    }
    fn clear_confirmation(&mut self, cx: &mut Context<Self>) -> bool {
        let guard = self.confirm_guard();
        let active = guard.as_deref().is_some();
        if guard.clear() {
            cx.notify();
        }
        active
    }
    fn handle_escape(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
    /// 页面消耗 Esc 后若仍有需要键盘交互的浮层，返回其焦点目标；否则由工作台恢复根焦点。
    fn focus_after_escape(&self, _cx: &App) -> Option<FocusHandle> {
        None
    }
    fn has_open_popover(&self) -> bool {
        false
    }
    fn close_popovers(&mut self, _cx: &mut Context<Self>) {}
    fn focus_search(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
    fn refresh(&mut self, _cx: &mut Context<Self>) {}
}

/// 页面只共享 Store 句柄，确认器仍是各页面私有数据。
macro_rules! impl_page_services {
    ($view:ty) => {
        impl std::ops::Deref for $view {
            type Target = crate::gpui_app::store::ViewServices;
            fn deref(&self) -> &Self::Target {
                &self.services
            }
        }
        impl gpui::EventEmitter<crate::gpui_app::views::page::PageEvent> for $view {}
        impl crate::gpui_app::store::Confirmable for $view {
            fn confirm_guard(&mut self) -> &mut crate::gpui_app::store::ConfirmGuard {
                &mut self.confirm
            }
        }
    };
}
pub(crate) use impl_page_services;
