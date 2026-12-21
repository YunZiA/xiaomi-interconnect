use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui::{
    App, BoxShadow, Context, CursorStyle, FocusHandle, Focusable, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div, img,
    point, prelude::*, px, rgb, rgba,
};

use super::{
    CloseMiShareWindow, file_type_icon_path, summarize_files, wrap_filename_lines,
};
use crate::gpui_app::backend::{AppSnapshot, DaemonClient, SyncDeviceView};
use crate::gpui_app::theme::{ThemeMode, ThemePalette};
use crate::gpui_app::workspace::{device_model_image_sized, sidebar_icon_path};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceSendPhase {
    Preparing,
    Sending(u32),
    Completed,
    Cancelled,
    Failed(String),
}

pub struct MiShareSendWindow {
    focus_handle: FocusHandle,
    client: DaemonClient,
    files: Vec<PathBuf>,
    primary_file_name: String,
    total_size_label: String,
    snapshot: AppSnapshot,
    active_device_id: Option<String>,
    send_phase: Option<DeviceSendPhase>,
    send_started_at_ms: i64,
    send_generation: Arc<AtomicU64>,
    window_scale_factor: f32,
}

impl Focusable for MiShareSendWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MiShareSendWindow {
    pub fn new(files: Vec<PathBuf>, cx: &mut Context<Self>) -> Self {
        Self::new_with_target(files, None, cx)
    }

    pub fn new_with_target(
        files: Vec<PathBuf>,
        initial_target: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let client = DaemonClient::new();
        let initial_snapshot = client.fetch_snapshot();

        let (primary_file_name, total_size_label) = summarize_files(&files);
        let send_generation = Arc::new(AtomicU64::new(0));

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let active_transfer = initial_snapshot.transfers.iter().find(|t| {
            t.file_name == primary_file_name
                && (!t.is_complete || now_ms.saturating_sub(t.start_time_ms) < 20_000)
        });
        let matched_dev_id = initial_target
            .as_deref()
            .and_then(|target| {
                initial_snapshot
                    .devices
                    .iter()
                    .find(|d| {
                        d.id.eq_ignore_ascii_case(target)
                            || d.name.eq_ignore_ascii_case(target)
                    })
                    .map(|d| d.id.clone())
            })
            .or_else(|| {
                active_transfer
                    .and_then(|_| initial_snapshot.devices.last().map(|d| d.id.clone()))
            });
        let (init_dev_id, init_phase, init_start_ms) = match active_transfer {
            Some(t) => {
                let phase = if t.is_complete {
                    DeviceSendPhase::Completed
                } else if t.transferred_bytes > 0 {
                    DeviceSendPhase::Sending(t.pct())
                } else {
                    DeviceSendPhase::Preparing
                };
                (matched_dev_id, Some(phase), t.start_time_ms)
            }
            None => (None, None, 0),
        };

        let win = Self {
            focus_handle: cx.focus_handle(),
            client: client.clone(),
            files,
            primary_file_name,
            total_size_label,
            snapshot: initial_snapshot,
            active_device_id: init_dev_id,
            send_phase: init_phase,
            send_started_at_ms: init_start_ms,
            send_generation,
            window_scale_factor: 1.0,
        };
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let c = client.clone();
                let snap = cx
                    .background_executor()
                    .spawn(async move { c.fetch_snapshot() })
                    .await;
                let should_continue = this
                    .update(cx, |this, cx| {
                        this.snapshot = snap;
                        if let Some(DeviceSendPhase::Preparing | DeviceSendPhase::Sending(_)) =
                            &this.send_phase
                        {
                            let min_start = this.send_started_at_ms.saturating_sub(2000);
                            if let Some(t) = this
                                .snapshot
                                .transfers
                                .iter()
                                .find(|t| {
                                    t.file_name == this.primary_file_name
                                        && t.start_time_ms >= min_start
                                })
                            {
                                if t.is_complete {
                                    this.send_phase = Some(DeviceSendPhase::Completed);
                                } else if t.transferred_bytes > 0 {
                                    this.send_phase = Some(DeviceSendPhase::Sending(t.pct()));
                                }
                            }
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !should_continue {
                    break;
                }
            }
        })
        .detach();

        win
    }

