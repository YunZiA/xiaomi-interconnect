//! 仅在用户操作设备详情时获取可关联的同账号云设备。候选列表与绑定确认由独立居中弹窗承载。

use super::*;
use crate::application_api::{CloudPeerOptions, DeviceInfo, RingPhase};
use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_BODY_SM, FONT_CAPTION, RADIUS_CARD_SM, RADIUS_DIALOG,
};
use crate::gpui_app::components::{
    ui_icon_button, ui_modal_dialog, ui_popover_backdrop, ui_popover_surface, FocusScopeExt,
    IconButtonExt,
};
use crate::gpui_app::store::Confirmable;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{App, Entity, FontWeight, Stateful};

#[derive(Default)]
pub(super) struct Selection {
    epoch: u64,
    loading: bool,
    options: Option<CloudPeerOptions>,
}

impl Selection {
    pub(super) fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.options = None;
        self.loading = false;
    }
}

impl InterconnectView {
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn seed_cloud_peer_options_for_test(&mut self, options: CloudPeerOptions) {
        self.cloud_peer.loading = false;
        self.cloud_peer.options = Some(options);
    }

    fn open_cloud_peer_modal(&mut self, cx: &mut Context<Self>) {
        self.confirm.clear();
        if !self.cloud_peer.loading && self.cloud_peer.options.is_none() {
            self.refresh_cloud_peer(None, cx);
        }
        cx.emit(PageEvent::OpenCloudPeer);
    }

