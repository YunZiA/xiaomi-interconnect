//! 远程手机文件管理视图（紧凑顶栏、分段分类筛选、虚拟化目录列表与拖拽上传）。

use std::sync::Arc;

use gpui::{
    Context, ExternalPaths, Focusable, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div, img, prelude::*, px, svg,
};

use crate::gpui_app::assets::{file_type_icon, resolve_file_name_icon_opt};
use crate::gpui_app::backend::format_bytes;
use crate::gpui_app::components::reset_scroll;
use crate::gpui_app::components::virtual_scroll_list;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, SegmentedOption, SegmentedSize,
    WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt, render_popover_menu_row, ui_button,
    ui_empty_state_card, ui_grouped_card, ui_icon_button, ui_popover_backdrop,
    ui_popover_surface, ui_segmented_control,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{WorkspacePage, impl_page_services};
use gpui::{App, Entity, PathPromptOptions, Render, Window};
use std::path::PathBuf;

mod actions;

pub(crate) struct RemoteFilesView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    request_generation: u64,
    remote_file_device_id: Option<String>,
    remote_file_current_path: String,
    remote_file_category: Option<crate::gpui_app::backend::RemoteFileCategory>,
    remote_file_states: Vec<crate::gpui_app::backend::RemoteDeviceFileState>,
    remote_file_entries: Vec<crate::gpui_app::backend::RemoteFileEntry>,
    remote_file_loading: bool,
    remote_file_mkdir_open: bool,
    remote_file_device_menu_open: bool,
    remote_file_mkdir_input: Entity<TextInput>,
    remote_file_search_input: Entity<TextInput>,
}

impl_page_services!(RemoteFilesView);

impl RemoteFilesView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let remote_file_mkdir_input =
            cx.new(|cx| TextInput::new(cx, "文件夹名称…", false).with_tab_index(11));
        let remote_file_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索文件…", false).with_tab_index(10));
        cx.subscribe(
            &remote_file_mkdir_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(_) = event {
                    let dev_id = this
                        .remote_file_device_id
                        .clone()
                        .or_else(|| this.snapshot(cx).devices.first().map(|d| d.id.clone()))
                        .unwrap_or_default();
                    if !dev_id.is_empty() {
                        this.submit_remote_mkdir(dev_id, cx);
                    }
                }
            },
        )
        .detach();
        cx.subscribe(
            &remote_file_search_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(text) | TextInputEvent::Submitted(text) => {
                    this.search_remote_files(text.clone(), cx);
                }
            },
        )
        .detach();
        let initial_rf_dev_id = services.snapshot(cx).devices.first().map(|d| d.id.clone());

        let account_generation = services.runtime.read(cx).account_generation();
        cx.observe(&services.runtime, |this, runtime, cx| {
            let generation = runtime.read(cx).account_generation();
            if generation != this.account_generation {
                this.account_generation = generation;
                this.request_generation = this.request_generation.wrapping_add(1);
                this.remote_file_device_id =
                    this.snapshot(cx).devices.first().map(|d| d.id.clone());
                this.remote_file_current_path = "/sdcard".into();
                this.remote_file_category = None;
                this.remote_file_states.clear();
                this.remote_file_entries.clear();
                this.remote_file_loading = false;
                this.remote_file_mkdir_open = false;
                this.remote_file_device_menu_open = false;
                this.confirm.clear();
                this.remote_file_search_input
                    .update(cx, |i, cx| i.set_text_silent("", cx));
                this.remote_file_mkdir_input
                    .update(cx, |i, cx| i.set_text_silent("", cx));
                this.set_busy_message(None, cx);
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: ConfirmGuard::default(),
            account_generation,
            request_generation: 0,
            remote_file_device_id: initial_rf_dev_id,
            remote_file_current_path: "/sdcard".to_string(),
            remote_file_category: None,
            remote_file_states: Vec::new(),
            remote_file_entries: Vec::new(),
            remote_file_loading: false,
            remote_file_mkdir_open: false,
            remote_file_device_menu_open: false,
            remote_file_mkdir_input,
            remote_file_search_input,
        }
    }

    pub(crate) fn open_for_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.close_popovers(cx);
        self.select_remote_file_device(device_id, cx);
    }

    /// 新的设备、目录、分类或搜索查询取代旧查询，迟到的结果不得覆盖当前列表。
    fn begin_request(&mut self, cx: &mut Context<Self>) -> u64 {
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

    fn refresh_if_current(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.remote_file_device_id.as_deref() == Some(device_id.as_str()) {
            self.refresh_remote_files(Some(device_id), cx);
        }
    }
}

