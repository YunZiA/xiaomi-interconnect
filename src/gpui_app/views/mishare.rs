//! 小米互传页。设备固定在底层，传输队列与历史在上层滚动，收发筛选只作用于历史。

use crate::application_api::{events::Domain, AppError, DeviceInfo, MiShareSendMode, WifiDirectMode};
use crate::gpui_app::components::{
    ui_button, ButtonSize, ButtonVariant, MeasuredList, FONT_BODY_COMPACT,
    FONT_CAPTION, RADIUS_CARD,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, svg, Context, Render, Window};
use std::path::PathBuf;

const PENDING_SEND_BANNER_HEIGHT_PX: f32 = 62.0;
const FIREWALL_BANNER_HEIGHT_PX: f32 = 62.0;

mod actions;
mod device_card;
mod drag;
mod history;
mod motion;
mod reveal;
mod row;
mod send_mode;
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
    /// 仅对下一批点选或拖入的文件生效，不随设备选择或页面导航保留。
    send_mode: MiShareSendMode,
    /// 离页或身份撤销时取消对系统文件选择器结果的等待。
    direct_prompt: Option<gpui::Task<()>>,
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
                this.take_send_mode();
                this.set_busy_message(None, cx);
                this.filter = HistoryFilter::All;
                this.list.top();
                this.confirm.clear();
            }
            let snapshot = runtime.read(cx).snapshot();
            if let MiShareSendMode::P2pOnly { device_mode, .. } = this.send_mode {
                if !snapshot.cross_device_flow_enabled || device_mode != snapshot.device_profile.mode
                    || !send_mode::offers_direct(snapshot.device_profile)
                    || snapshot.device_profile.wifi_direct_mode == WifiDirectMode::LanOnly
                {
                    this.take_send_mode();
                }
            }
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
            send_mode: MiShareSendMode::Auto,
            direct_prompt: None,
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

    #[cfg(test)]
    pub(crate) fn pending_send_files_for_test(&self) -> &[PathBuf] {
        &self.pending_send_files
    }

    fn render_firewall_hint_banner(
        &self,
        layout: PageLayout,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .px(layout.inset)
            .pb_2p5()
            .child(
                div()
                    .debug_selector(|| "mishare-firewall-hint-banner".into())
                    .w_full()
                    .h(px(52.0))
                    .px_3()
                    .rounded(px(RADIUS_CARD))
                    .bg(palette.warning_bg)
                    .border_1()
                    .border_color(palette.warning.opacity(0.35))
                    .flex()
                    .items_center()
                    .gap_2p5()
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
                                    .text_color(palette.warning)
                                    .child(tr(
                                        "检测到 Windows 防火墙未放行本程序入站端口",
                                        "Windows Firewall is blocking inbound ports for this app",
                                    )),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(palette.text_secondary)
                                    .child(tr(
                                        "Wi-Fi Direct 默认属公用网络，放行入站规则可避免互传超时失败",
                                        "Wi-Fi Direct uses the Public profile; allowing inbound rules prevents MiShare timeouts",
                                    )),
                            ),
                    )
                    .child(
                        ui_button(
                            "mishare-configure-firewall-btn",
                            tr("一键放行防火墙", "Allow in Firewall"),
                            ButtonVariant::Primary,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "mishare-configure-firewall".into())
                        .flex_shrink_0()
                        .rounded_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.configure_firewall(cx);
                        })),
                    ),
            )
    }

    fn configure_firewall(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.show_toast(
            tr(
                "正在请求管理员权限配置 Windows 防火墙…",
                "Requesting administrator privileges to configure Windows Firewall…",
            ),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = client.system().configure_firewall().await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(firewall) => {
                    let still_needs = firewall.needs_remediation();
                    let summary = firewall.summary.clone();
                    this.update_snapshot(Domain::Device, cx, |snapshot| {
                        snapshot.firewall = firewall;
                    });
                    this.refresh_now(Domain::Device, cx);
                    if still_needs {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("防火墙规则已提交：{summary}"),
                                Locale::EnUs => format!("Firewall rule submitted: {summary}"),
                            },
                            cx,
                        );
                    } else {
                        this.show_toast(
                            tr(
                                "已放行 Windows 防火墙入站规则",
                                "Windows Firewall inbound rules allowed",
                            ),
                            cx,
                        );
                    }
                    cx.notify();
                }
                Err(AppError::Cancelled) => {
                    this.show_toast(
                        tr(
                            "已取消管理员授权，未修改 Windows 防火墙规则",
                            "Administrator prompt cancelled; Windows Firewall rules unchanged",
                        ),
                        cx,
                    );
                }
                Err(err) => {
                    this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("配置 Windows 防火墙失败：{err}"),
                            Locale::EnUs => format!("Failed to configure Windows Firewall: {err}"),
                        },
                        cx,
                    );
                }
            });
        })
        .detach();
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
        self.take_send_mode();
        self.close_popovers(cx);
        self.clear_confirmation(cx);
    }

    fn handle_escape(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.send_mode != MiShareSendMode::Auto || !self.pending_send_files.is_empty() {
            self.clear_pending_send_files(cx);
            return true;
        }
        false
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_now(Domain::Transfer, cx);
        self.show_toast(tr("正在刷新状态", "Refreshing…"), cx);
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
        let has_failed_transfer = snapshot.transfers.iter().any(|row| row.failed);
        let show_firewall_banner = has_failed_transfer && snapshot.firewall.needs_remediation();
        let extra_header_px = if self.pending_send_files.is_empty() && self.send_mode == MiShareSendMode::Auto {
            0.0
        } else {
            PENDING_SEND_BANNER_HEIGHT_PX
        } + if show_firewall_banner {
            FIREWALL_BANNER_HEIGHT_PX
        } else {
            0.0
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
                PageLayout::actions().ml_auto()
                    .when(send_mode::offers_direct(snapshot.device_profile), |actions| {
                        actions.child(self.direct_button(palette, cx))
                    })
                    .child(
                    ui_button(
                        "mishare-open-dl-dir-btn",
                        tr("接收目录", "Received Folder"),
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
                    .debug_selector(|| "mishare-open-dl-dir".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_path(&directory, tr("接收目录", "received folder"), cx);
                    })),
                ),
            );

        let body = self.transfer_layers(snapshot, grid, layout, palette, window, cx);
        let pending_banner = self.render_pending_send_banner(layout, palette, cx);
        let firewall_banner =
            show_firewall_banner.then(|| self.render_firewall_hint_banner(layout, palette, cx));
        layout
            .page(SidebarNavItem::MiShare, palette, tools)
            .bg(palette.list_canvas)
            .children(pending_banner)
            .children(firewall_banner)
            .child(self.drop_area(body, cx))
    }
}
