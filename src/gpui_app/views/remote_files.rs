//! 远程手机文件管理视图（设备选择、分段分类筛选、虚拟化目录列表与拖拽上传）。

use std::sync::Arc;

use gpui::{
    div, prelude::*, px, svg, Context, ExternalPaths, Focusable, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled,
};

use crate::application_api::{Business, DeviceInfo, DeviceMode, RemoteFileCategory};
use crate::gpui_app::components::{
    reset_scroll, ui_button, ui_icon_button, ui_segmented_control, virtual_scroll_list_parts,
    ButtonSize, ButtonVariant, IconButtonExt, SegmentedOption, SegmentedSize, FONT_CAPTION,
    RADIUS_CARD_SM,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{available_owner, impl_page_services, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{App, Entity, PathPromptOptions, Render, Window};
use std::path::PathBuf;

mod actions;
mod connection;
mod name_editor;
mod row;
mod toolbar;
mod upload;
use name_editor::NameEdit;
use toolbar::ToolbarMenu;

/// 连续输入搜索时的防抖间隔：合并短时间内的按键变化，避免反复触发本地索引与远端 RPC 搜索。
const SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);

/// 批量上传完成后的结果摘要，用于部分失败或全部失败时保留原因并支持一键重试失败项。
#[derive(Clone, Debug)]
pub(super) struct UploadBatchReport {
    pub(super) device_id: String,
    pub(super) device_name: String,
    pub(super) remote_dir: String,
    pub(super) succeeded: usize,
    pub(super) failures: Vec<(PathBuf, String)>,
}

pub(crate) struct RemoteFilesView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    /// 业务归属变化后，原身份的目录结果与编辑确认不再有效。
    remote_owner: Option<DeviceMode>,
    /// 页面独占强引用。换号、改派或副身份失效时更换，旧回调通过弱引用观察撤销。
    remote_revision: Arc<u64>,
    request_generation: u64,
    remote_file_device_id: Option<String>,
    remote_file_current_path: String,
    remote_file_category: Option<RemoteFileCategory>,
    remote_file_states: Vec<crate::application_api::RemoteDeviceFileState>,
    remote_file_entries: Arc<Vec<crate::application_api::RemoteFileEntry>>,
    remote_file_loading: bool,
    last_upload_report: Option<UploadBatchReport>,
    name_edit: Option<NameEdit>,
    toolbar_menu: Option<ToolbarMenu>,
    name_input: Entity<TextInput>,
    remote_file_search_input: Entity<TextInput>,
    /// 待发防抖搜索任务；新输入、回车、清空、切换设备或离开页面时置 `None` 即自动取消。
    pending_search_task: Option<gpui::Task<()>>,
    #[cfg(test)]
    dispatched_searches: Vec<(String, String)>,
}

impl_page_services!(RemoteFilesView);

fn default_remote_file_device_id(devices: &[DeviceInfo]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.supports_remote_files() && !d.ip_addresses.is_empty())
        .or_else(|| devices.iter().find(|d| d.supports_remote_files()))
        .map(|d| d.id.clone())
}