impl WorkspacePage for RemoteFilesView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(self.remote_file_device_id.clone(), cx);
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.clear_confirmation(cx);
        self.close_popovers(cx);
        self.remote_file_mkdir_open = false;
    }
    fn has_open_popover(&self) -> bool {
        self.remote_file_device_menu_open
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.remote_file_device_menu_open {
            self.remote_file_device_menu_open = false;
            self.confirm.clear();
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        }
        if self.remote_file_mkdir_open {
            self.remote_file_mkdir_open = false;
            cx.notify();
            return true;
        }
        if !self.remote_file_search_input.read(cx).text().is_empty() {
            self.remote_file_search_input
                .update(cx, |i, cx| i.set_text_silent("", cx));
            self.refresh_remote_files(self.remote_file_device_id.clone(), cx);
            return true;
        }
        false
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.focus(&self.remote_file_search_input.read(cx).focus_handle(cx), cx);
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_remote_files(self.remote_file_device_id.clone(), cx);
        self.show_toast("正在刷新远程文件目录…", cx);
    }
}

impl Render for RemoteFilesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_remote_files_view(palette, f32::from(window.bounds().size.width), cx)
    }
}

#[cfg(test)]
mod entity_tests {
    use super::*;
    use crate::gpui_app::{backend::AppSnapshot, store::test_support::TestBackend};
    use gpui::TestAppContext;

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

use crate::gpui_app::backend::RemoteFileCategory;

/// 将手机路径（如 `/sdcard/DCIM/Camera`）拆分为可点击跳转的面包屑序列 `(显示名, 完整路径)`。
fn build_remote_breadcrumbs(cur_path: &str) -> Vec<(String, String)> {
    let trimmed = cur_path.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" || trimmed == "/sdcard" {
        return vec![("内部存储".to_string(), "/sdcard".to_string())];
    }
    let mut crumbs = vec![("内部存储".to_string(), "/sdcard".to_string())];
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
        let mut pill_devices: Vec<(String, String)> = Vec::new();
        for d in &self.snapshot(cx).devices {
            if !d.id.is_empty() && !pill_devices.iter().any(|(id, _)| id == &d.id) {
                pill_devices.push((d.id.clone(), d.name.clone()));
            }
        }
        for s in &self.remote_file_states {
            if !s.device_id.is_empty() && !pill_devices.iter().any(|(id, _)| id == &s.device_id) {
                let name = if s.device_name.is_empty() {
                    s.device_id.clone()
                } else {
                    s.device_name.clone()
                };
                pill_devices.push((s.device_id.clone(), name));
            }
        }