    fn start_send_to_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        if matches!(
            self.send_phase,
            Some(DeviceSendPhase::Preparing | DeviceSendPhase::Sending(_))
        ) {
            return;
        }
        self.active_device_id = Some(device_id.clone());
        self.send_phase = Some(DeviceSendPhase::Preparing);
        self.send_started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let gen = self.send_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let gen_ref = Arc::clone(&self.send_generation);
        let client = self.client.clone();
        let files = self.files.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let send_res = client.send_mishare_files(&files, Some(&device_id));
                    let snap = client.fetch_snapshot();
                    (send_res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if gen_ref.load(Ordering::Acquire) != gen {
                    return;
                }
                this.snapshot = snap;
                match res {
                    Ok(sent) if sent > 0 => {
                        this.send_phase = Some(DeviceSendPhase::Completed);
                    }
                    Ok(_) => {
                        this.send_phase =
                            Some(DeviceSendPhase::Failed("未发送成功，请重试".to_string()));
                    }
                    Err(e) => {
                        this.send_phase = Some(DeviceSendPhase::Failed(e.to_string()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_active_send(&mut self, cx: &mut Context<Self>) {
        self.send_generation.fetch_add(1, Ordering::AcqRel);
        self.active_device_id = None;
        self.send_phase = None;
        cx.notify();
    }

    fn on_close_window(
        &mut self,
        _: &CloseMiShareWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.remove_window();
        cx.quit();
    }

    fn render_left_file_pane(&self, palette: ThemePalette) -> impl IntoElement {
        let left_bg = if palette.is_dark {
            rgb(0x242428)
        } else {
            rgb(0xF7F7F7)
        };
        let divider_col = if palette.is_dark {
            rgba(0xFFFFFF14)
        } else {
            rgba(0xEBEBEBff)
        };
        let title_col = if palette.is_dark {
            rgb(0xF5F5F7)
        } else {
            rgb(0x1B1D1F)
        };
        let icon_path = file_type_icon_path(&self.files);
        let title_lines = wrap_filename_lines(&self.primary_file_name);

        div()
            .id("mishare-popup-left-pane")
            .w(px(240.0))
            .flex_shrink_0()
            .h_full()
            .bg(left_bg)
            .border_r_1()
            .border_color(divider_col)
            .px_7()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.start_window_move();
            })
            .child(
                img(icon_path)
                    .w(px(72.0))
                    .h(px(88.0))
                    .flex_shrink_0()
                    .object_fit(gpui::ObjectFit::Contain),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_0p5()
                            .children(title_lines.into_iter().map(move |line| {
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_align(gpui::TextAlign::Center)
                                    .text_size(px(14.5))
                                    .line_height(px(20.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(title_col)
                                    .child(line)
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(rgb(0x8E8E93))
                            .child(self.total_size_label.clone()),
                    ),
            )
    }

    fn render_floating_status_bubble(
        &self,
        dev: &SyncDeviceView,
        phase: &DeviceSendPhase,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bubble_bg = if palette.is_dark {
            rgb(0x2A2A30)
        } else {
            rgb(0xFFFFFF)
        };
        let btn_bg = if palette.is_dark {
            rgba(0xFFFFFF16)
        } else {
            rgb(0xEFEFF1)
        };
        let btn_hover = if palette.is_dark {
            rgba(0xFFFFFF24)
        } else {
            rgb(0xE2E3E7)
        };
        let arrow_icon = sidebar_icon_path(if palette.is_dark {
            "popover_arrow_down_dark.png"
        } else {
            "popover_arrow_down.png"
        });

        let short_model = dev
            .name
            .strip_prefix("Demo的")
            .unwrap_or(&dev.name)
            .to_string();
        let min_start = self.send_started_at_ms.saturating_sub(2000);
        let live_transfer = self.snapshot.transfers.iter().find(|t| {
            t.file_name == self.primary_file_name && t.start_time_ms >= min_start
        });
        let (headline, btn_label, is_active_send) = match phase {
            DeviceSendPhase::Preparing => (
                format!("等待 {short_model} 确认接收"),
                "取消发送",
                true,
            ),
            DeviceSendPhase::Sending(pct) => (
                if *pct > 0 {
                    if let Some(t) = live_transfer.filter(|t| t.transferred_bytes > 0) {
                        format!(
                            "正在发送 {pct}% ({} / {})",
                            crate::gpui_app::backend::MiShareTransferView::format_bytes(
                                t.transferred_bytes
                            ),
                            crate::gpui_app::backend::MiShareTransferView::format_bytes(
                                t.total_bytes
                            ),
                        )
                    } else {
                        format!("正在发送 {pct}%")
                    }
                } else {
                    format!("等待 {short_model} 确认接收")
                },
                "取消发送",
                true,
            ),
            DeviceSendPhase::Completed => (
                format!("已发送至 {short_model}"),
                "再发一次",
                false,
            ),
            DeviceSendPhase::Cancelled => ("已取消发送".to_string(), "重新发送", false),
            DeviceSendPhase::Failed(_) => ("发送未完成".to_string(), "重新发送", false),
        };

        let dev_id_retry = dev.id.clone();
        let receiver_text = match phase {
            DeviceSendPhase::Preparing | DeviceSendPhase::Sending(_) => {
                if dev.has_wlan() {
                    if !dev.ssid.is_empty() {
                        format!("Wi-Fi 高速直连 ({})", dev.ssid)
                    } else {
                        "Wi-Fi 局域网高速直连".to_string()
                    }
                } else if !dev.ssid.is_empty() {
                    format!("蓝牙通道 · 手机在 Wi-Fi「{}」，同网更快", dev.ssid)
                } else {
                    "蓝牙通道 · 连接同一 Wi-Fi 可高速秒传".to_string()
                }
            }
            DeviceSendPhase::Completed => format!("共 {} · 传输已完成", self.total_size_label),
            DeviceSendPhase::Cancelled => format!("已取消向 {short_model} 投送"),
            DeviceSendPhase::Failed(_) => "请确认手机亮屏并开启小米互传后重试".to_string(),
        };
        let sub_text_col = if !dev.has_wlan() && is_active_send {
            if palette.is_dark {
                rgb(0xF5A623)
            } else {
                rgb(0xD97706)
            }
        } else {
            rgb(0x8E8E93)
        };

        div()
            .flex()
            .flex_col()
            .items_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .w(px(344.0))
                    .px_4()
                    .py_3()
                    .rounded(px(14.0))
                    .bg(bubble_bg)
                    .border_1()
                    .border_color(if palette.is_dark {
                        rgba(0xFFFFFF12)
                    } else {
                        rgba(0x00000008)
                    })
                    .shadow(vec![BoxShadow {
                        color: rgba(0x00000018).into(),
                        blur_radius: px(24.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(6.0)),
                        inset: false,
                    }])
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
                                img(file_type_icon_path(&self.files))
                                    .w(px(30.0))
                                    .h(px(37.0))
                                    .flex_shrink_0()
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(if palette.is_dark {
                                                rgb(0xF5F5F7)
                                            } else {
                                                rgb(0x1B1D1F)
                                            })
                                            .child(headline),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .text_color(sub_text_col)
                                            .child(receiver_text),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("mishare-bubble-action-btn")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_3()
                            .py_1p5()
                            .rounded(px(7.0))
                            .bg(btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(btn_hover))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if is_active_send {
                                    this.cancel_active_send(cx);
                                } else {
                                    this.start_send_to_device(dev_id_retry.clone(), cx);
                                }
                            }))
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if palette.is_dark {
                                rgb(0xF5F5F7)
                            } else {
                                rgb(0x1B1D1F)
                            })
                            .child(btn_label),
                    ),
            )
            .child(
                img(arrow_icon)
                    .w(px(16.0))
                    .h(px(8.0))
                    .object_fit(gpui::ObjectFit::Contain),
            )
    }

    fn render_device_avatar_node(
        &self,
        idx: usize,
        dev: &SyncDeviceView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = self.active_device_id.as_deref() == Some(dev.id.as_str());
        let active_phase = if is_active {
            self.send_phase.clone()
        } else {
            None
        };
        let is_sending = matches!(
            active_phase,
            Some(DeviceSendPhase::Preparing | DeviceSendPhase::Sending(_))
        );
        let is_completed = matches!(active_phase, Some(DeviceSendPhase::Completed));
        let is_failed = matches!(active_phase, Some(DeviceSendPhase::Failed(_)));

        let circle_bg = if palette.is_dark {
            rgb(0x28282E)
        } else {
            rgb(0xFFFFFF)
        };
        let short_model = dev
            .name
            .strip_prefix("Demo的")
            .unwrap_or(&dev.name)
            .to_string();

        let (sub_label, sub_color) = match &active_phase {
            Some(DeviceSendPhase::Preparing) => ("等待确认…".to_string(), rgb(0x3B6CE7)),
            Some(DeviceSendPhase::Sending(pct)) if *pct > 0 => {
                (format!("发送中 {pct}%"), rgb(0x3B6CE7))
            }
            Some(DeviceSendPhase::Sending(_)) => ("发送中".to_string(), rgb(0x3B6CE7)),
            Some(DeviceSendPhase::Completed) => ("已发送".to_string(), rgb(0x2EC27E)),
            Some(DeviceSendPhase::Cancelled) => ("已取消".to_string(), rgb(0x8E8E93)),
            Some(DeviceSendPhase::Failed(_)) => ("未完成".to_string(), rgb(0xE5484D)),
            None => {
                if dev.has_wlan() {
                    if !dev.ssid.is_empty() {
                        (format!("Wi-Fi · {}", dev.ssid), rgb(0x249E44))
                    } else {
                        ("Wi-Fi 直连".to_string(), rgb(0x249E44))
                    }
                } else if !dev.ssid.is_empty() {
                    (format!("蓝牙 · 在 {}", dev.ssid), rgb(0x8E8E93))
                } else {
                    ("蓝牙通道".to_string(), rgb(0x8E8E93))
                }
            }
        };
        let dev_id = dev.id.clone();
        let scale_factor = self.window_scale_factor;

        div()
            .id(("mishare-popup-dev", idx))
            .relative()
            .w(px(136.0))
            .flex()
            .flex_col()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(!is_sending, |el| {
                el.on_click(cx.listener(move |this, _, _, cx| {
                    this.start_send_to_device(dev_id.clone(), cx);
                }))
            })
            .when_some(active_phase, |el, phase| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(138.0))
                        .left(px(-104.0))
                        .w(px(344.0))
                        .flex()
                        .justify_center()
                        .child(self.render_floating_status_bubble(dev, &phase, palette, cx)),
                )
            })
            .child(
                div()
                    .w(px(84.0))
                    .h(px(84.0))
                    .rounded_full()
                    .when(is_active, |ring| {
                        ring.bg(if palette.is_dark {
                            rgba(0x3B6CE722)
                        } else {
                            rgba(0xE8EEFCFF)
                        })
                        .border(px(3.0))
                        .border_color(if palette.is_dark {
                            rgba(0x5E8BFF88)
                        } else {
                            rgba(0xCFD9F8FF)
                        })
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(70.0))
                            .h(px(70.0))
                            .rounded_full()
                            .bg(circle_bg)
                            .shadow(vec![BoxShadow {
                                color: rgba(0x00000012).into(),
                                blur_radius: px(16.0),
                                spread_radius: px(0.0),
                                offset: point(px(0.0), px(4.0)),
                                inset: false,
                            }])
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(device_model_image_sized(dev, 28.0, 43.0, scale_factor)),
                    ),
            )
            .child(
                div()
                    .mt_2p5()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(if palette.is_dark {
                                rgb(0xF5F5F7)
                            } else {
                                rgb(0x1B1D1F)
                            })
                            .child(short_model),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(if is_sending || is_completed || is_failed {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(sub_color)
                            .child(sub_label),
                    ),
            )
    }
}