    fn refresh_cloud_peer(
        &mut self,
        change: Option<(String, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.detail.clone() else {
            return;
        };
        if self.cloud_peer.loading {
            return;
        }
        self.cloud_peer.loading = true;
        let epoch = self.cloud_peer.epoch;
        let client = self.client.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let changed = change.is_some();
            let result = client
                .device()
                .cloud_peer_options(target.clone(), change)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.cloud_peer.epoch != epoch || this.detail.as_ref() != Some(&target) {
                    return;
                }
                this.cloud_peer.loading = false;
                match result {
                    Ok(options) => {
                        if changed {
                            this.show_toast(
                                if options.selected.is_some() {
                                    tr("已关联云设备", "Cloud device linked")
                                } else {
                                    tr("已解除关联", "Cloud device unlinked")
                                },
                                cx,
                            );
                        }
                        this.cloud_peer.options = Some(options);
                    }
                    Err(error) => this.report_error(
                        tr("读取或关联云设备", "Load or link cloud device"),
                        error,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 设备详情内的固定单行入口；候选云设备列表与绑定确认交由独立弹窗完成。
    pub(super) fn cloud_peer_entry_row(
        &self,
        device: &DeviceInfo,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let snapshot = self.snapshot(cx);
        let phase = snapshot
            .ringfind_operations
            .iter()
            .find(|op| op.target.eq_ignore_ascii_case(&device.id))
            .map(|op| op.phase);
        let linked_label = self.cloud_peer.options.as_ref().and_then(|opts| {
            let selected = opts.selected.as_ref()?;
            opts.devices
                .iter()
                .find(|item| &item.key == selected)
                .map(|item| match current_locale() {
                    Locale::ZhCn => format!("已关联：{}", item.label),
                    Locale::EnUs => format!("Linked: {}", item.label),
                })
        });
        let status: String = match phase {
            Some(RingPhase::Ringing) => tr("设备正在响铃", "Device is ringing").into(),
            Some(RingPhase::Stopped) => tr("设备已停止响铃", "Device stopped ringing").into(),
            Some(RingPhase::Failed) => tr("命令未执行", "Command failed").into(),
            Some(RingPhase::Unknown) => tr("执行结果未知", "Execution result unknown").into(),
            Some(RingPhase::AwaitingConfirmation) => {
                tr("已提交，等待设备确认", "Submitted; awaiting device confirmation").into()
            }
            Some(_) => tr("正在请求云服务", "Contacting Xiaomi Cloud").into(),
            None => linked_label.unwrap_or_else(|| {
                tr(
                    "关联后可查看上报电量和使用云端响铃",
                    "Link to view reported battery level and use cloud ring",
                )
                .into()
            }),
        };

        let stop_button = matches!(phase, Some(RingPhase::Unknown | RingPhase::Failed)).then(|| {
            let target = device.id.clone();
            ui_button(
                "cloud-ring-stop",
                tr("尝试停止响铃", "Try Stopping Ring"),
                ButtonVariant::Subtle,
                ButtonSize::Sm,
                palette,
            )
            .debug_selector(|| "cloud-ring-stop".into())
            .on_click(cx.listener(move |view, _, _, cx| {
                let client = view.client.clone();
                let target = target.clone();
                cx.spawn(async move |this, cx| {
                    let result = client.ring().stop(target).await;
                    let _ = this.update(cx, |view, cx| match result {
                        Ok(()) => view.show_toast(
                            tr(
                                "已请求停止响铃，等待设备确认",
                                "Requested to stop ringing; awaiting confirmation",
                            ),
                            cx,
                        ),
                        Err(error) => view.report_error(tr("停止响铃", "Stop ringing"), error, cx),
                    });
                })
                .detach();
            }))
        });

        div()
            .w_full()
            .flex_shrink_0()
            .border_t_1()
            .border_color(palette.border)
            .py_2p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(FONT_BODY_COMPACT))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_primary)
                            .child(tr("小米云查找设备", "Xiaomi Cloud Find Device")),
                    )
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(status),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .children(stop_button)
                    .child(
                        ui_button(
                            "device-cloud-peers",
                            tr("管理关联", "Manage Link"),
                            ButtonVariant::Subtle,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "device-cloud-peers".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_cloud_peer_modal(cx);
                        })),
                    ),
            )
    }

    /// 挂在工作台整窗遮罩上的「小米云查找设备」关联管理弹窗。
    pub(crate) fn cloud_peer_modal<T: 'static>(
        entity: &Entity<Self>,
        palette: ThemePalette,
        cx: &mut Context<T>,
        close: impl Fn(&mut App) + Clone + 'static,
    ) -> Option<Stateful<gpui::Div>> {
        let this = entity.read(cx);
        let snapshot = this.snapshot(cx);
        let device = this.detail_device(&snapshot)?;
        let loading = this.cloud_peer.loading;
        let options = this.cloud_peer.options.as_ref();
        let confirming_key = this.confirm.as_deref().map(str::to_owned);
        let trap_focus = this.cloud_peer_focus.clone();

        let dismiss = close.clone();
        let done_close = close.clone();
        let refresh_entity = entity.clone();

        let subtitle = match current_locale() {
            Locale::ZhCn => format!(
                "为「{}」关联同账号云端设备，用于同步上报电量与云端响铃。",
                device.display_name()
            ),
            Locale::EnUs => format!(
                "Link {} to a Xiaomi Cloud device on the same account for battery reporting and cloud ring.",
                device.display_name()
            ),
        };

        let header = div()
            .w_full()
            .flex_shrink_0()
            .pl_5()
            .pr_4()
            .pt_4()
            .pb_2()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_size(px(17.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(tr("小米云查找设备", "Xiaomi Cloud Find Device")),
            )
            .child(
                ui_icon_button(
                    "dev-cloud-peer-close",
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .with_hint(tr("关闭云设备关联", "Close cloud device link"), palette)
                .debug_selector(|| "dev-cloud-peer-close".into())
                .rounded_full()
                .on_click(move |_, _, cx| close(cx)),
            );

        let body = if loading && options.is_none() {
            div()
                .mx_5()
                .py_8()
                .px_4()
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.surface_subtle)
                .flex()
                .items_center()
                .justify_center()
                .text_center()
                .text_size(px(FONT_BODY_SM))
                .text_color(palette.text_secondary)
                .child(tr("正在读取同账号云端设备…", "Loading Xiaomi Cloud devices…"))
                .into_any_element()
        } else if let Some(options) = options {
            let matched = options
                .devices
                .iter()
                .any(|item| Some(&item.key) == options.selected.as_ref());
            if options.devices.is_empty() && options.selected.is_none() {
                div()
                    .mx_5()
                    .py_8()
                    .px_4()
                    .rounded(px(RADIUS_CARD_SM))
                    .bg(palette.surface_subtle)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_center()
                    .text_size(px(FONT_BODY_SM))
                    .text_color(palette.text_muted)
                    .child(tr(
                        "暂无可选设备，请确认手机已开启查找设备后刷新。",
                        "No devices available. Enable Find Device on your phone and refresh.",
                    ))
                    .into_any_element()
            } else {
                let total = options.devices.len();
                let show_expired = !matched && options.selected.is_some();
                let mut list = div()
                    .id("dev-cloud-peer-list")
                    .debug_selector(|| "dev-cloud-peer-list".into())
                    .mx_5()
                    .max_h(px(260.0))
                    .overflow_y_scroll()
                    .px_3p5()
                    .py_1p5()
                    .rounded(px(RADIUS_CARD_SM))
                    .bg(palette.surface_subtle)
                    .flex()
                    .flex_col();

                for (index, item) in options.devices.iter().enumerate() {
                    let selected = Some(&item.key) == options.selected.as_ref();
                    let key = format!("cloud-binding-{}-{}", options.scope, item.key);
                    let confirm = confirming_key.as_deref() == Some(key.as_str());
                    let label = match (selected, confirm) {
                        (true, true) => tr("确认解除", "Confirm Unlink"),
                        (true, false) => tr("解除关联", "Unlink"),
                        (false, true) => tr("确认关联", "Confirm Link"),
                        (false, false) => tr("关联", "Link"),
                    };
                    let variant = if confirm && selected {
                        ButtonVariant::DangerTint
                    } else if confirm {
                        ButtonVariant::Primary
                    } else if selected {
                        ButtonVariant::Subtle
                    } else {
                        ButtonVariant::AccentTint
                    };
                    let change = (options.scope.clone(), (!selected).then(|| item.key.clone()));
                    let meta = match (selected, item.can_ring) {
                        (true, true) => Some(tr("当前已关联", "Currently linked")),
                        (true, false) => Some(tr(
                            "当前已关联 · 不支持响铃",
                            "Currently linked · Ring unsupported",
                        )),
                        (false, false) => Some(tr("不支持响铃", "Ring unsupported")),
                        (false, true) => None,
                    };
                    let is_last = index + 1 == total && !show_expired;
                    let click_entity = entity.clone();

                    list = list.child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .py_2()
                            .when(!is_last, |row| {
                                row.border_b_1().border_color(palette.surface_hover)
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
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(FONT_BODY_COMPACT))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if selected {
                                                palette.accent
                                            } else {
                                                palette.text_primary
                                            })
                                            .child(item.label.clone()),
                                    )
                                    .when_some(meta, |col, text| {
                                        col.child(
                                            div()
                                                .truncate()
                                                .text_size(px(FONT_CAPTION))
                                                .text_color(palette.text_secondary)
                                                .child(text),
                                        )
                                    }),
                            )
                            .child(
                                ui_button(
                                    ("cloud-binding", index),
                                    label,
                                    variant,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(move || format!("cloud-binding-{index}"))
                                .when(loading, |btn| btn.opacity(0.55))
                                .when(!loading, |btn| {
                                    btn.on_click(move |_, _, cx| {
                                        click_entity.update(cx, |this, cx| {
                                            if !this.cloud_peer.loading
                                                && this.request_confirm(key.clone(), cx)
                                            {
                                                this.refresh_cloud_peer(Some(change.clone()), cx);
                                            }
                                        });
                                    })
                                }),
                            ),
                    );
                }

                if show_expired {
                    let scope = options.scope.clone();
                    let forget_entity = entity.clone();
                    list = list.child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .py_2()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(palette.text_secondary)
                                    .child(tr(
                                        "当前关联的云端设备已不在列表中",
                                        "The previously linked cloud device is no longer listed",
                                    )),
                            )
                            .child(
                                ui_button(
                                    "forget-cloud-target",
                                    tr("解除已失效的关联", "Remove Expired Link"),
                                    ButtonVariant::DangerTint,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "forget-cloud-target".into())
                                .on_click(move |_, _, cx| {
                                    forget_entity.update(cx, |this, cx| {
                                        this.refresh_cloud_peer(Some((scope.clone(), None)), cx);
                                    });
                                }),
                            ),
                    );
                }

                list.into_any_element()
            }
        } else {
            div()
                .mx_5()
                .py_8()
                .px_4()
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.surface_subtle)
                .flex()
                .items_center()
                .justify_center()
                .text_center()
                .text_size(px(FONT_BODY_SM))
                .text_color(palette.text_muted)
                .child(tr(
                    "未能读取云端设备列表，可点击下方刷新重试。",
                    "Could not load cloud devices. Click Refresh below to retry.",
                ))
                .into_any_element()
        };

        let footer = div()
            .w_full()
            .flex_shrink_0()
            .px_5()
            .pt_3p5()
            .pb_4()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .child(
                ui_button(
                    "dev-cloud-peer-refresh",
                    if loading {
                        tr("正在刷新…", "Refreshing…")
                    } else {
                        tr("刷新列表", "Refresh List")
                    },
                    ButtonVariant::Subtle,
                    ButtonSize::Lg,
                    palette,
                )
                .debug_selector(|| "dev-cloud-peer-refresh".into())
                .when(loading, |btn| btn.opacity(0.55))
                .when(!loading, |btn| {
                    btn.on_click(move |_, _, cx| {
                        refresh_entity.update(cx, |this, cx| this.refresh_cloud_peer(None, cx));
                    })
                }),
            )
            .child(
                ui_button(
                    "dev-cloud-peer-done",
                    tr("完成", "Done"),
                    ButtonVariant::Primary,
                    ButtonSize::Lg,
                    palette,
                )
                .debug_selector(|| "dev-cloud-peer-done".into())
                .on_click(move |_, _, cx| done_close(cx)),
            );

        let dialog = ui_popover_surface("dev-cloud-peer-dialog", palette)
            .debug_selector(|| "dev-cloud-peer-dialog".into())
            .w(px(440.0))
            .max_w_full()
            .rounded(px(RADIUS_DIALOG))
            .border_1()
            .border_color(palette.border)
            .child(header)
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_5()
                    .pb_3()
                    .text_size(px(FONT_CAPTION))
                    .line_height(px(18.0))
                    .text_color(palette.text_secondary)
                    .child(subtitle),
            )
            .child(body)
            .child(footer);

        Some(
            ui_popover_backdrop("dev-cloud-peer-backdrop", move |_, cx| dismiss(cx))
                .debug_selector(|| "dev-cloud-peer-backdrop".into())
                .bg(palette.scrim_light)
                .px_4()
                .py_6()
                .flex()
                .items_center()
                .justify_center()
                .focus_trap_scope(22, &trap_focus, cx)
                .child(ui_modal_dialog(
                    "dev-cloud-peer-modal",
                    tr("小米云查找设备", "Xiaomi Cloud Find Device"),
                    dialog,
                )),
        )
    }
}
