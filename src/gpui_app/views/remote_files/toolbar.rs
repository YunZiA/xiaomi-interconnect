//! 文件页顶栏只展开一个菜单，设备选择和当前目录的添加操作共用页面遮罩。

use super::{NameEdit, PageLayout, RemoteFilesView, ThemePalette, WorkspacePage};
use crate::application_api::RemoteDeviceFileState;
use crate::gpui_app::components::{
    ui_icon_button, ui_popover_surface, IconButtonExt, FONT_MD, RADIUS_CARD, RADIUS_MD,
};
use crate::i18n::tr;
use gpui::{div, prelude::*, px, svg, Context, Div, Role, Stateful};

mod devices;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolbarMenu {
    Devices,
    Add,
}

impl RemoteFilesView {
    fn open_toolbar_menu(&mut self, menu: ToolbarMenu, cx: &mut Context<Self>) {
        self.confirm.clear();
        self.toolbar_menu = Some(menu);
        cx.notify();
    }

    pub(super) fn toolbar(
        &self,
        device_name: String,
        active_state: Option<&RemoteDeviceFileState>,
        can_upload: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let button = |id: &'static str, icon, label: &'static str, active| {
            let tint = if active {
                palette.accent
            } else {
                palette.text_secondary
            };
            ui_icon_button(id, icon, tint, palette)
                .debug_selector(move || id.into())
                .with_hint(label, palette)
        };
        let open = can_upload && self.toolbar_menu == Some(ToolbarMenu::Add);
        let active = open || (can_upload && matches!(self.name_edit, Some(NameEdit::Create { .. })));
        let add = button(
            "rf-add",
            "icons/plus.svg",
            if can_upload {
                tr("上传文件或新建文件夹", "Upload files or create folder")
            } else {
                tr(
                    "暂无可用设备，无法上传或新建",
                    "No available device to upload or create folder",
                )
            },
            active,
        )
        .aria_expanded(open)
        .when(!can_upload, |button| button.opacity(0.45).cursor_default())
        .when(can_upload, |button| {
            button
                .when(active, |button| button.bg(palette.accent_bg))
                .on_click(cx.listener(|this, _, _, cx| this.open_toolbar_menu(ToolbarMenu::Add, cx)))
        });
        let refresh = button(
            "rf-refresh",
            "icons/refresh.svg",
            tr("刷新文件列表", "Refresh file list"),
            self.remote_file_loading,
        )
        .on_click(cx.listener(|this, _, _, cx| this.reload_current_query(cx)));

        div()
            .child(self.device_button(device_name, active_state, palette, cx))
            .child(
                PageLayout::search(&self.remote_file_search_input, palette, cx)
                    .debug_selector(|| "rf-search".into()),
            )
            .child(
                PageLayout::actions()
                    .child(add)
                    .child(PageLayout::trailing_icon(refresh)),
            )
    }

    pub(super) fn toolbar_menu(
        &self,
        devices: Vec<(String, String)>,
        selected: &str,
        can_upload: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        Some(match self.toolbar_menu? {
            ToolbarMenu::Devices => self.device_menu(devices, selected, palette, cx),
            ToolbarMenu::Add if can_upload => self.add_menu(selected, palette, cx),
            ToolbarMenu::Add => return None,
        })
    }

    fn add_menu(&self, selected: &str, palette: ThemePalette, cx: &Context<Self>) -> Stateful<Div> {
        let item = |id: &'static str, icon: &'static str, label: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::MenuItem)
                .aria_label(label)
                .w_full()
                .h(px(28.0))
                .px_2p5()
                .rounded(px(RADIUS_MD))
                .cursor_pointer()
                .hover(move |s| s.bg(palette.surface_hover))
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(FONT_MD))
                .text_color(palette.text_primary)
                .child(
                    svg()
                        .path(icon)
                        .size(px(16.0))
                        .text_color(palette.text_secondary),
                )
                .child(label)
        };
        let upload_device = selected.to_owned();
        let revision = std::sync::Arc::downgrade(&self.remote_revision);
        let upload = item("rf-upload", "icons/upload.svg", tr("上传文件", "Upload Files"))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.remote_callback_current(&revision, cx) {
                    return;
                }
                this.close_popovers(cx);
                this.pick_and_upload_remote_file(upload_device.clone(), cx);
            }));
        let device = selected.to_owned();
        let creating = matches!(self.name_edit, Some(NameEdit::Create { .. }));
        let folder = if creating {
            item("rf-mkdir", "icons/close.svg", tr("取消新建", "Cancel"))
        } else {
            item(
                "rf-mkdir",
                "icons/folder_plus.svg",
                tr("新建文件夹", "New Folder"),
            )
        }
        .on_click(cx.listener(move |this, _, window, cx| {
            this.close_popovers(cx);
            if creating {
                this.name_edit = None;
            } else {
                this.edit_name(
                    NameEdit::Create {
                        device: device.clone(),
                        parent: this.remote_file_current_path.clone(),
                    },
                    window,
                    cx,
                );
            }
        }));

        ui_popover_surface("rf-add-menu", palette)
            .debug_selector(|| "rf-add-menu".into())
            .role(Role::Menu)
            .right_0()
            .w(px(136.0))
            .rounded(px(RADIUS_CARD))
            .border_1()
            .border_color(palette.selection_overlay)
            .p_1()
            .gap_0p5()
            .child(upload)
            .child(folder)
    }
}
