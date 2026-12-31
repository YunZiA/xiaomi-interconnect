//! 主工作台只协调共享 Store、页面实体、导航和模态栈，不拥有业务页面状态。
//! 路由、焦点和浮层契约见 docs/ui_architecture_and_modal_invariants.md。

#[cfg(all(test, debug_assertions))]
mod device_tests;
#[cfg(all(test, debug_assertions))]
mod layout_tests;
#[cfg(all(test, debug_assertions))]
mod mishare_tests;
mod route;
mod window;

use gpui::{AnyElement, App, Context, Entity, FocusHandle, Focusable, prelude::*};

use crate::application_api::{events::Domain, AppClient, ClipboardItemView};
use super::store::ViewServices;
use super::views::{
    clipboard::ClipboardView,
    control_center::ControlCenterModal,
    interconnect::InterconnectView,
    login::LoginView,
    micloud::{CloudFindView, CloudGalleryView, CloudNotesView, CloudTodosView},
    mishare::MiShareView,
    notifications_view::NotificationsView,
    page::{PageEvent, WorkspacePage},
    remote_files::RemoteFilesView,
    update_modal::UpdateModal,
};
pub(crate) use route::{ControlTab, SidebarNavItem};
use route::{EscapeLayer, InlineSubpage, WorkspaceRoute};
pub use shortcuts::bind_workspace_keys;

/// 所有一级页面使用同一组生命周期和快捷键接口，分发必须穷举。
macro_rules! page_update {
    ($this:expr, $item:expr, $cx:expr, $method:ident $(, $arg:expr)*) => {{
        let item = $item;
        match item {
            SidebarNavItem::FindDevice => $this.interconnect.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::Clipboard => $this.clipboard.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::MiShare => $this.mishare.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::Notifications => $this.notifications.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::RemoteFiles => $this.remote_files.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::CloudNotes => $this.cloud_notes.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::CloudTodos => $this.cloud_todos.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::CloudGallery => $this.cloud_gallery.update($cx, |page, cx| page.$method($($arg,)* cx)),
            SidebarNavItem::CloudFind => $this.cloud_find.update($cx, |page, cx| page.$method($($arg,)* cx)),
        }
    }};
}

mod shortcuts;

pub(crate) struct InterconnectWorkspace {
    pub(crate) focus_handle: FocusHandle,
    /// 仅创建工作台时探测字体。系统没有 MiSans 时保留 GPUI 默认字体。
    ui_font: Option<&'static str>,
    services: ViewServices,
    route: WorkspaceRoute,
    sidebar_popover_open: bool,
    last_window_logged_in: Option<bool>,
    window_rebuild_pending: bool,
    account_generation: u64,
    /// 已播报过连接提示并触发云同步的 `(account_generation, account_user_id)`，用于单源幂等控制。
    announced_account: Option<(u64, String)>,
    interconnect: Entity<InterconnectView>,
    clipboard: Entity<ClipboardView>,
    mishare: Entity<MiShareView>,
    notifications: Entity<NotificationsView>,
    remote_files: Entity<RemoteFilesView>,
    cloud_notes: Entity<CloudNotesView>,
    cloud_todos: Entity<CloudTodosView>,
    cloud_gallery: Entity<CloudGalleryView>,
    cloud_find: Entity<CloudFindView>,
    login: Entity<LoginView>,
    control: Entity<ControlCenterModal>,
    update_modal: Entity<UpdateModal>,
    focus_before_update: Option<FocusHandle>,
}

impl std::ops::Deref for InterconnectWorkspace {
    type Target = ViewServices;
    fn deref(&self) -> &Self::Target {
        &self.services
    }
}

impl Focusable for InterconnectWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl InterconnectWorkspace {
    pub fn new(client: AppClient, cx: &mut Context<Self>) -> Self {
        let services = ViewServices::new(client, cx);
        let workspace = Self::with_services(services, cx);
        workspace
            .login
            .update(cx, |page, cx| page.initialize_saved_login(cx));
        workspace
    }