impl RemoteFilesView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("输入名称…", "Enter name…"), false).with_tab_index(11)
        });
        let remote_file_search_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("搜索文件…", "Search files…"), false)
                .with_tab_index(10)
        });
        cx.subscribe(&name_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.submit_name(cx);
            }
        })
        .detach();
        cx.subscribe(
            &remote_file_search_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(text) => {
                    this.schedule_search_remote_files(text.clone(), cx);
                }
                TextInputEvent::Submitted(text) => {
                    this.pending_search_task = None;
                    this.search_remote_files(text.clone(), cx);
                }
            },
        )
        .detach();
        let initial_rf_dev_id = default_remote_file_device_id(&services.snapshot(cx).devices);
        let profile = services.snapshot(cx).device_profile;
        let remote_owner = available_owner(profile, Business::RemoteFile);

        let account_generation = services.runtime.read(cx).account_generation();
        cx.subscribe(&services.runtime, |this, runtime, domain, cx| {
            use crate::application_api::events::Domain;
            if !matches!(domain, Domain::Account | Domain::Device | Domain::Settings) {
                return;
            }
            let generation = runtime.read(cx).account_generation();
            let profile = this.snapshot(cx).device_profile;
            let owner = available_owner(profile, Business::RemoteFile);
            if generation != this.account_generation || owner != this.remote_owner
                || profile.identity_revision != *this.remote_revision
            {
                this.account_generation = generation;
                this.remote_owner = owner;
                this.remote_revision = Arc::new(profile.identity_revision);
                this.pending_search_task = None;
                this.request_generation = this.request_generation.wrapping_add(1);
                this.remote_file_device_id =
                    default_remote_file_device_id(&this.snapshot(cx).devices);
                this.remote_file_current_path = "/sdcard".into();
                this.remote_file_category = None;
                this.remote_file_states.clear();
                this.remote_file_entries = Arc::default();
                this.remote_file_loading = false;
                this.last_upload_report = None;
                this.name_edit = None;
                this.toolbar_menu = None;
                this.confirm.clear();
                this.remote_file_search_input
                    .update(cx, |i, cx| i.set_text_silent("", cx));
                this.name_input
                    .update(cx, |i, cx| i.set_text_silent("", cx));
                this.set_busy_message(None, cx);
            } else if *domain == Domain::Device && this.toolbar_menu == Some(ToolbarMenu::Add) {
                let has_device = this
                    .snapshot(cx)
                    .devices
                    .iter()
                    .any(|d| d.supports_remote_files())
                    || !this.remote_file_states.is_empty();
                if !has_device {
                    this.toolbar_menu = None;
                }
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: ConfirmGuard::default(),
            account_generation,
            remote_owner,
            remote_revision: Arc::new(profile.identity_revision),
            request_generation: 0,
            remote_file_device_id: initial_rf_dev_id,
            remote_file_current_path: "/sdcard".to_string(),
            remote_file_category: None,
            remote_file_states: Vec::new(),
            remote_file_entries: Arc::default(),
            remote_file_loading: false,
            last_upload_report: None,
            name_edit: None,
            toolbar_menu: None,
            name_input,
            remote_file_search_input,
            pending_search_task: None,
            #[cfg(test)]
            dispatched_searches: Vec::new(),
        }
    }

    pub(crate) fn open_for_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.close_popovers(cx);
        self.select_remote_file_device(device_id, cx);
    }

    /// 新的设备、目录、分类或搜索查询取代旧查询，迟到的结果不得覆盖当前列表。
    fn begin_request(&mut self, cx: &mut Context<Self>) -> u64 {
        self.pending_search_task = None;
        self.name_edit = None;
        self.request_generation = self.request_generation.wrapping_add(1);
        self.remote_file_loading = true;
        cx.notify();
        self.request_generation
    }

    fn finish_request(&mut self, generation: u64, cx: &App) -> bool {
        if self.request_generation != generation
            || self.account_generation != self.runtime.read(cx).account_generation()
        {
            return false;
        }
        self.remote_file_loading = false;
        true
    }

    fn remote_callback_current(&self, revision: &std::sync::Weak<u64>, cx: &App) -> bool {
        revision.upgrade().is_some()
            && self.account_generation == self.runtime.read(cx).account_generation()
            && *self.remote_revision == self.snapshot(cx).device_profile.identity_revision
    }

    fn refresh_if_current(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.remote_file_device_id.as_deref() == Some(device_id.as_str()) {
            self.reload_current_query(cx);
        }
    }

    fn reload_current_query(&mut self, cx: &mut Context<Self>) {
        if self.remote_owner.is_none() {
            return;
        }
        let query = self.remote_file_search_input.read(cx).text();
        if query.trim().is_empty() {
            self.refresh_remote_files(self.remote_file_device_id.clone(), cx);
        } else {
            self.search_remote_files(query, cx);
        }
    }
}