impl Render for MiShareSendWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.window_scale_factor = window.scale_factor();
        let palette = ThemePalette::resolve(ThemeMode::System, window.appearance());
        let right_bg = if palette.is_dark {
            rgb(0x1C1C1F)
        } else {
            rgb(0xFFFFFF)
        };
        let footer_border = if palette.is_dark {
            rgba(0xFFFFFF14)
        } else {
            rgba(0xEAEAEAFF)
        };
        let done_btn_bg = if palette.is_dark {
            rgba(0xFFFFFF14)
        } else {
            rgb(0xF0F1F3)
        };
        let done_btn_hover = if palette.is_dark {
            rgba(0xFFFFFF24)
        } else {
            rgb(0xE3E4E8)
        };

        let devices = self.snapshot.devices.clone();

        div()
            .id("mishare-send-window-root")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::on_close_window))
            .cursor(CursorStyle::Arrow)
            .size_full()
            .rounded(px(16.0))
            .bg(right_bg)
            .border_1()
            .border_color(palette.border)
            .overflow_hidden()
            .flex()
            .flex_row()
            .child(self.render_left_file_pane(palette))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(right_bg)
                    .flex()
                    .flex_col()
                    .justify_between()
                    .child(
                        div()
                            .id("mishare-popup-stage")
                            .flex_1()
                            .w_full()
                            .pt_16()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            })
                            .child(if devices.is_empty() {
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child("正在搜索附近的小米设备…"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(rgb(0x8E8E93))
                                            .child("请点亮手机屏幕并开启「小米互传」"),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .items_start()
                                    .justify_center()
                                    .gap_9()
                                    .children(devices.iter().enumerate().map(|(idx, dev)| {
                                        self.render_device_avatar_node(idx, dev, palette, cx)
                                    }))
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(64.0))
                            .flex_shrink_0()
                            .px_7()
                            .border_t_1()
                            .border_color(footer_border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_start()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(rgb(0x8E8E93))
                                            .child({
                                                let local_ssid = crate::continuity::discovery::lan_ip::preferred_lan_ssid()
                                                    .unwrap_or_default();
                                                if local_ssid.is_empty() {
                                                    format!("本机: {}", self.snapshot.device_name)
                                                } else {
                                                    format!(
                                                        "本机: {} (Wi-Fi: {local_ssid})",
                                                        self.snapshot.device_name
                                                    )
                                                }
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(if devices.iter().any(|d| !d.has_wlan()) {
                                                if palette.is_dark {
                                                    rgb(0xF5A623)
                                                } else {
                                                    rgb(0xD97706)
                                                }
                                            } else {
                                                rgb(0x8E8E93)
                                            })
                                            .child("提示：手机连接同一 Wi-Fi 可开启局域网高速秒传"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("mishare-popup-done-btn")
                                    .w(px(88.0))
                                    .h(px(32.0))
                                    .rounded(px(8.0))
                                    .bg(done_btn_bg)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(done_btn_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(|_, window, cx| {
                                        window.remove_window();
                                        cx.quit();
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(if palette.is_dark {
                                        rgb(0xF5F5F7)
                                    } else {
                                        rgb(0x1B1D1F)
                                    })
                                    .child("完成"),
                            ),
                    ),
            )
    }
}