    fn with_services(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let route = WorkspaceRoute::default();
        let fonts = cx.text_system().all_font_names();
        let ui_font = ["MiSans", "MiSans VF"]
            .into_iter()
            .find(|family| fonts.iter().any(|name| name == family));
        let account_generation = services.runtime.read(cx).account_generation();
        let initial_snapshot = services.runtime.read(cx).snapshot();
        let announced_account = if initial_snapshot.logged_in {
            Some((account_generation, initial_snapshot.account_user_id.clone()))
        } else {
            None
        };
        let interconnect = Self::new_page(cx, |cx| InterconnectView::new(services.clone(), cx));
        let clipboard = Self::new_page(cx, |cx| ClipboardView::new(services.clone(), cx));
        let mishare = Self::new_page(cx, |cx| MiShareView::new(services.clone(), cx));
        let notifications = Self::new_page(cx, |cx| NotificationsView::new(services.clone(), cx));
        let remote_files = Self::new_page(cx, |cx| RemoteFilesView::new(services.clone(), cx));
        let cloud_notes = Self::new_page(cx, |cx| CloudNotesView::new(services.clone(), cx));
        let cloud_todos = Self::new_page(cx, |cx| CloudTodosView::new(services.clone(), cx));
        let cloud_gallery = Self::new_page(cx, |cx| CloudGalleryView::new(services.clone(), cx));
        let cloud_find = Self::new_page(cx, |cx| CloudFindView::new(services.clone(), cx));
        let login = Self::new_page(cx, |cx| LoginView::new(services.clone(), cx));
        let control = Self::new_page(cx, |cx| ControlCenterModal::new(services.clone(), cx));
        let update_modal = Self::new_page(cx, |cx| UpdateModal::new(services.clone(), cx));
        cx.subscribe(&services.runtime, |this, runtime, domain, cx| {
            if !matches!(
                domain,
                Domain::Account
                    | Domain::Device
                    | Domain::Settings
                    | Domain::Notification
                    | Domain::Updater
            ) {
                return;
            }
            let generation = runtime.read(cx).account_generation();
            if generation != this.account_generation {
                this.account_generation = generation;
                this.reset_account_route(cx);
            } else if *domain == Domain::Account {
                this.sync_announced_account(cx);
            }
            if this.route.device_info_open && !this.has_detail_device(cx) {
                this.route.device_info_open = false;
            }
            if this.route.cloud_peer_open && !this.can_show_cloud_peer_modal(cx) {
                this.route.cloud_peer_open = false;
            }
            if *domain == Domain::Settings {
                let pref = this.snapshot(cx).language;
                if crate::i18n::current_language_preference() != pref {
                    crate::i18n::set_language_preference(pref);
                    #[cfg(target_os = "macos")]
                    crate::gpui_app::refresh_macos_app_menus(cx);
                    cx.refresh_windows();
                }
            }
            if *domain == Domain::Updater && this.route.update_open {
                let snapshot = this.snapshot(cx);
                if snapshot.updater.phase.target().is_none() {
                    this.close_update_modal(cx);
                    if let crate::application_api::UpdaterPhase::Error { message, .. } =
                        &snapshot.updater.phase
                    {
                        let toast = match crate::i18n::current_locale() {
                            crate::i18n::Locale::ZhCn => format!("更新失败：{message}"),
                            crate::i18n::Locale::EnUs => format!("Update failed: {message}"),
                        };
                        this.show_toast(toast, cx);
                    }
                }
            }
            cx.notify();
        })
        .detach();
        cx.observe(&services.feedback, |_, _, cx| cx.notify())
            .detach();
        cx.observe(&services.cloud, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&services.feedback, |this, _, recovery, cx| {
            use crate::gpui_app::store::Recovery;
            match recovery {
                Recovery::Login => this.open_login_view(cx),
                Recovery::InterconnectSettings => this.open_control_modal(ControlTab::Interconnect, cx),
            }
        }).detach();
        Self {
            focus_handle: cx.focus_handle(),
            ui_font,
            services,
            route,
            sidebar_popover_open: false,
            last_window_logged_in: None,
            window_rebuild_pending: false,
            account_generation,
            announced_account,
            interconnect,
            clipboard,
            mishare,
            notifications,
            remote_files,
            cloud_notes,
            cloud_todos,
            cloud_gallery,
            cloud_find,
            login,
            control,
            update_modal,
            focus_before_update: None,
        }
    }

    fn new_page<T: WorkspacePage + gpui::EventEmitter<PageEvent>>(
        cx: &mut Context<Self>,
        build: impl FnOnce(&mut Context<T>) -> T,
    ) -> Entity<T> {
        let page = cx.new(build);
        cx.subscribe(&page, |this, _, event, cx| {
            this.on_page_event(event.clone(), cx)
        })
        .detach();
        cx.observe(&page, |this, _, cx| {
            let open = this.has_open_scope_popover(cx);
            if open != this.sidebar_popover_open {
                this.sidebar_popover_open = open;
                cx.notify();
            }
        })
        .detach();
        page
    }