impl WorkspacePage for RemoteFilesView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        reset_scroll("remote-files-virtual-list");
        self.reload_current_query(cx);
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.pending_search_task = None;
        self.clear_confirmation(cx);
        self.close_popovers(cx);
        self.request_generation = self.request_generation.wrapping_add(1);
        self.remote_file_loading = false;
        self.last_upload_report = None;
        self.name_edit = None;
    }
    fn has_open_popover(&self) -> bool {
        self.toolbar_menu.is_some()
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.toolbar_menu.take().is_some() {
            self.confirm.clear();
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        }
        if self.name_edit.take().is_some() {
            cx.notify();
            return true;
        }
        if !self.remote_file_search_input.read(cx).text().is_empty() {
            self.pending_search_task = None;
            self.remote_file_search_input
                .update(cx, |i, cx| i.set_text_silent("", cx));
            self.refresh_remote_files(self.remote_file_device_id.clone(), cx);
            return true;
        }
        false
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.remote_owner.is_none() {
            return false;
        }
        self.close_popovers(cx);
        window.focus(&self.remote_file_search_input.read(cx).focus_handle(cx), cx);
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.remote_owner.is_none() {
            return;
        }
        self.close_popovers(cx);
        self.reload_current_query(cx);
        self.show_toast(tr("正在刷新远程文件目录…", "Refreshing remote files…"), cx);
    }
}

impl Render for RemoteFilesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let width = f32::from(window.bounds().size.width);
        if self.remote_owner.is_none() {
            let layout = PageLayout::for_records(width);
            return layout.page(SidebarNavItem::RemoteFiles, palette, div())
                .child(div().px(layout.inset)
                    .debug_selector(|| "rf-owner-unavailable".into())
                    .child(PageLayout::empty_state(
                        SidebarNavItem::RemoteFiles,
                        tr("远程文件身份未就绪", "Remote Files Unavailable"),
                        tr(
                            "请在设备互联设置中检查远程文件管理的身份和证书",
                            "Check the remote files identity and certificate in Interconnect settings.",
                        ),
                        palette,
                    )))
                .into_any_element();
        }
        self.render_remote_files_view(palette, width, cx).into_any_element()
    }
}

/// 将手机路径（如 `/sdcard/DCIM/Camera`）拆分为可点击跳转的面包屑序列 `(显示名, 完整路径)`。
fn build_remote_breadcrumbs(cur_path: &str) -> Vec<(String, String)> {
    let root_label = tr("内部存储", "Internal Storage").to_string();
    let trimmed = cur_path.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" || trimmed == "/sdcard" {
        return vec![(root_label, "/sdcard".to_string())];
    }
    let mut crumbs = vec![(root_label, "/sdcard".to_string())];
    let rel = trimmed
        .strip_prefix("/sdcard/")
        .or_else(|| trimmed.strip_prefix('/'))
        .unwrap_or(trimmed);
    let mut accum = if trimmed.starts_with("/sdcard/") {
        "/sdcard".to_string()
    } else {
        String::new()
    };
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        accum = format!("{accum}/{seg}");
        crumbs.push((seg.to_string(), accum.clone()));
    }
    crumbs
}

impl RemoteFilesView {
    fn render_remote_files_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut device_options: Vec<(String, String)> = Vec::new();
        for d in self
            .snapshot(cx)
            .devices
            .iter()
            .filter(|d| d.supports_remote_files())
        {
            if !d.id.is_empty()
                && !device_options
                    .iter()
                    .any(|(id, _)| id.eq_ignore_ascii_case(&d.id))
            {
                device_options.push((d.id.clone(), d.name.clone()));
            }
        }
        for s in &self.remote_file_states {
            if !s.device_id.is_empty()
                && !device_options
                    .iter()
                    .any(|(id, _)| id.eq_ignore_ascii_case(&s.device_id))
            {
                let name = if s.device_name.is_empty() {
                    s.device_id.clone()
                } else {
                    s.device_name.clone()
                };
                device_options.push((s.device_id.clone(), name));
            }
        }

