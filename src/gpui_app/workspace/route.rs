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
            Self::FindDevice => crate::i18n::tr("设备互联", "Interconnect"),
            Self::Clipboard => crate::i18n::tr("剪贴板", "Clipboard"),
            Self::MiShare => crate::i18n::tr("小米互传", "MiShare"),
            Self::Notifications => crate::i18n::tr("通知流转", "Notifications"),
            Self::RemoteFiles => crate::i18n::tr("文件管理", "Files"),
            Self::CloudNotes => crate::i18n::tr("笔记", "Notes"),
            Self::CloudTodos => crate::i18n::tr("待办", "Tasks"),
            Self::CloudGallery => crate::i18n::tr("相册", "Photos"),
            Self::CloudFind => crate::i18n::tr("查找设备", "Find Device"),
        }
    }

    /// 本地互联使用可着色的矢量图标，云服务保留原应用图标。
    pub fn icon_path(self, selected: bool) -> &'static str {
        match self {
            Self::FindDevice => "icons/nav_devices_filled.svg",
            Self::Clipboard => "icons/nav_clipboard.svg",
            Self::MiShare => "icons/nav_transfer.svg",
            Self::Notifications => "icons/nav_notifications_filled.svg",
            Self::RemoteFiles => "icons/nav_files_filled.svg",
            Self::CloudNotes => "sidebar/notes.png",
            Self::CloudTodos if selected => "sidebar/scheduled_active.png",
            Self::CloudTodos => "sidebar/scheduled.png",
            Self::CloudGallery => "sidebar/photos.png",
            Self::CloudFind => "sidebar/find_device.png",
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
            Self::Account => crate::i18n::tr("我的账号", "Account"),
            Self::General => crate::i18n::tr("通用", "General"),
            Self::Interconnect => crate::i18n::tr("设备互联", "Interconnect"),
            Self::Diagnostics => crate::i18n::tr("诊断", "Diagnostics"),
            Self::About => crate::i18n::tr("关于", "About"),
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
    Update,
    Control,
    CloudAuth,
    CloudPeer,
    DeviceInfo,
    Page,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkspaceRoute {
    pub(super) nav: SidebarNavItem,
    pub(super) detail: Option<InlineSubpage>,
    /// 仅在设备详情存续期间有效，设置或登录覆盖时保留。
    pub(super) device_info_open: bool,
    /// 仅在 MacBook 身份的设备详情存续期间有效，设置或登录覆盖时保留。
    pub(super) cloud_peer_open: bool,
    pub(super) control_open: bool,
    pub(super) update_open: bool,
    pub(super) login_open: bool,
}

impl Default for WorkspaceRoute {
    fn default() -> Self {
        Self {
            nav: SidebarNavItem::FindDevice,
            detail: None,
            device_info_open: false,
            cloud_peer_open: false,
            control_open: false,
            update_open: false,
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
        } else if self.update_open {
            EscapeLayer::Update
        } else if self.control_open {
            EscapeLayer::Control
        } else if self.cloud_peer_open {
            EscapeLayer::CloudPeer
        } else if self.device_info_open {
            EscapeLayer::DeviceInfo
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
    fn sidebar_icons_are_embedded_and_visible() {
        use crate::gpui_app::assets::{embedded_bytes, EmbeddedImages};

        let renderer = gpui::SvgRenderer::new(std::sync::Arc::new(EmbeddedImages));
        let paths = ALL_NAV_ITEMS
            .into_iter()
            .flat_map(|item| [item.icon_path(false), item.icon_path(true)])
            .chain(["icons/settings.svg"])
            .collect::<std::collections::BTreeSet<_>>();
        for path in paths {
            let bytes = embedded_bytes(path).unwrap_or_else(|| panic!("缺少侧栏图标 {path}"));
            let visible = if path.ends_with(".svg") {
                let icon = renderer
                    .render_single_frame(&bytes, 1.0)
                    .unwrap_or_else(|err| panic!("侧栏图标 {path} 渲染失败 {err}"));
                icon.as_bytes(0).unwrap().chunks_exact(4).any(|p| p[3] > 0)
            } else {
                let icon = image::load_from_memory(&bytes)
                    .unwrap_or_else(|err| panic!("侧栏图标 {path} 解码失败 {err}"));
                icon.into_rgba8().pixels().any(|p| p[3] > 0)
            };
            assert!(visible, "侧栏图标 {path} 完全透明");
        }
    }

    #[test]
    fn cloud_service_icons_keep_the_original_artwork_when_selected() {
        for (item, path) in [
            (SidebarNavItem::CloudGallery, "sidebar/photos.png"),
            (SidebarNavItem::CloudNotes, "sidebar/notes.png"),
            (SidebarNavItem::CloudFind, "sidebar/find_device.png"),
        ] {
            assert_eq!(item.icon_path(false), path);
            assert_eq!(item.icon_path(true), path);
        }
    }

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
