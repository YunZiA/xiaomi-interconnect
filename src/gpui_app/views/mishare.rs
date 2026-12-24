//! 小米互传页。设备固定在底层，传输队列与历史在上层滚动，收发筛选只作用于历史。

use crate::application_api::{events::Domain, DeviceInfo};
use crate::gpui_app::assets::resolve_file_name_icon;
use crate::gpui_app::components::{
    ui_button, ui_file_icon_box, ButtonSize, ButtonVariant, MeasuredList, FONT_BODY_COMPACT,
    FONT_CAPTION, RADIUS_CARD,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use gpui::{div, prelude::*, px, svg, Context, Render, Window};
use std::path::PathBuf;

const PENDING_SEND_BANNER_HEIGHT_PX: f32 = 62.0;

mod actions;
mod device_card;
mod drag;
mod history;
mod motion;
mod reveal;
mod row;
mod sheet;
mod strip;
mod targets;

use history::HistoryFilter;

pub(crate) struct MiShareView {
    services: ViewServices,
    confirm: ConfirmGuard,
    last_account_generation: u64,
    reveal: reveal::DeviceReveal,
    file_drag: Option<drag::FileDrag>,
    selected_mishare_device_id: Option<String>,
    /// 只在提交请求期间标记目标。服务接单后的进度由各任务独立展示。
    mishare_sending_target: Option<String>,
    /// 来自访达右键等外部入口的待发送文件；用户点击目标设备卡片时立即发出并清空。
    pending_send_files: Vec<PathBuf>,
    filter: HistoryFilter,
    list: MeasuredList,
}
impl_page_services!(MiShareView);

fn default_mishare_device_id(devices: &[DeviceInfo]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.supports_file_transfer() && d.connected())
        .or_else(|| devices.iter().find(|d| d.supports_file_transfer()))
        .map(|d| d.id.clone())
}

impl MiShareView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let last_account_generation = services.runtime.read(cx).account_generation();
        let selected_mishare_device_id = default_mishare_device_id(&services.snapshot(cx).devices);
        cx.subscribe(&services.runtime, |this, runtime, domain, cx| {
            if !matches!(
                domain,
                Domain::Account | Domain::Transfer | Domain::Device | Domain::Settings
            ) {
                return;
            }
            let generation = runtime.read(cx).account_generation();
            if generation != this.last_account_generation {
                this.last_account_generation = generation;
                this.reveal = Default::default();
                this.file_drag = None;
                this.selected_mishare_device_id = None;
                this.mishare_sending_target = None;
                this.pending_send_files.clear();
                this.set_busy_message(None, cx);
                this.filter = HistoryFilter::All;
                this.list.top();
                this.confirm.clear();
            }
            let snapshot = runtime.read(cx).snapshot();
            if *domain == Domain::Transfer
                && !snapshot
                    .transfers
                    .iter()
                    .any(|row| row.is_complete || row.failed)
            {
                this.filter = HistoryFilter::All;
                this.confirm.clear();
            }
            let devices = &snapshot.devices;
            let current_valid = this
                .selected_mishare_device_id
                .as_deref()
                .is_some_and(|id| {
                    devices
                        .iter()
                        .any(|d| d.id == id && d.supports_file_transfer())
                });
            if !current_valid {
                this.selected_mishare_device_id = default_mishare_device_id(devices);
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            last_account_generation,
            reveal: Default::default(),
            file_drag: None,
            selected_mishare_device_id,
            mishare_sending_target: None,
            pending_send_files: Vec::new(),
            filter: HistoryFilter::All,
            list: MeasuredList::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn selected_device_for_test(&self) -> Option<&str> {
        self.selected_mishare_device_id.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn pending_send_count_for_test(&self) -> usize {
        self.pending_send_files.len()
    }

    fn render_pending_send_banner(
        &self,
        layout: PageLayout,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let first = self.pending_send_files.first()?;
        let count = self.pending_send_files.len();
        let first_name = first
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| first.to_string_lossy().into_owned());
        let title = if count == 1 {
            format!("待发送：{first_name}")
        } else {
            format!("待发送 {count} 个文件：{first_name} 等")
        };

        Some(
            div()
                .w_full()
                .px(layout.inset)
                .pb_2p5()
                .child(
                    div()
                        .debug_selector(|| "mishare-pending-send-banner".into())
                        .w_full()
                        .h(px(52.0))
                        .px_3()
                        .rounded(px(RADIUS_CARD))
                        .bg(palette.accent_bg)
                        .border_1()
                        .border_color(palette.accent.opacity(0.28))
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(ui_file_icon_box(resolve_file_name_icon(&first_name)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(FONT_BODY_COMPACT))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(palette.text_primary)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(FONT_CAPTION))
                                        .text_color(palette.accent)
                                        .child("点击下方设备卡片立即发送"),
                                ),
                        )
                        .child(
                            ui_button(
                                "mishare-pending-send-cancel",
                                "取消",
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .debug_selector(|| "mishare-pending-send-cancel".into())
                            .rounded_full()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_pending_send_files(cx);
                            })),
                        ),
                ),
        )
    }
}

impl WorkspacePage for MiShareView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        self.list.top();
        cx.notify();
    }

    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.file_drag = None;
        self.reveal = Default::default();
        self.pending_send_files.clear();
        self.close_popovers(cx);
        self.clear_confirmation(cx);
    }

    fn handle_escape(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.pending_send_files.is_empty() {
            self.pending_send_files.clear();
            cx.notify();
            return true;
        }
        false
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_now(Domain::Transfer, cx);
        self.show_toast("正在刷新状态", cx);
    }
}

impl Render for MiShareView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let layout = PageLayout::for_records(f32::from(window.bounds().size.width));
        let snapshot = self.snapshot(cx);
        if !cx.has_active_drag() {
            self.file_drag = None;
        }
        let extra_header_px = if self.pending_send_files.is_empty() {
            0.0
        } else {
            PENDING_SEND_BANNER_HEIGHT_PX
        };
        let grid = self.reveal.resolve(
            &snapshot.devices,
            layout.content_width,
            self.file_drag.is_some(),
            extra_header_px,
            window,
            cx,
        );
        let sheet_covering = self.file_drag.is_none() && self.is_sheet_covering(grid.height);
        let directory = PathBuf::from(&snapshot.mishare_save_dir);
        let tools = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .children(grid.controls(sheet_covering, palette, cx))
            .child(
                PageLayout::actions().ml_auto().child(
                    ui_button(
                        "mishare-open-dl-dir-btn",
                        "接收目录",
                        ButtonVariant::Subtle,
                        ButtonSize::Md,
                        palette,
                    )
                    .rounded_full()
                    .flex_row_reverse()
                    .gap_1p5()
                    .child(
                        svg()
                            .path("icons/nav_files.svg")
                            .size(px(16.0))
                            .text_color(palette.text_secondary),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_path(&directory, "接收目录", cx);
                    })),
                ),
            );

        let body = self.transfer_layers(snapshot, grid, layout, palette, window, cx);
        let pending_banner = self.render_pending_send_banner(layout, palette, cx);
        layout
            .page(SidebarNavItem::MiShare, palette, tools)
            .bg(palette.list_canvas)
            .children(pending_banner)
            .child(self.drop_area(body, cx))
    }
}