        let is_ineligible_known = |id: &str| {
            self.snapshot(cx)
                .devices
                .iter()
                .any(|d| d.id.eq_ignore_ascii_case(id) && !d.supports_remote_files())
        };
        let selected_dev_id = self
            .remote_file_device_id
            .clone()
            .filter(|id| !is_ineligible_known(id))
            .filter(|id| {
                device_options.is_empty()
                    || device_options
                        .iter()
                        .any(|(did, _)| did.eq_ignore_ascii_case(id))
            })
            .or_else(|| {
                self.remote_file_states
                    .iter()
                    .find(|s| s.reachable)
                    .map(|s| s.device_id.clone())
            })
            .or_else(|| default_remote_file_device_id(&self.snapshot(cx).devices))
            .or_else(|| self.remote_file_states.first().map(|s| s.device_id.clone()))
            .unwrap_or_default();
        let active_state = if selected_dev_id.is_empty() {
            self.remote_file_states.first().cloned()
        } else {
            self.remote_file_states
                .iter()
                .find(|s| s.device_id.eq_ignore_ascii_case(&selected_dev_id))
                .cloned()
        };

        let selected_dev_name = device_options
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(&selected_dev_id))
            .map(|(_, name)| name.clone())
            .or_else(|| {
                active_state
                    .as_ref()
                    .map(|s| s.device_name.clone())
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or_else(|| tr("选择手机设备", "Select Device").to_string());

        let smb_ready = active_state.as_ref().is_some_and(connection::ready);
        let smb_readonly_index = active_state
            .as_ref()
            .is_some_and(connection::smb_init_failed);
        let waiting_confirmation = active_state
            .as_ref()
            .is_some_and(|s| s.auth_status == "waiting_phone_confirm");
        let connection_hint = active_state.as_ref().and_then(|s| s.localized_error());
        let is_connecting = active_state.as_ref().is_some_and(connection::pending);
        let retry = !is_connecting && connection_hint.is_some();
        let has_indexed_files = active_state
            .as_ref()
            .is_some_and(|s| s.indexed_file_count > 0);

        let cur_path = self.remote_file_current_path.clone();
        let is_root = cur_path == "/sdcard" || cur_path == "/";
        let selected_cat = self.remote_file_category;
        let breadcrumbs = build_remote_breadcrumbs(&cur_path);
        let layout = PageLayout::for_records(window_width);

        let dev_id_for_connect = selected_dev_id.clone();
        let dev_id_for_mount = selected_dev_id.clone();
        let show_parent =
            selected_cat.is_some() || !self.remote_file_search_input.read(cx).text().is_empty();
        let dev_id_for_up_bar = selected_dev_id.clone();
        let dev_id_for_drop = selected_dev_id.clone();
        let drop_revision = Arc::downgrade(&self.remote_revision);
        let dev_id_for_crumbs = selected_dev_id.clone();

        let entries_arc = self.remote_file_entries.clone();
        let entry_count = entries_arc.len();
        let dev_id_for_rows = selected_dev_id.clone();

        let has_eligible_devices = !device_options.is_empty();
        let can_upload = has_eligible_devices && !selected_dev_id.is_empty();
        let drop_dev_name = selected_dev_name.clone();
        let drop_cur_path = cur_path.clone();
        let connection = div()
            .debug_selector(|| "rf-connection".into())
            .ml_auto()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1p5()
            .when(!smb_ready, |row| {
                row.child(
                    ui_button(
                        "rf-connect-auth-btn",
                        if waiting_confirmation {
                            tr("待确认", "Confirm on Phone")
                        } else if is_connecting {
                            tr("连接中", "Connecting")
                        } else if retry {
                            tr("重试", "Retry")
                        } else {
                            tr("连接", "Connect")
                        },
                        ButtonVariant::AccentTint,
                        ButtonSize::Md,
                        palette,
                    )
                    .debug_selector(move || (if retry { "rf-retry" } else { "rf-connect" }).into())
                    .rounded_full()
                    .when(is_connecting || self.remote_file_loading, |button| {
                        button.opacity(0.82)
                    })
                    .when(
                        !self.remote_file_loading && !waiting_confirmation,
                        |button| {
                            button.on_click(cx.listener(move |this, _, _, cx| {
                                this.connect_remote_file_device(dev_id_for_connect.clone(), cx);
                            }))
                        },
                    ),
                )
            })
            .child(
                ui_button(
                    "rf-mount-open-btn",
                    tr("挂载", "Mount"),
                    ButtonVariant::Subtle,
                    ButtonSize::Md,
                    palette,
                )
                .rounded_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mount_and_open_remote_files(dev_id_for_mount.clone(), cx);
                })),
            );

        let page = layout
            .scoped_page(
                SidebarNavItem::RemoteFiles,
                palette,
                self.toolbar(
                    selected_dev_name,
                    active_state.as_ref(),
                    can_upload,
                    palette,
                    cx,
                ),
                self.toolbar_menu(device_options, &selected_dev_id, can_upload, palette, cx),
                cx,
            )
            .bg(palette.list_canvas)
            .when_some(self.name_edit.as_ref(), |col, edit| {
                col.child(
                    div()
                        .px(layout.inset)
                        .pb_2()
                        .child(self.name_editor(edit, palette, cx)),
                )
            });
        let filters = layout
            .filters()
            .child(ui_segmented_control(
                SegmentedSize::Page,
                false,
                palette,
                [
                    (None, tr("全部", "All")),
                    (Some(RemoteFileCategory::Image), tr("图片", "Images")),
                    (Some(RemoteFileCategory::Video), tr("视频", "Videos")),
                    (Some(RemoteFileCategory::Document), tr("文档", "Docs")),
                    (Some(RemoteFileCategory::Audio), tr("音频", "Audio")),
                    (Some(RemoteFileCategory::Archive), tr("压缩包", "Archives")),
                ]
                .into_iter()
                .enumerate()
                .map(|(idx, (cat_opt, label))| SegmentedOption {
                    id: ("rf-tab-cat", idx).into(),
                    label: label.into(),
                    selected: selected_cat == cat_opt,
                    on_click: Box::new(cx.listener(move |this, _, _, cx| {
                        this.set_remote_file_category(cat_opt, cx);
                    })),
                })
                .collect(),
            ))
            .when(selected_cat.is_none() && !is_root, |row| {
                let crumb_len = breadcrumbs.len();
                row.child(
                    ui_icon_button(
                        "rf-top-back-circle-btn",
                        "icons/arrow_left.svg",
                        palette.text_primary,
                        palette,
                    )
                    .with_hint(tr("返回上一级目录", "Parent folder"), palette)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.navigate_remote_parent_dir(dev_id_for_up_bar.clone(), cx);
                    })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1()
                        .children(breadcrumbs.into_iter().enumerate().map(
                            |(c_idx, (label, target_path))| {
                                let is_last = c_idx + 1 == crumb_len;
                                let d_id = dev_id_for_crumbs.clone();
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id(("rf-crumb", c_idx))
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(5.0))
                                            .when(!is_last, |el| {
                                                el.cursor_pointer()
                                                    .hover(move |s| s.bg(palette.surface_hover))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.open_remote_directory(
                                                            d_id.clone(),
                                                            target_path.clone(),
                                                            cx,
                                                        );
                                                    }))
                                            })
                                            .text_size(px(FONT_CAPTION))
                                            .font_weight(if is_last {
                                                gpui::FontWeight::SEMIBOLD
                                            } else {
                                                gpui::FontWeight::NORMAL
                                            })
                                            .text_color(if is_last {
                                                palette.text_primary
                                            } else {
                                                palette.text_secondary
                                            })
                                            .child(label),
                                    )
                                    .when(!is_last, |r| {
                                        r.child(
                                            svg()
                                                .path("icons/chevron_right.svg")
                                                .size(px(11.0))
                                                .text_color(palette.text_muted),
                                        )
                                    })
                            },
                        )),
                )
            })
            .child(connection);
        let upload_report_banner = self
            .last_upload_report
            .as_ref()
            .filter(|report| !report.failures.is_empty())
            .map(|report| {
                let failed = report.failures.len();
                let first_reason = report
                    .failures
                    .first()
                    .map(|(_, reason)| reason.as_str())
                    .unwrap_or_default();
                let all_failed = report.succeeded == 0;
                let summary = if all_failed {
                    match current_locale() {
                        Locale::ZhCn => format!("上传失败（共 {failed} 个文件）：{first_reason}"),
                        Locale::EnUs => format!("Upload failed ({failed} file(s)): {first_reason}"),
                    }
                } else {
                    match current_locale() {
                        Locale::ZhCn => format!(
                            "已上传 {} 个，{failed} 个失败（{} · {}）：{first_reason}",
                            report.succeeded, report.device_name, report.remote_dir
                        ),
                        Locale::EnUs => format!(
                            "Uploaded {}, {failed} failed ({} · {}): {first_reason}",
                            report.succeeded, report.device_name, report.remote_dir
                        ),
                    }
                };
                div()
                    .debug_selector(|| "rf-upload-report".into())
                    .flex_shrink_0()
                    .mx(layout.inset)
                    .mb_3()
                    .px_3()
                    .py_2()
                    .rounded(px(RADIUS_CARD_SM))
                    .bg(if all_failed {
                        palette.danger_bg
                    } else {
                        palette.warning_bg
                    })
                    .border_1()
                    .border_color(if all_failed {
                        palette.danger.opacity(0.35)
                    } else {
                        palette.warning.opacity(0.35)
                    })
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(FONT_CAPTION))
                            .text_color(if all_failed {
                                palette.danger
                            } else {
                                palette.warning_fg
                            })
                            .child(summary),
                    )
                    .child(
                        ui_button(
                            "rf-upload-retry-btn",
                            if all_failed {
                                tr("重试", "Retry")
                            } else {
                                tr("重试失败项", "Retry Failed")
                            },
                            ButtonVariant::Subtle,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "rf-upload-retry".into())
                        .rounded_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.retry_failed_uploads(cx);
                        })),
                    )
                    .child(
                        ui_button(
                            "rf-upload-report-close-btn",
                            tr("关闭", "Dismiss"),
                            ButtonVariant::Ghost,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "rf-upload-report-close".into())
                        .rounded_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.last_upload_report = None;
                            cx.notify();
                        })),
                    )
            });

        page.child(filters)
            .when(selected_cat.is_some() && can_upload, |page| {
                // 分类筛选视图下隐藏了面包屑，单独展示当前上传目标目录，非根目录支持一键切回 /sdcard。
                page.child(
                    div()
                        .debug_selector(|| "rf-upload-target-dir".into())
                        .flex_shrink_0()
                        .mx(layout.inset)
                        .mb_2p5()
                        .px_3()
                        .py_1p5()
                        .rounded(px(RADIUS_CARD_SM))
                        .bg(palette.surface_subtle)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(FONT_CAPTION))
                                .text_color(palette.text_secondary)
                                .child(match current_locale() {
                                    Locale::ZhCn => format!("目标目录：{cur_path}"),
                                    Locale::EnUs => format!("Upload target: {cur_path}"),
                                }),
                        )
                        .when(!is_root, |row| {
                            row.child(
                                ui_button(
                                    "rf-reset-upload-root-btn",
                                    tr("切回根目录", "Reset to /sdcard"),
                                    ButtonVariant::Ghost,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "rf-reset-upload-root".into())
                                .rounded_full()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.remote_file_current_path = "/sdcard".to_string();
                                    cx.notify();
                                })),
                            )
                        }),
                )
            })
            .children(upload_report_banner)
            .when_some(
                connection_hint.as_deref().filter(|_| entry_count > 0),
                |page, hint| {
                    page.child(
                        div()
                            .debug_selector(|| "rf-connection-hint".into())
                            .flex_shrink_0()
                            .mx(layout.inset)
                            .mb_3()
                            .px_3()
                            .py_2()
                            .rounded(px(RADIUS_CARD_SM))
                            .bg(if waiting_confirmation {
                                palette.accent_bg
                            } else {
                                palette.warning_bg
                            })
                            .text_color(palette.text_primary)
                            .text_size(px(FONT_CAPTION))
                            .child(if waiting_confirmation || smb_readonly_index {
                                hint.to_string()
                            } else {
                                match current_locale() {
                                    Locale::ZhCn => format!("{hint}。当前列表可能已过期。"),
                                    Locale::EnUs => format!("{hint}. The current list may be outdated."),
                                }
                            }),
                    )
                },
            )
            // 仅在存在可用目标设备时接收外部文件拖入，并在拖拽悬停顶部展示目标设备与完整目录。
            .child(
                PageLayout::body()
                    .id("rf-drop-zone")
                    .relative()
                    .when(can_upload, |body| {
                        body.group("rf-drop")
                            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                                style.bg(palette.drag_over_bg)
                            })
                            .on_drop(cx.listener(
                                move |this, paths: &ExternalPaths, _window, cx| {
                                    if !this.remote_callback_current(&drop_revision, cx) {
                                        return;
                                    }
                                    this.upload_remote_files_paths(
                                        dev_id_for_drop.clone(),
                                        paths.paths().to_vec(),
                                        cx,
                                    );
                                },
                            ))
                    })
                    .child(if entry_count == 0 {
                        div()
                            .w_full()
                            .px(layout.inset)
                            .child(if self.remote_file_loading {
                                PageLayout::empty_state(
                                    SidebarNavItem::RemoteFiles,
                                    tr("正在读取手机目录…", "Loading phone directory…"),
                                    "",
                                    palette,
                                )
                            } else if !has_eligible_devices {
                                PageLayout::empty_state(
                                    SidebarNavItem::RemoteFiles,
                                    tr("暂无支持远程文件的设备", "No Compatible Devices"),
                                    tr(
                                        "远程文件仅支持同账号的小米手机与小米平板",
                                        "Remote files are supported on Xiaomi phones and tablets signed into the same account",
                                    ),
                                    palette,
                                )
                            } else {
                                let subtitle = if let Some(hint) = connection_hint.as_deref() {
                                    hint.to_string()
                                } else if is_connecting {
                                    tr(
                                        "正在连接手机文件服务并同步目录索引…",
                                        "Connecting to phone file service and syncing index…",
                                    )
                                    .to_string()
                                } else if smb_ready || has_indexed_files {
                                    tr(
                                        "可将本机文件直接拖拽到此处上传",
                                        "Drag and drop local files here to upload",
                                    )
                                    .to_string()
                                } else {
                                    tr(
                                        "请点击「连接」读取手机文件",
                                        "Click Connect to browse files on your phone",
                                    )
                                    .to_string()
                                };
                                PageLayout::empty_state(
                                    SidebarNavItem::RemoteFiles,
                                    if waiting_confirmation {
                                        tr("等待手机确认", "Waiting for Phone Confirmation")
                                    } else if retry {
                                        tr("无法读取手机目录", "Unable to Read Directory")
                                    } else {
                                        tr("暂无文件", "No Files")
                                    },
                                    subtitle,
                                    palette,
                                )
                            })
                            .into_any_element()
                    } else {
                        PageLayout::record_list(virtual_scroll_list_parts(
                            "remote-files-virtual-list",
                            entry_count,
                            cx.processor(
                                move |this, range: std::ops::Range<usize>, _window, cx| {
                                    range
                                        .map(|idx| {
                                            let row = this.file_row(
                                                idx,
                                                &entries_arc[idx],
                                                &dev_id_for_rows,
                                                show_parent,
                                                palette,
                                                cx,
                                            );
                                            layout.record_slot().child(row)
                                        })
                                        .collect()
                                },
                            ),
                        ))
                        .into_any_element()
                    })
                    .when(can_upload, |body| {
                        body.child(
                            div()
                                .debug_selector(|| "rf-drop-target-banner".into())
                                .absolute()
                                .top_2()
                                .left(layout.inset)
                                .right(layout.inset)
                                .px_3()
                                .py_2()
                                .rounded(px(RADIUS_CARD_SM))
                                .bg(palette.accent_bg)
                                .border_1()
                                .border_color(palette.accent.opacity(0.45))
                                .text_size(px(FONT_CAPTION))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(palette.accent)
                                .invisible()
                                .group_drag_over::<ExternalPaths>("rf-drop", |s| s.visible())
                                .child(match current_locale() {
                                    Locale::ZhCn => {
                                        format!("松开上传至「{drop_dev_name}」：{drop_cur_path}")
                                    }
                                    Locale::EnUs => format!(
                                        "Drop to upload to \"{drop_dev_name}\": {drop_cur_path}"
                                    ),
                                }),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod entity_tests {
    use super::*;
    use crate::application_api::AppSnapshot;
    use crate::gpui_app::store::test_support::TestBackend;
    use gpui::TestAppContext;

    #[gpui::test]
    fn directory_renderers_share_the_loaded_entries(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let view = cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            RemoteFilesView::new(services, cx)
        });
        view.update(cx, |view, cx| {
            view.remote_file_entries = Arc::new(
                (0..1000)
                    .map(|i| crate::application_api::RemoteFileEntry {
                        name: format!("示例-{i}"),
                        path: format!("/sdcard/示例-{i}"),
                        parent_path: "/sdcard".into(),
                        is_dir: true,
                        size: 0,
                        category: RemoteFileCategory::All,
                        mirror_resource_url: None,
                        local_cache_path: None,
                    })
                    .collect(),
            );
            let entries = Arc::downgrade(&view.remote_file_entries);
            let palette = ThemePalette::resolve(Default::default(), gpui::WindowAppearance::Light);
            let _first = view.render_remote_files_view(palette, 850., cx);
            let _second = view.render_remote_files_view(palette, 1000., cx);
            // 两帧尚未绘制时，虚拟行回调与页面共同持有同一份目录。
            assert_eq!(entries.strong_count(), 3);
            view.remote_file_entries = Arc::default();
            assert_eq!(entries.upgrade().unwrap().len(), 1000);
            assert!(view.remote_file_entries.is_empty());
        });
    }

    #[gpui::test]
    fn remote_files_drop_stale_directory_requests_on_owner_change(cx: &mut TestAppContext) {
        use crate::application_api::{events::Domain, IdentityPlan};

        let backend = TestBackend::new();
        let view = cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            RemoteFilesView::new(services, cx)
        });
        let stale = view.update(cx, |view, cx| {
            let request = view.begin_request(cx);
            view.update_snapshot(Domain::Settings, cx, |snapshot| {
                let profile = &mut snapshot.device_profile;
                profile.custom_identities = true;
                profile.identity_plan = IdentityPlan::pair(profile.mode, DeviceMode::OtherPc);
                profile.identity_plan.assign(Business::RemoteFile, DeviceMode::OtherPc);
            });
            request
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(view.remote_owner, None);
            assert!(!view.finish_request(stale, cx));
            assert!(!view.remote_file_loading);
            view.update_snapshot(Domain::Settings, cx, |snapshot| {
                snapshot.device_profile.secondary_ready = true;
            });
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |view, _| view.remote_owner), Some(DeviceMode::OtherPc));
    }

    #[gpui::test]
    fn stale_directory_results_cannot_replace_new_search(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let view = cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            RemoteFilesView::new(services, cx)
        });
        view.update(cx, |view, cx| {
            let directory = view.begin_request(cx);
            let search = view.begin_request(cx);
            assert!(!view.finish_request(directory, cx));
            assert!(view.remote_file_loading);
            assert!(view.finish_request(search, cx));
            assert!(!view.remote_file_loading);
        });
    }
}

#[cfg(test)]
mod search_tests;

#[cfg(all(test, debug_assertions))]
mod toolbar_tests;