    fn on_page_event(&mut self, event: PageEvent, cx: &mut Context<Self>) {
        match event {
            PageEvent::Navigate(item) => self.select_sidebar_item(item, cx),
            PageEvent::OpenDeviceDetail(id) => {
                self.close_inline_detail(cx);
                self.interconnect
                    .update(cx, |page, cx| page.show_detail(id, cx));
                self.route.detail = Some(InlineSubpage::DeviceDetail);
                cx.notify();
            }
            PageEvent::OpenDeviceInfo => {
                if self.has_detail_device(cx) {
                    self.route.cloud_peer_open = false;
                    self.route.device_info_open = true;
                    cx.notify();
                }
            }
            PageEvent::OpenCloudPeer => {
                if self.can_show_cloud_peer_modal(cx) {
                    self.route.device_info_open = false;
                    self.route.cloud_peer_open = true;
                    cx.notify();
                }
            }
            PageEvent::OpenItemDetail(item) => self.open_item_detail(item, cx),
            PageEvent::CopyClipboard(item) => self
                .clipboard
                .update(cx, |page, cx| page.copy_record(item, cx)),
            PageEvent::ToggleClipboardFavorite(id) => self
                .clipboard
                .update(cx, |page, cx| page.toggle_favorite(id, cx)),
            PageEvent::CloseItemDetail => {
                if self.route.detail == Some(InlineSubpage::ItemDetail) {
                    self.close_inline_detail(cx);
                }
            }
            PageEvent::OpenRemoteFiles(id) => self.open_remote_files_for_device(id, cx),
            PageEvent::SendFiles(target) => self
                .mishare
                .update(cx, |page, cx| page.pick_and_send_files(target, Default::default(), cx)),
            PageEvent::OpenLogin => self.open_login_view(cx),
            PageEvent::CloseLogin => self.close_login_view(cx),
            PageEvent::OpenControl(tab, window) => {
                self.open_control_modal(tab, cx);
                let focus = self.focus_handle.clone();
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| window.focus(&focus, cx));
                });
            }
            PageEvent::OpenJoinCode(window) => {
                self.open_control_modal(ControlTab::Interconnect, cx);
                self.control
                    .update(cx, |modal, cx| modal.open_join_code_modal(cx));
                let focus = self.focus_handle.clone();
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| window.focus(&focus, cx));
                });
            }
            PageEvent::CloseControl => self.close_control_modal(cx),
            PageEvent::OpenUpdate => {
                if self.snapshot(cx).updater.phase.target().is_some() {
                    self.route.update_open = true;
                    cx.notify();
                }
            }
            PageEvent::CloseUpdate => self.close_update_modal(cx),
        }
    }

    /// 账号进入已登录态或换号时单源执行一次关闭登录页、连接提示与云同步；未登录时清空记录。
    fn sync_announced_account(&mut self, cx: &mut Context<Self>) {
        let generation = self.runtime.read(cx).account_generation();
        let snapshot = self.snapshot(cx);
        if !snapshot.logged_in {
            self.announced_account = None;
            return;
        }
        let key = (generation, snapshot.account_user_id.clone());
        if self.announced_account.as_ref() == Some(&key) {
            return;
        }
        self.announced_account = Some(key);
        self.close_login_view(cx);
        self.show_toast(
            crate::i18n::tr(
                "小米账号已连接并开启同步",
                "Xiaomi Account connected and syncing",
            ),
            cx,
        );
        self.sync_cloud_all(cx);
    }

    fn reset_account_route(&mut self, cx: &mut Context<Self>) {
        self.close_update_modal(cx);
        self.focus_before_update = None;
        page_update!(self, self.route.nav, cx, on_deactivate);
        self.close_inline_detail(cx);
        self.close_control_modal(cx);
        self.close_login_view(cx);
        self.route = WorkspaceRoute::default();
        if self.snapshot(cx).logged_in {
            page_update!(self, self.route.nav, cx, on_activate);
        } else {
            self.login.update(cx, |page, cx| page.on_activate(cx));
        }
        self.sync_announced_account(cx);
    }

    pub(crate) fn sidebar_nav(&self) -> SidebarNavItem {
        self.route.nav
    }
    pub(crate) fn has_subpage(&self) -> bool {
        self.route.login_open || self.route.detail.is_some()
    }
    pub(crate) fn is_control_open(&self) -> bool {
        self.route.control_open
    }

    pub(crate) fn current_view_title(&self) -> String {
        if self.route.login_open {
            return crate::i18n::tr("连接小米账号", "Sign in to Xiaomi Account").into();
        }
        match self.route.detail {
            Some(InlineSubpage::DeviceDetail) => crate::i18n::tr("设备详情", "Device Details").into(),
            Some(InlineSubpage::ItemDetail) => crate::i18n::tr("记录详情", "Item Details").into(),
            None => self.route.nav.label().into(),
        }
    }

    fn active_body(&self) -> AnyElement {
        if self.route.login_open {
            return self.login.clone().into_any_element();
        }
        match self.route.page() {
            SidebarNavItem::FindDevice => self.interconnect.clone().into_any_element(),
            SidebarNavItem::Clipboard => self.clipboard.clone().into_any_element(),
            SidebarNavItem::MiShare => self.mishare.clone().into_any_element(),
            SidebarNavItem::Notifications => self.notifications.clone().into_any_element(),
            SidebarNavItem::RemoteFiles => self.remote_files.clone().into_any_element(),
            SidebarNavItem::CloudNotes => self.cloud_notes.clone().into_any_element(),
            SidebarNavItem::CloudTodos => self.cloud_todos.clone().into_any_element(),
            SidebarNavItem::CloudGallery => self.cloud_gallery.clone().into_any_element(),
            SidebarNavItem::CloudFind => self.cloud_find.clone().into_any_element(),
        }
    }

    fn has_detail_device(&self, cx: &App) -> bool {
        self.route.detail == Some(InlineSubpage::DeviceDetail)
            && self
                .interconnect
                .read(cx)
                .detail_device(&self.snapshot(cx))
                .is_some()
    }

    fn can_show_cloud_peer_modal(&self, cx: &App) -> bool {
        if !self.has_detail_device(cx) {
            return false;
        }
        let snapshot = self.snapshot(cx);
        snapshot.device_profile.mode == crate::application_api::DeviceMode::MacBook
            && self
                .interconnect
                .read(cx)
                .detail_device(&snapshot)
                .is_some_and(|device| device.supports_ringfind())
    }

    fn active_escape_layer(&self, cx: &App) -> EscapeLayer {
        match self.route.escape_layer() {
            EscapeLayer::Page if self.cloud.read(cx).is_auth_modal_open() => {
                EscapeLayer::CloudAuth
            }
            other => other,
        }
    }

    fn close_device_detail(&mut self, cx: &mut Context<Self>) {
        self.route.device_info_open = false;
        self.route.cloud_peer_open = false;
        self.interconnect
            .update(cx, |page, cx| page.close_detail(cx));
    }

    fn open_item_detail(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        // 从设备详情进入记录时保留原查询，详情仍从同一份历史读取收藏和删除状态。
        if self.route.detail == Some(InlineSubpage::DeviceDetail) {
            self.close_device_detail(cx);
        } else {
            self.close_inline_detail(cx);
        }
        self.clipboard
            .update(cx, |page, cx| page.show_detail(item, cx));
        self.route.detail = Some(InlineSubpage::ItemDetail);
        cx.notify();
    }

    pub(crate) fn close_inline_detail(&mut self, cx: &mut Context<Self>) {
        match self.route.detail.take() {
            Some(InlineSubpage::DeviceDetail) => self.close_device_detail(cx),
            Some(InlineSubpage::ItemDetail) => {
                self.clipboard.update(cx, |page, cx| page.close_detail(cx))
            }
            None => return,
        }
        if self.route.nav == SidebarNavItem::FindDevice {
            self.query_history(Domain::Clipboard, crate::application_api::HistoryQuery::Hidden, cx);
        }
        cx.notify();
    }

    fn close_device_info(&mut self, cx: &mut Context<Self>) {
        self.route.device_info_open = false;
        cx.notify();
    }

    fn close_cloud_peer(&mut self, cx: &mut Context<Self>) {
        self.route.cloud_peer_open = false;
        self.interconnect.update(cx, |page, cx| {
            page.clear_confirmation(cx);
        });
        cx.notify();
    }

    pub(crate) fn open_login_view(&mut self, cx: &mut Context<Self>) {
        self.route.login_open = true;
        self.login.update(cx, |page, cx| page.on_activate(cx));
        cx.notify();
    }

    fn close_login_view(&mut self, cx: &mut Context<Self>) {
        self.route.login_open = false;
        self.login.update(cx, |page, cx| page.on_deactivate(cx));
        cx.notify();
    }

    /// 主窗口隐藏或关闭时通知登录页中止在途扫码轮询。
    pub(crate) fn on_window_hidden(&mut self, cx: &mut Context<Self>) {
        self.login.update(cx, |page, cx| page.on_window_hidden(cx));
    }

    /// 主窗口重新显示或重建后通知登录页按需恢复扫码轮询。
    pub(crate) fn on_window_shown(&mut self, cx: &mut Context<Self>) {
        self.login.update(cx, |page, cx| page.on_window_shown(cx));
    }

    pub(crate) fn open_control_modal(&mut self, tab: ControlTab, cx: &mut Context<Self>) {
        self.close_scope_popovers(cx);
        self.control
            .update(cx, |modal, cx| modal.select_tab(tab, cx));
        self.route.control_open = true;
        cx.notify();
    }

    pub(crate) fn close_control_modal(&mut self, cx: &mut Context<Self>) {
        self.control.update(cx, |modal, cx| modal.on_deactivate(cx));
        self.route.control_open = false;
        cx.notify();
    }

    fn close_update_modal(&mut self, cx: &mut Context<Self>) {
        self.update_modal.update(cx, |modal, cx| modal.on_deactivate(cx));
        self.route.update_open = false;
        cx.notify();
    }

    pub(crate) fn has_open_scope_popover(&self, cx: &App) -> bool {
        if self.active_escape_layer(cx) != EscapeLayer::Page || self.route.detail.is_some() {
            return false;
        }
        match self.route.nav {
            SidebarNavItem::FindDevice => self.interconnect.read(cx).has_open_popover(),
            SidebarNavItem::Clipboard => self.clipboard.read(cx).has_open_popover(),
            SidebarNavItem::MiShare => self.mishare.read(cx).has_open_popover(),
            SidebarNavItem::Notifications => self.notifications.read(cx).has_open_popover(),
            SidebarNavItem::RemoteFiles => self.remote_files.read(cx).has_open_popover(),
            SidebarNavItem::CloudNotes => self.cloud_notes.read(cx).has_open_popover(),
            SidebarNavItem::CloudTodos => self.cloud_todos.read(cx).has_open_popover(),
            SidebarNavItem::CloudGallery => self.cloud_gallery.read(cx).has_open_popover(),
            SidebarNavItem::CloudFind => self.cloud_find.read(cx).has_open_popover(),
        }
    }

    pub(crate) fn close_scope_popovers(&mut self, cx: &mut Context<Self>) {
        if self.has_open_scope_popover(cx) {
            page_update!(self, self.route.nav, cx, close_popovers);
            self.sidebar_popover_open = false;
            cx.notify();
        }
    }

    fn navigate(&mut self, item: SidebarNavItem, cx: &mut Context<Self>) {
        self.cloud.update(cx, |store, cx| store.close_auth_modal(cx));
        if self.route.login_open {
            self.close_login_view(cx);
        }
        if self.route.control_open {
            self.close_control_modal(cx);
        }
        self.close_inline_detail(cx);
        if self.route.nav != item {
            page_update!(self, self.route.nav, cx, on_deactivate);
        } else {
            page_update!(self, item, cx, close_popovers);
            page_update!(self, item, cx, clear_confirmation);
        }
        self.route.nav = item;
        self.sidebar_popover_open = false;
        cx.notify();
    }

    pub(crate) fn select_sidebar_item(&mut self, item: SidebarNavItem, cx: &mut Context<Self>) {
        self.navigate(item, cx);
        page_update!(self, item, cx, on_activate);
    }

    fn open_remote_files_for_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.navigate(SidebarNavItem::RemoteFiles, cx);
        self.remote_files
            .update(cx, |page, cx| page.open_for_device(device_id, cx));
    }

    /// 接收外部传入的待发送文件路径：未登录时给出提示，已登录时切换至互传页并暂存待发文件。
    pub(crate) fn open_mishare_send(
        &mut self,
        request: impl Into<crate::ipc::protocol::ExternalMiShareSend>,
        cx: &mut Context<Self>,
    ) {
        if !self.snapshot(cx).logged_in {
            self.show_toast(
                crate::i18n::tr(
                    "请先登录小米账号后再使用小米互传发送",
                    "Please sign in to your Xiaomi Account before sending with MiShare",
                ),
                cx,
            );
            return;
        }
        let crate::ipc::protocol::ExternalMiShareSend { paths, append } = request.into();
        self.navigate(SidebarNavItem::MiShare, cx);
        self.mishare
            .update(cx, |page, cx| page.stage_external_send_files(paths, append, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_api::{AppSnapshot, CloudMediaView};
    use crate::gpui_app::store::{Confirmable, test_support::TestBackend};
    use gpui::TestAppContext;

    #[gpui::test]
    fn escape_dispatches_to_top_modal_before_returning_from_detail(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let workspace = cx.new(|cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    ..Default::default()
                },
                cx,
            );
            InterconnectWorkspace::with_services(services, cx)
        });
        let device_page = workspace.read_with(cx, |root, _| root.interconnect.clone());
        device_page.update(cx, |_, cx| {
            cx.emit(PageEvent::OpenDeviceDetail("example-device".into()));
        });
        let window = cx.add_empty_window();
        workspace.update(window, |root, cx| {
            assert_eq!(root.route.detail, Some(InlineSubpage::DeviceDetail));
            root.open_control_modal(ControlTab::Interconnect, cx);
            root.control.update(cx, |modal, cx| {
                assert!(!modal.request_confirm("example-confirm", cx));
            });
            // 模拟登录流程已覆盖设置弹窗，不访问真实登录缓存或账号服务。
            root.route.login_open = true;
        });
        for layer in [
            EscapeLayer::Control,
            EscapeLayer::Control,
            EscapeLayer::Page,
        ] {
            window.update(|window, app| {
                workspace.update(app, |root, cx| {
                    root.on_cancel_or_back(&shortcuts::CancelOrBack, window, cx);
                    assert_eq!(root.route.escape_layer(), layer);
                    assert_eq!(root.route.detail, Some(InlineSubpage::DeviceDetail));
                })
            });
        }
        window.update(|window, app| {
            workspace.update(app, |root, cx| {
                root.on_cancel_or_back(&shortcuts::CancelOrBack, window, cx);
                assert_eq!(root.route.detail, None);
                assert_eq!(root.route.nav, SidebarNavItem::FindDevice);
            })
        });
    }

    #[gpui::test]
    fn gallery_keeps_arrow_key_context_after_closing_lightbox_info(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        cx.update(bind_workspace_keys);
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    ..Default::default()
                },
                cx,
            );
            services.update_cloud(cx, false, |snapshot| {
                snapshot.synced_at_ms = 1;
                snapshot.medias = ["example-first", "example-second"]
                    .into_iter()
                    .map(|id| CloudMediaView {
                        file_id: id.into(),
                        file_name: format!("{id}.jpg"),
                        media_type: "image".into(),
                        ..Default::default()
                    })
                    .collect();
            });
            let mut root = InterconnectWorkspace::with_services(services, cx);
            root.route.nav = SidebarNavItem::CloudGallery;
            root.cloud_gallery.update(cx, |page, cx| {
                page.open_lightbox_info_for_test("example-first", cx)
            });
            root
        });
        let (root_focus, gallery, gallery_focus) = cx.update(|_, app| {
            let root = workspace.read(app);
            (
                root.focus_handle.clone(),
                root.cloud_gallery.clone(),
                root.cloud_gallery.read(app).focus_handle(app),
            )
        });
        cx.update(|window, app| {
            window.focus(&gallery_focus, app);
            window.activate_window();
        });
        cx.simulate_keystrokes("escape");
        gallery.update(cx, |page, _| {
            assert_eq!(
                page.lightbox_state_for_test(),
                (Some("example-first"), false)
            )
        });
        cx.update(|window, _| assert!(gallery_focus.is_focused(window)));

        cx.simulate_keystrokes("right");
        gallery.update(cx, |page, _| {
            assert_eq!(
                page.lightbox_state_for_test(),
                (Some("example-second"), false)
            )
        });
        cx.simulate_keystrokes("left");
        gallery.update(cx, |page, _| {
            assert_eq!(
                page.lightbox_state_for_test(),
                (Some("example-first"), false)
            )
        });

        cx.simulate_keystrokes("escape");
        gallery.update(cx, |page, _| {
            assert_eq!(page.lightbox_state_for_test(), (None, false))
        });
        cx.update(|window, _| assert!(root_focus.is_focused(window)));
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn logged_out_window_renders_feedback_toast(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            services.show_toast("验证码发送失败，请稍后重试", cx);
            InterconnectWorkspace::with_services(services, cx)
        });
        cx.run_until_parked();
        workspace.update(cx, |root, cx| {
            assert!(!root.snapshot(cx).logged_in);
            assert_eq!(
                root.feedback.read(cx).message().as_deref(),
                Some("验证码发送失败，请稍后重试")
            );
        });
        assert!(
            cx.debug_bounds("workspace-feedback-toast").is_some(),
            "未登录态也必须绘制全局操作反馈 Toast"
        );
    }

    #[gpui::test]
    fn clipboard_detail_follows_record_id_across_favorite_and_delete(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let sample_item = crate::application_api::ClipboardItemView::from_json(
            &serde_json::json!({
                "id": 42,
                "content": "hello single source",
                "mime_type": "text/plain",
                "is_favorite": false,
            }),
        );
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    history: vec![sample_item.clone()].into(),
                    ..Default::default()
                },
                cx,
            );
            InterconnectWorkspace::with_services(services, cx)
        });
        let (clipboard, runtime) = cx.update(|_, app| {
            let root = workspace.read(app);
            (root.clipboard.clone(), root.runtime.clone())
        });
        clipboard.update(cx, |view, cx| {
            view.show_detail(sample_item, cx);
            assert_eq!(view.detail_id_for_test(), Some(42));
            assert!(!view.active_detail(cx).expect("detail").is_favorite);
        });

        runtime.update(cx, |rt, cx| {
            rt.mutate(Domain::Clipboard, |snap| snap.history[0].is_favorite = true, cx);
        });
        cx.run_until_parked();
        clipboard.update(cx, |view, cx| {
            assert!(
                view.active_detail(cx).expect("detail").is_favorite,
                "详情收藏态应直接从快照历史单源派生"
            );
        });

        runtime.update(cx, |rt, cx| {
            rt.mutate(Domain::Clipboard, |snap| snap.history.clear(), cx);
        });
        cx.run_until_parked();
        clipboard.update(cx, |view, cx| {
            assert_eq!(view.detail_id_for_test(), None);
            assert!(view.active_detail(cx).is_none());
        });
    }

    #[gpui::test]
    fn mishare_view_resets_selected_device_on_account_switch(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let dev_a = crate::application_api::DeviceInfo::from_json(&serde_json::json!({
            "device_id": "AAAA1111",
            "device_name": "Phone A",
            "connection_state": "connected",
            "sync_capable": true,
        }));
        let dev_b = crate::application_api::DeviceInfo::from_json(&serde_json::json!({
            "device_id": "BBBB2222",
            "device_name": "Phone B",
            "connection_state": "connected",
            "sync_capable": true,
        }));
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    account_user_id: "account_first".to_owned(),
                    devices: vec![dev_a].into(),
                    ..Default::default()
                },
                cx,
            );
            InterconnectWorkspace::with_services(services, cx)
        });
        let (mishare, runtime) = cx.update(|_, app| {
            let root = workspace.read(app);
            (root.mishare.clone(), root.runtime.clone())
        });
        mishare.update(cx, |view, _| {
            assert_eq!(view.selected_device_for_test(), Some("AAAA1111"));
        });

        runtime.update(cx, |rt, cx| {
            rt.replace(
                AppSnapshot {
                    logged_in: true,
                    account_user_id: "account_second".to_owned(),
                    devices: vec![dev_b].into(),
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        mishare.update(cx, |view, _| {
            assert_eq!(
                view.selected_device_for_test(),
                Some("BBBB2222"),
                "账号切换后应清空旧目标设备并重新选择新账号设备"
            );
        });
    }

    #[gpui::test]
    fn cold_start_logged_in_does_not_emit_spurious_account_toast(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    account_user_id: "fixture-user-1".into(),
                    ..Default::default()
                },
                cx,
            );
            InterconnectWorkspace::with_services(services, cx)
        });
        cx.run_until_parked();
        let runtime = workspace.read_with(cx, |root, cx| {
            assert_eq!(
                root.announced_account,
                Some((0, "fixture-user-1".to_owned()))
            );
            assert!(root.feedback.read(cx).message().is_none());
            root.runtime.clone()
        });

        // 同代次的账号资料更新不应重复弹“已连接”提示。
        runtime.update(cx, |rt, cx| {
            rt.mutate(
                Domain::Account,
                |snap| snap.account_nickname = "示例昵称".into(),
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert!(root.feedback.read(cx).message().is_none());
        });
    }

    #[gpui::test]
    fn account_transition_announces_once_and_closes_login_even_on_duplicate_events(
        cx: &mut TestAppContext,
    ) {
        let backend = TestBackend::new();
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut root = InterconnectWorkspace::with_services(services, cx);
            root.route.login_open = true;
            root
        });
        let (runtime, login) = workspace.read_with(cx, |root, _| {
            assert!(root.announced_account.is_none());
            assert!(root.route.login_open);
            (root.runtime.clone(), root.login.clone())
        });

        // 首次登录成功事件到达：关闭登录页、记录已播报账号并触发一次提示/云同步。
        runtime.update(cx, |rt, cx| {
            rt.mutate(
                Domain::Account,
                |snap| {
                    snap.logged_in = true;
                    snap.account_user_id = "fixture-user-1".into();
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert!(!root.route.login_open);
            assert_eq!(
                root.announced_account,
                Some((1, "fixture-user-1".to_owned()))
            );
            assert!(root.feedback.read(cx).message().is_some());
        });

        // 等首次提示自动过期后，再收到同代次 Domain::Account 与 CloseLogin 不应重复触发提示。
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(2500));
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert!(root.feedback.read(cx).message().is_none());
        });
        runtime.update(cx, |rt, cx| {
            rt.mutate(
                Domain::Account,
                |snap| snap.account_nickname = "资料已更新".into(),
                cx,
            );
        });
        login.update(cx, |_, cx| {
            cx.emit(PageEvent::CloseLogin);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert!(
                root.feedback.read(cx).message().is_none(),
                "同一账号代次的重复事件不应再次弹出连接提示"
            );
        });

        // 退出登录后清空已播报状态，再次登录不同账号时应重新触发一次。
        // 关闭后台执行器，避免退出后登录页激活扫码时触发真实网络请求。
        backend.client.system().shutdown();
        runtime.update(cx, |rt, cx| {
            rt.mutate(
                Domain::Account,
                |snap| {
                    snap.logged_in = false;
                    snap.account_user_id.clear();
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, _| {
            assert!(root.announced_account.is_none());
        });

        runtime.update(cx, |rt, cx| {
            rt.mutate(
                Domain::Account,
                |snap| {
                    snap.logged_in = true;
                    snap.account_user_id = "fixture-user-2".into();
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert!(!root.route.login_open);
            assert_eq!(
                root.announced_account,
                Some((3, "fixture-user-2".to_owned()))
            );
            assert!(root.feedback.read(cx).message().is_some());
        });
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn wifi_self_test_modal_closes_before_settings_on_escape(cx: &mut TestAppContext) {
        use crate::application_api::{
            SelfTestStepStatus, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
        };

        let backend = TestBackend::new();
        cx.update(bind_workspace_keys);
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let mut snapshot = AppSnapshot {
                logged_in: true,
                account_user_id: "fixture-user".into(),
                ..Default::default()
            };
            snapshot.p2p.self_test = WifiSelfTestReport {
                phase: WifiSelfTestPhase::Stage1Ready,
                stage: 1,
                steps: vec![WifiSelfTestStep {
                    index: 1,
                    title: "无线网卡硬件与驱动信息".into(),
                    status: SelfTestStepStatus::Passed,
                    detail: "示例驱动信息".into(),
                }],
                verification_grade: "Stage1Ready".into(),
                primary_interruptions: 0,
                summary: "阶段 1 检测完成".into(),
            };
            let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
            InterconnectWorkspace::with_services(services, cx)
        });
        cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
        cx.update(|window, app| {
            window.activate_window();
            let focus = workspace.read(app).focus_handle.clone();
            window.focus(&focus, app);
        });
        workspace.update(cx, |root, cx| {
            root.open_control_modal(ControlTab::Interconnect, cx);
        });
        cx.run_until_parked();

        let panel = cx.debug_bounds("settings-panel").unwrap();
        cx.simulate_event(gpui::ScrollEvent {
            position: panel.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-2000.))),
            ..Default::default()
        });
        cx.run_until_parked();

        let entry = cx.debug_bounds("settings-open-wifi-diagnostics").unwrap();
        cx.simulate_click(entry.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_some());
        assert!(cx.debug_bounds("settings-panel").is_some());

        // 第一次 Esc 仅关闭自检弹窗，设置弹窗保留在原分页。
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_none());
        assert!(cx.debug_bounds("settings-panel").is_some());
        assert!(workspace.read_with(cx, |root, _| root.is_control_open()));

        // 第二次 Esc 关闭设置弹窗。
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-panel").is_none());
        assert!(!workspace.read_with(cx, |root, _| root.is_control_open()));
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn cloud_auth_modal_opens_from_banner_focuses_code_input_and_closes_on_escape(
        cx: &mut TestAppContext,
    ) {
        let backend = TestBackend::new();
        cx.update(bind_workspace_keys);
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    account_user_id: "fixture-user".into(),
                    ..Default::default()
                },
                cx,
            );
            let mut root = InterconnectWorkspace::with_services(services, cx);
            root.select_sidebar_item(SidebarNavItem::CloudNotes, cx);
            root
        });
        let minimum = crate::gpui_app::workspace_window_sizes(true).1;
        cx.simulate_resize(minimum);
        cx.update(|window, app| {
            window.activate_window();
            let focus = workspace.read(app).focus_handle.clone();
            window.focus(&focus, app);
        });
        workspace.update(cx, |root, cx| {
            root.cloud.update(cx, |store, cx| {
                store.seed_auth_notice_for_test(cx);
            });
        });
        cx.run_until_parked();

        // 窄左栏仅展示精简提示条与「立即验证」入口，点击后弹出整窗居中的安全验证弹窗。
        let open_btn = cx.debug_bounds("cloud-auth-open").unwrap();
        assert!(cx.debug_bounds("cloud-auth-dialog").is_none());
        cx.simulate_click(open_btn.center(), Default::default());
        cx.run_until_parked();

        let mask = cx.debug_bounds("cloud-auth-backdrop").unwrap();
        let dialog = cx.debug_bounds("cloud-auth-dialog").unwrap();
        assert!(mask.size.width >= minimum.width - gpui::px(2.0));
        assert!((dialog.center() - mask.center()).magnitude() <= 1.0);
        assert!(cx.debug_bounds("cloud-auth-input").is_some());
        assert!(cx.debug_bounds("cloud-auth-send").is_some());
        assert!(cx.debug_bounds("cloud-auth-verify").is_some());

        // 验证码框应已自动获焦；按 Esc 仅收起弹窗，底部精简验证横幅保留以便随时重开。
        let input_focused = cx.update(|window, app| {
            workspace
                .read(app)
                .cloud
                .read(app)
                .verification_input()
                .is_some_and(|input| input.read(app).focus_handle(app).is_focused(window))
        });
        assert!(input_focused);

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("cloud-auth-dialog").is_none());
        assert!(cx.debug_bounds("cloud-auth-open").is_some());
    }

    #[gpui::test]
    fn mishare_external_send_continuation_appends_dedupes_preserves_folder_tail_and_replaces(
        cx: &mut TestAppContext,
    ) {
        use crate::ipc::protocol::ExternalMiShareSend;

        let root_dir = std::env::temp_dir().join(format!(
            "xi-mishare-append-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let sub_dir = root_dir.join("ignored-folder");
        std::fs::create_dir_all(&sub_dir).expect("创建续传测试目录");
        let f1 = root_dir.join("first.txt");
        let f2 = root_dir.join("second.txt");
        let f3 = root_dir.join("third.txt");
        for file in [&f1, &f2, &f3] {
            std::fs::write(file, "fixture").expect("创建续传测试文件");
        }

        let backend = TestBackend::new();
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: true,
                    account_user_id: "fixture-user".into(),
                    ..Default::default()
                },
                cx,
            );
            InterconnectWorkspace::with_services(services, cx)
        });
        cx.run_until_parked();

        // 1. 首批（append = false）暂存 f1、f2。
        workspace.update(cx, |root, cx| {
            root.open_mishare_send(
                ExternalMiShareSend {
                    paths: vec![f1.clone(), f2.clone()],
                    append: false,
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert_eq!(root.sidebar_nav(), SidebarNavItem::MiShare);
            assert_eq!(
                root.mishare.read(cx).pending_send_files_for_test(),
                &[f1.clone(), f2.clone()]
            );
        });

        // 2. 续传批次（append = true）应去重并按到达顺序追加 f3。
        workspace.update(cx, |root, cx| {
            root.open_mishare_send(
                ExternalMiShareSend {
                    paths: vec![f2.clone(), f3.clone()],
                    append: true,
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert_eq!(
                root.mishare.read(cx).pending_send_files_for_test(),
                &[f1.clone(), f2.clone(), f3.clone()]
            );
        });

        // 3. 纯文件夹续传尾批（append = true）不得清空已有暂存文件，并提示忽略文件夹数量与总文件数。
        workspace.update(cx, |root, cx| {
            root.open_mishare_send(
                ExternalMiShareSend {
                    paths: vec![sub_dir.clone()],
                    append: true,
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert_eq!(
                root.mishare.read(cx).pending_send_files_for_test(),
                &[f1.clone(), f2.clone(), f3.clone()]
            );
            let toast = root
                .feedback
                .read(cx)
                .message()
                .expect("纯文件夹续传尾批应弹出忽略文件夹提示");
            assert!(toast.contains('1') && toast.contains('3'), "实际提示：{toast}");
        });

        // 4. 新一轮非续传批次（append = false）应覆盖已有暂存文件。
        workspace.update(cx, |root, cx| {
            root.open_mishare_send(
                ExternalMiShareSend {
                    paths: vec![f3.clone()],
                    append: false,
                },
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |root, cx| {
            assert_eq!(
                root.mishare.read(cx).pending_send_files_for_test(),
                &[f3.clone()]
            );
        });

        let _ = std::fs::remove_dir_all(&root_dir);
    }
}