        let selected_dev_id = self
            .remote_file_device_id
            .clone()
            .or_else(|| {
                self.remote_file_states
                    .iter()
                    .find(|s| !s.peer_ip.is_empty())
                    .map(|s| s.device_id.clone())
            })
            .or_else(|| {
                self.snapshot(cx)
                    .devices
                    .iter()
                    .find(|d| !d.ip_addresses.is_empty())
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.remote_file_states.first().map(|s| s.device_id.clone()))
            .or_else(|| self.snapshot(cx).devices.first().map(|d| d.id.clone()))
            .unwrap_or_default();
        let active_state = if selected_dev_id.is_empty() {
            self.remote_file_states.first().cloned()
        } else {
            self.remote_file_states
                .iter()
                .find(|s| s.device_id.eq_ignore_ascii_case(&selected_dev_id))
                .cloned()
        };

        let selected_dev_name = pill_devices
            .iter()
            .find(|(id, _)| id == &selected_dev_id)
            .map(|(_, name)| name.clone())
            .or_else(|| {
                active_state
                    .as_ref()
                    .map(|s| s.device_name.clone())
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or_else(|| "选择手机设备".to_string());

        let is_authorized = active_state.as_ref().is_some_and(|s| {
            s.samba_info.is_some()
                || s.auth_status == "authorized"
                || s.indexed_file_count > 0
                || !s.storage_info.is_empty()
        });

        let storage_summary = active_state
            .as_ref()
            .and_then(|s| s.storage_info.first())
            .filter(|info| info.total_size > 0)
            .map(|info| {
                let used = info.total_size.saturating_sub(info.available_size);
                format!("{} / {}", format_bytes(used), format_bytes(info.total_size))
            });

        let cur_path = self.remote_file_current_path.clone();
        let is_root = cur_path == "/sdcard" || cur_path == "/";
        let selected_cat = self.remote_file_category;
        let breadcrumbs = build_remote_breadcrumbs(&cur_path);
        let compact = window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };

        let dev_id_for_connect = selected_dev_id.clone();
        let dev_id_for_mount = selected_dev_id.clone();
        let dev_id_for_upload = selected_dev_id.clone();
        let dev_id_for_refresh = selected_dev_id.clone();
        let dev_id_for_up_bar = selected_dev_id.clone();
        let dev_id_for_mkdir = selected_dev_id.clone();
        let dev_id_for_drop = selected_dev_id.clone();
        let dev_id_for_crumbs = selected_dev_id.clone();

        let entries_arc = Arc::new(self.remote_file_entries.clone());
        let entry_count = entries_arc.len();
        let dev_id_for_rows = selected_dev_id.clone();

        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // 1. 单层 44px 顶栏（机型切换触发器 + 存储概览 + 内联搜索与精炼工具组）
            .child(
                div()
                    .w_full()
                    .h(px(HEADER_HEIGHT_PX))
                    .flex_shrink_0()
                    .pl(outer_px)
                    .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .window_drag_area()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(selected_cat.is_none() && !is_root, |row| {
                                row.child(
                                    ui_icon_button(
                                        "rf-top-back-circle-btn",
                                        "icons/arrow_left.svg",
                                        palette.text_primary,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.navigate_remote_parent_dir(
                                            dev_id_for_up_bar.clone(),
                                            cx,
                                        );
                                    })),
                                )
                            })
                            .child(
                                div()
                                    .id("rf-device-scope-btn")
                                    .px_2()
                                    .py_1()
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.remote_file_device_menu_open =
                                            !this.remote_file_device_menu_open;
                                        cx.notify();
                                    }))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .max_w(px(160.0))
                                            .truncate()
                                            .text_size(px(15.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child(selected_dev_name),
                                    )
                                    .child(
                                        svg()
                                            .path("icons/chevron_down.svg")
                                            .size(px(13.5))
                                            .flex_shrink_0()
                                            .text_color(palette.text_secondary),
                                    ),
                            )
                            .when_some(storage_summary, |row, summary| {
                                row.child(
                                    div()
                                        .whitespace_nowrap()
                                        .text_size(px(11.5))
                                        .text_color(palette.text_muted)
                                        .child(summary),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .w(px(168.0))
                                    .h(px(28.0))
                                    .px_2p5()
                                    .rounded(px(7.0))
                                    .bg(palette.input_bg)
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        svg()
                                            .path("icons/search.svg")
                                            .size(px(13.0))
                                            .flex_shrink_0()
                                            .text_color(palette.text_muted),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.5))
                                            .text_color(palette.text_primary)
                                            .child(self.remote_file_search_input.clone()),
                                    ),
                            )
                            .when(!is_authorized, |row| {
                                row.child(
                                    ui_button(
                                        "rf-connect-auth-btn",
                                        "连接",
                                        ButtonVariant::AccentTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.connect_remote_file_device(
                                            dev_id_for_connect.clone(),
                                            cx,
                                        );
                                    })),
                                )
                            })
                            .child(
                                ui_button(
                                    "rf-mount-open-btn",
                                    "挂载",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.mount_and_open_remote_files(dev_id_for_mount.clone(), cx);
                                })),
                            )
                            .child(
                                ui_icon_button(
                                    "rf-circle-upload-btn",
                                    "icons/plus.svg",
                                    palette.text_secondary,
                                    palette,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick_and_upload_remote_file(
                                        dev_id_for_upload.clone(),
                                        cx,
                                    );
                                })),
                            )
                            .child(
                                ui_icon_button(
                                    "rf-circle-mkdir-btn",
                                    "icons/folder_plus.svg",
                                    if self.remote_file_mkdir_open {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .when(self.remote_file_mkdir_open, |b| b.bg(palette.accent_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.remote_file_mkdir_open = !this.remote_file_mkdir_open;
                                    if this.remote_file_mkdir_open {
                                        let h = this.remote_file_mkdir_input.read(cx).focus_handle(cx);
                                        window.focus(&h, cx);
                                    }
                                    cx.notify();
                                })),
                            )
                            .child(
                                ui_icon_button(
                                    "rf-circle-refresh-btn",
                                    "icons/refresh.svg",
                                    if self.remote_file_loading {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.refresh_remote_files(
                                        Some(dev_id_for_refresh.clone()),
                                        cx,
                                    );
                                })),
                            ),
                    ),
            )
            // 2. 分段分类筛选 + 内联子目录面包屑
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(outer_px)
                    .pt_0p5()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(self.remote_file_mkdir_open, |el| {
                        el.child(
                            ui_grouped_card(palette).py_2().child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(self.remote_file_mkdir_input.clone()),
                                    )
                                    .child(
                                        ui_button(
                                            "rf-mkdir-confirm-btn",
                                            "创建",
                                            ButtonVariant::Primary,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.submit_remote_mkdir(dev_id_for_mkdir.clone(), cx);
                                        })),
                                    )
                                    .child(
                                        ui_button(
                                            "rf-mkdir-cancel-btn",
                                            "取消",
                                            ButtonVariant::Ghost,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.remote_file_mkdir_open = false;
                                            cx.notify();
                                        })),
                                    ),
                            ),
                        )
                    })
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2p5()
                            .child(ui_segmented_control(
                                SegmentedSize::Sm,
                                false,
                                palette,
                                [
                                    (None, "全部"),
                                    (Some(RemoteFileCategory::Image), "图片"),
                                    (Some(RemoteFileCategory::Video), "视频"),
                                    (Some(RemoteFileCategory::Document), "文档"),
                                    (Some(RemoteFileCategory::Audio), "音频"),
                                    (Some(RemoteFileCategory::Archive), "压缩包"),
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
                                                                    .hover(move |s| {
                                                                        s.bg(palette.surface_hover)
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.open_remote_directory(
                                                                                d_id.clone(),
                                                                                target_path.clone(),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                            })
                                                            .text_size(px(12.0))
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
                            }),
                    ),
            )
            // 3. 主内容区（支持外部文件拖入上传 + 高密度虚拟化文件列表）
            .child(
                div()
                    .id("rf-drop-zone")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .drag_over::<ExternalPaths>(move |style, _, _, _| {
                        style.bg(palette.drag_over_bg)
                    })
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, _window, cx| {
                        this.upload_remote_files_paths(
                            dev_id_for_drop.clone(),
                            paths.paths().to_vec(),
                            cx,
                        );
                    }))
                    .child(if entry_count == 0 {
                        div()
                            .w_full()
                            .px(outer_px)
                            .pt_1()
                            .child(if self.remote_file_loading {
                                ui_empty_state_card(
                                    "正在读取手机目录…",
                                    "",
                                    true,
                                    palette,
                                )
                            } else {
                                let subtitle = if let Some(err) =
                                    active_state.as_ref().and_then(|s| s.last_error.as_deref())
                                {
                                    err.to_string()
                                } else if active_state
                                    .as_ref()
                                    .is_some_and(|s| s.auth_status == "connecting")
                                {
                                    "正在连接手机文件服务并同步目录索引…".to_string()
                                } else if is_authorized {
                                    "可将本机文件直接拖拽到此处上传".to_string()
                                } else {
                                    "请点击右上角「连接」读取手机文件".to_string()
                                };
                                ui_empty_state_card(
                                    "暂无文件",
                                    subtitle,
                                    true,
                                    palette,
                                )
                            })
                            .into_any_element()
                    } else {
                        virtual_scroll_list(
                            "remote-files-virtual-list",
                            entry_count,
                            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                                range
                                    .map(|idx| {
                                        let entry = &entries_arc[idx];
                                        this.render_remote_file_row(
                                            idx,
                                            entry,
                                            &dev_id_for_rows,
                                            selected_cat.is_some(),
                                            outer_px,
                                            palette,
                                            cx,
                                        )
                                        .into_any_element()
                                    })
                                    .collect()
                            }),
                        )
                        .into_any_element()
                    }),
            )
            // 机型切换浮层菜单
            .when(self.remote_file_device_menu_open, |root| {
                let weak = cx.weak_entity();
                root.child(deferred(
                    ui_popover_backdrop("rf-device-scope-backdrop", move |_, cx| {
                        let _ = weak.update(cx, |this, cx| this.close_popovers(cx));
                    })
                    .child(
                        ui_popover_surface("rf-device-scope-popover", palette)
                            .absolute()
                            .top(px(46.0))
                            .left(outer_px)
                            .w(px(230.0))
                            .p_2p5()
                            .rounded(px(14.0))
                                .gap_1()
                                .children(pill_devices.into_iter().enumerate().map(
                                    |(idx, (did, dname))| {
                                        let is_sel = did == selected_dev_id;
                                        render_popover_menu_row(
                                            ("rf-dev-pop-item", idx),
                                            &dname,
                                            is_sel,
                                            palette,
                                            cx.listener(move |this, _, _, cx| {
                                                this.remote_file_device_menu_open = false;
                                                this.select_remote_file_device(did.clone(), cx);
                                            }),
                                        )
                                    },
                                )),
                        ),
                ))
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_remote_file_row(
        &self,
        idx: usize,
        entry: &crate::gpui_app::backend::RemoteFileEntry,
        selected_dev_id: &str,
        show_parent_path: bool,
        outer_px: gpui::Pixels,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dir = entry.is_dir;
        let entry_path_open = entry.path.clone();
        let entry_path_del = entry.path.clone();
        let entry_path_dl = entry.path.clone();
        let entry_name = entry.name.clone();
        let dev_id_open = selected_dev_id.to_owned();
        let dev_id_dl = selected_dev_id.to_owned();
        let dev_id_del = selected_dev_id.to_owned();
        let confirm_key = format!("rf_del:{entry_path_del}");
        let confirming = self.confirm.as_deref() == Some(confirm_key.as_str());

        let writeback_info = entry
            .mirror_resource_url
            .clone()
            .zip(entry.local_cache_path.clone());
        let icon_path: gpui::SharedString = if is_dir {
            file_type_icon("folder.png")
        } else {
            resolve_file_name_icon_opt(&entry.name).unwrap_or_else(|| match entry.category {
                RemoteFileCategory::Image => file_type_icon("image.png"),
                RemoteFileCategory::Video => file_type_icon("video.png"),
                RemoteFileCategory::Audio => file_type_icon("audio.png"),
                RemoteFileCategory::Document => file_type_icon("word.png"),
                RemoteFileCategory::Archive => file_type_icon("archive.png"),
                RemoteFileCategory::All => file_type_icon("default.png"),
            })
        };
        let meta_text = if is_dir {
            "文件夹".to_string()
        } else if show_parent_path {
            format!("{} · {}", format_bytes(entry.size), entry.parent_path)
        } else {
            format_bytes(entry.size)
        };

        div().w_full().h(px(46.0)).px(outer_px).child(
            div()
                .id(("rf-entry-row", idx))
                .w_full()
                .h(px(44.0))
                .px_3()
                .rounded(px(9.0))
                .hover(move |s| s.bg(palette.surface_hover))
                .when(is_dir, |row| {
                    row.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_remote_directory(
                                dev_id_open.clone(),
                                entry_path_open.clone(),
                                cx,
                            );
                        }))
                })
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            img(icon_path)
                                .w(px(26.0))
                                .h(px(26.0))
                                .flex_shrink_0()
                                .object_fit(gpui::ObjectFit::Contain),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.5))
                                .font_weight(if is_dir {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(palette.text_primary)
                                .truncate()
                                .child(entry_name),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .max_w(px(180.0))
                                .pr_1p5()
                                .text_size(px(12.0))
                                .text_color(palette.text_muted)
                                .truncate()
                                .child(meta_text),
                        )
                        .when_some(writeback_info, |row, (r_url, l_path)| {
                            row.child(
                                ui_button(
                                    ("rf-wb-file-btn", idx),
                                    "写回",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.writeback_remote_file(
                                            r_url.clone(),
                                            l_path.clone(),
                                            cx,
                                        );
                                    },
                                )),
                            )
                        })
                        .when(!is_dir, |row| {
                            row.child(
                                ui_icon_button(
                                    ("rf-dl-file-btn", idx),
                                    "icons/download.svg",
                                    palette.text_secondary,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.download_remote_file(
                                            dev_id_dl.clone(),
                                            entry_path_dl.clone(),
                                            cx,
                                        );
                                    },
                                )),
                            )
                        })
                        .child(if confirming {
                            ui_button(
                                ("rf-del-entry-btn", idx),
                                "确认删除",
                                ButtonVariant::DangerTint,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if this.request_confirm(confirm_key.clone(), cx) {
                                    this.delete_remote_entry(
                                        dev_id_del.clone(),
                                        entry_path_del.clone(),
                                        is_dir,
                                        cx,
                                    );
                                }
                            }))
                            .into_any_element()
                        } else {
                            ui_icon_button(
                                ("rf-del-entry-btn", idx),
                                "icons/trash.svg",
                                palette.text_muted,
                                palette,
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if this.request_confirm(confirm_key.clone(), cx) {
                                    this.delete_remote_entry(
                                        dev_id_del.clone(),
                                        entry_path_del.clone(),
                                        is_dir,
                                        cx,
                                    );
                                }
                            }))
                            .into_any_element()
                        }),
                ),
        )
    }
}
