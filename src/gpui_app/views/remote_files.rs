//! 远程手机文件管理视图（紧凑顶栏、分段分类筛选、虚拟化目录列表与拖拽上传）。

use std::sync::Arc;

use gpui::{
    BoxShadow, Context, ExternalPaths, Focusable, InteractiveElement, IntoElement, MouseButton,
    ParentElement, StatefulInteractiveElement, Styled, deferred, div, img, point, prelude::*, px,
    rgba, svg, transparent_black,
};

use crate::gpui_app::assets::{file_type_icon, has_file_type_icon};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, WindowDragExt, ui_button, ui_empty_state_card, ui_grouped_card,
    ui_icon_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, virtual_scroll_list};
use crate::services::remote_file::RemoteFileCategory;

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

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

impl InterconnectWorkspace {
    pub(crate) fn render_remote_files_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut pill_devices: Vec<(String, String)> = Vec::new();
        for d in &self.snapshot.devices {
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
                self.snapshot
                    .devices
                    .iter()
                    .find(|d| !d.ip_addresses.is_empty())
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.remote_file_states.first().map(|s| s.device_id.clone()))
            .or_else(|| self.snapshot.devices.first().map(|d| d.id.clone()))
            .unwrap_or_default();
        let active_state = self
            .remote_file_states
            .iter()
            .find(|s| s.device_id == selected_dev_id)
            .or_else(|| self.remote_file_states.first())
            .cloned();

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
                format!(
                    "{} / {}",
                    format_bytes(used),
                    format_bytes(info.total_size)
                )
            });

        let cur_path = self.remote_file_current_path.clone();
        let is_root = cur_path == "/sdcard" || cur_path == "/";
        let selected_cat = self.remote_file_category;
        let breadcrumbs = build_remote_breadcrumbs(&cur_path);
        let compact = self.window_width < 880.0;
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
            // 1. 顶部栏（机型切换触发器 + 存储概览 + 精炼图标工具组）
            .child(
                div()
                    .w_full()
                    .h(px(46.0))
                    .pl(outer_px)
                    .pr(px(136.0))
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
                                            .max_w(px(180.0))
                                            .truncate()
                                            .text_size(px(15.5))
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
                                        .text_size(px(12.0))
                                        .text_color(palette.text_muted)
                                        .child(summary),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(!is_authorized, |row| {
                                row.child(
                                    ui_button(
                                        "rf-connect-auth-btn",
                                        "连接",
                                        ButtonVariant::AccentTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.refresh_remote_files(
                                        Some(dev_id_for_refresh.clone()),
                                        cx,
                                    );
                                })),
                            ),
                    ),
            )
            // 2. 分段分类筛选 + 搜索框 + 按需显示的子目录面包屑
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(outer_px)
                    .pt_0p5()
                    .pb_2p5()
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
                            .child(
                                div()
                                    .h(px(32.0))
                                    .p(px(3.0))
                                    .rounded(px(8.0))
                                    .bg(palette.input_bg)
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_0p5()
                                    .children(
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
                                        .map(|(idx, (cat_opt, label))| {
                                            let active = selected_cat == cat_opt;
                                            div()
                                                .id(("rf-tab-cat", idx))
                                                .h_full()
                                                .px_2p5()
                                                .rounded(px(6.0))
                                                .bg(if active {
                                                    if palette.is_dark {
                                                        palette.surface_hover
                                                    } else {
                                                        gpui::white()
                                                    }
                                                } else {
                                                    transparent_black()
                                                })
                                                .cursor_pointer()
                                                .hover(move |s| {
                                                    if active {
                                                        s
                                                    } else {
                                                        s.bg(palette.surface_hover)
                                                    }
                                                })
                                                .flex()
                                                .items_center()
                                                .text_size(px(12.0))
                                                .font_weight(if active {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if active {
                                                    palette.text_primary
                                                } else {
                                                    palette.text_secondary
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_remote_file_category(cat_opt, cx);
                                                }))
                                                .child(label)
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.0))
                                    .max_w(px(260.0))
                                    .h(px(32.0))
                                    .px_3()
                                    .rounded(px(8.0))
                                    .bg(palette.input_bg)
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        svg()
                                            .path("icons/search.svg")
                                            .size(px(14.0))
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
                            ),
                    )
                    // 仅在深入子目录时展示紧凑路径面包屑（根目录不堆叠冗余导航栏）
                    .when(selected_cat.is_none() && !is_root, |col| {
                        let crumb_len = breadcrumbs.len();
                        col.child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .flex_wrap()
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
                                            .when(!is_last, |row| {
                                                row.child(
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
            )
            // 3. 主内容区（支持外部文件拖入上传 + 高密度虚拟化文件列表）
            .child(
                div()
                    .id("rf-drop-zone")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(rgba(0x3478F614)))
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
                                ui_empty_state_card(
                                    "暂无文件",
                                    if is_authorized {
                                        "可将本机文件直接拖拽到此处上传"
                                    } else {
                                        "请点击右上角「连接」授权访问手机存储"
                                    },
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
                root.child(deferred(
                    div()
                        .id("rf-device-scope-backdrop")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_scope_popovers(cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_scope_popovers(cx);
                            }),
                        )
                        .on_scroll(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .id("rf-device-scope-popover")
                                .occlude()
                                .absolute()
                                .top(px(50.0))
                                .left(outer_px)
                                .w(px(230.0))
                                .p_2p5()
                                .rounded(px(14.0))
                                .bg(palette.elevated_bg)
                                .border_1()
                                .border_color(palette.border)
                                .shadow(vec![BoxShadow {
                                    color: rgba(0x00000024).into(),
                                    blur_radius: px(28.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(8.0)),
                                    inset: false,
                                }])
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(pill_devices.into_iter().enumerate().map(
                                    |(idx, (did, dname))| {
                                        let is_sel = did == selected_dev_id;
                                        self.render_popover_menu_row(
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
        entry: &crate::services::remote_file::RemoteFileEntry,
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
        let confirming = self.confirm_token.as_deref() == Some(confirm_key.as_str());

        let writeback_info = entry
            .mirror_resource_url
            .clone()
            .zip(entry.local_cache_path.clone());
        let icon_path: gpui::SharedString = if is_dir {
            file_type_icon("folder.png")
        } else {
            let ext = std::path::Path::new(&entry.name)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let direct = format!("{ext}.png");
            if !ext.is_empty() && has_file_type_icon(&direct) {
                file_type_icon(&direct)
            } else {
                match entry.category {
                    RemoteFileCategory::Image => file_type_icon("image.png"),
                    RemoteFileCategory::Video => file_type_icon("video.png"),
                    RemoteFileCategory::Audio => file_type_icon("audio.png"),
                    RemoteFileCategory::Document => file_type_icon("word.png"),
                    RemoteFileCategory::Archive => file_type_icon("archive.png"),
                    RemoteFileCategory::All => file_type_icon("default.png"),
                }
            }
        };
        let meta_text = if is_dir {
            "文件夹".to_string()
        } else if show_parent_path {
            format!("{} · {}", format_bytes(entry.size), entry.parent_path)
        } else {
            format_bytes(entry.size)
        };

        div()
            .w_full()
            .h(px(46.0))
            .px(outer_px)
            .child(
                div()
                    .id(("rf-entry-row", idx))
                    .w_full()
                    .h(px(44.0))
                    .px_3()
                    .rounded(px(9.0))
                    .hover(move |s| s.bg(palette.surface_hover))
                    .when(is_dir, |row| {
                        row.cursor_pointer().on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.open_remote_directory(
                                    dev_id_open.clone(),
                                    entry_path_open.clone(),
                                    cx,
                                );
                            },
                        ))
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
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.writeback_remote_file(
                                            r_url.clone(),
                                            l_path.clone(),
                                            cx,
                                        );
                                    })),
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
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.download_remote_file(
                                            dev_id_dl.clone(),
                                            entry_path_dl.clone(),
                                            cx,
                                        );
                                    })),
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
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
