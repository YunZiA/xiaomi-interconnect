//! 工作台路由与模态层相互正交；详情实体只保存业务数据，根节点只保存路由标记。

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarNavItem {
    FindDevice,
    Clipboard,
    MiShare,
    Notifications,
    RemoteFiles,
    CloudNotes,
    CloudTodos,
    CloudGallery,
    CloudFind,
}

impl SidebarNavItem {
    pub fn label(self) -> &'static str {
        match self {
            Self::FindDevice => "设备互联",
            Self::Clipboard => "剪贴板",
            Self::MiShare => "小米互传",
            Self::Notifications => "通知流转",
            Self::RemoteFiles => "文件管理",
            Self::CloudNotes => "笔记",
            Self::CloudTodos => "待办",
            Self::CloudGallery => "相册",
            Self::CloudFind => "查找设备",
        }
    }

    /// 对缺少深色态 PNG 资源的「文件管理」导航项返回随主题着色的单色矢量 SVG；云服务等其余导航项保留原有 PNG 图标。
    pub fn svg_icon_path(self) -> Option<&'static str> {
        match self {
            Self::RemoteFiles => Some("icons/nav_files.svg"),
            Self::FindDevice
            | Self::Clipboard
            | Self::MiShare
            | Self::Notifications
            | Self::CloudNotes
            | Self::CloudTodos
            | Self::CloudGallery
            | Self::CloudFind => None,
        }
    }

    pub fn icon_filename(self, selected: bool, is_dark: bool) -> &'static str {
        match (self, selected, is_dark) {
            (Self::FindDevice, true, false) => "interconnect.png",
            (Self::FindDevice, true, true) => "interconnect_dark.png",
            (Self::FindDevice, false, false) => "interconnect_muted.png",
            (Self::FindDevice, false, true) => "interconnect_muted_dark.png",
            (Self::Clipboard, true, false) => "clipboard.png",
            (Self::Clipboard, true, true) => "clipboard_dark.png",
            (Self::Clipboard, false, false) => "clipboard_muted.png",
            (Self::Clipboard, false, true) => "clipboard_muted_dark.png",
            (Self::MiShare, true, false) => "mishare.png",
            (Self::MiShare, true, true) => "mishare_dark.png",
            (Self::MiShare, false, false) => "mishare_muted.png",
            (Self::MiShare, false, true) => "mishare_muted_dark.png",
            (Self::Notifications, true, false) => "notifications.png",
            (Self::Notifications, true, true) => "notifications_dark.png",
            (Self::Notifications, false, false) => "notifications_muted.png",
            (Self::Notifications, false, true) => "notifications_muted_dark.png",
            (Self::RemoteFiles, true, _) => "my_files_active.png",
            (Self::RemoteFiles, false, _) => "my_files.png",
            (Self::CloudNotes, _, _) => "notes.png",
            (Self::CloudTodos, true, _) => "scheduled_active.png",
            (Self::CloudTodos, false, _) => "scheduled.png",
            (Self::CloudGallery, _, _) => "photos.png",
            (Self::CloudFind, _, _) => "find_device.png",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlTab {
    Account,
    General,
    Interconnect,
    Diagnostics,
    About,
}

impl ControlTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::Account => "我的账号",
            Self::General => "通用",
            Self::Interconnect => "设备互联",
            Self::Diagnostics => "诊断",
            Self::About => "关于",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InlineSubpage {
    DeviceDetail,
    ItemDetail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EscapeLayer {
    Login,
    Control,
    Page,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkspaceRoute {
    pub(super) nav: SidebarNavItem,
    pub(super) detail: Option<InlineSubpage>,
    pub(super) control_open: bool,
    pub(super) login_open: bool,
}

impl Default for WorkspaceRoute {
    fn default() -> Self {
        Self {
            nav: SidebarNavItem::FindDevice,
            detail: None,
            control_open: false,
            login_open: false,
        }
    }
}

impl WorkspaceRoute {
    /// 底座始终取导航或内联详情的目标，不受设置和登录浮层影响。
    pub(super) fn page(self) -> SidebarNavItem {
        match self.detail {
            Some(InlineSubpage::DeviceDetail) => SidebarNavItem::FindDevice,
            Some(InlineSubpage::ItemDetail) => SidebarNavItem::Clipboard,
            None => self.nav,
        }
    }

    pub(super) fn escape_layer(self) -> EscapeLayer {
        if self.login_open {
            EscapeLayer::Login
        } else if self.control_open {
            EscapeLayer::Control
        } else {
            EscapeLayer::Page
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_NAV_ITEMS: [SidebarNavItem; 9] = [
        SidebarNavItem::FindDevice,
        SidebarNavItem::Clipboard,
        SidebarNavItem::MiShare,
        SidebarNavItem::Notifications,
        SidebarNavItem::RemoteFiles,
        SidebarNavItem::CloudNotes,
        SidebarNavItem::CloudTodos,
        SidebarNavItem::CloudGallery,
        SidebarNavItem::CloudFind,
    ];

    #[test]
    fn test_sidebar_nav_item_main_view_mode_mapping() {
        for nav in ALL_NAV_ITEMS {
            let route = WorkspaceRoute {
                nav,
                ..Default::default()
            };
            assert_eq!(route.page(), nav);
        }
    }

    #[test]
    fn test_resolve_effective_view_mode_in_settings_modal() {
        for nav in ALL_NAV_ITEMS {
            let route = WorkspaceRoute {
                nav,
                control_open: true,
                ..Default::default()
            };
            assert_eq!(route.page(), nav);
            assert_eq!(route.escape_layer(), EscapeLayer::Control);
        }
    }

    #[test]
    fn test_resolve_effective_view_mode_when_not_in_modal() {
        let route = WorkspaceRoute {
            nav: SidebarNavItem::FindDevice,
            detail: Some(InlineSubpage::ItemDetail),
            ..Default::default()
        };
        assert_eq!(route.page(), SidebarNavItem::Clipboard);
    }

    #[test]
    fn login_and_control_close_in_lifo_order_without_erasing_detail() {
        let mut route = WorkspaceRoute {
            detail: Some(InlineSubpage::DeviceDetail),
            control_open: true,
            login_open: true,
            ..Default::default()
        };
        assert_eq!(route.escape_layer(), EscapeLayer::Login);
        route.login_open = false;
        assert_eq!(route.escape_layer(), EscapeLayer::Control);
        route.control_open = false;
        assert_eq!(route.escape_layer(), EscapeLayer::Page);
        assert_eq!(route.detail, Some(InlineSubpage::DeviceDetail));
        assert_eq!(route.page(), SidebarNavItem::FindDevice);
    }
}
