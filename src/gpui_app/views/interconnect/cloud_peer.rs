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
                                    tr!(devices::cloud_device_linked)
                                } else {
                                    tr!(devices::cloud_device_unlinked)
                                },
                                cx,
                            );
                        }
                        this.cloud_peer.options = Some(options);
                    }
                    Err(error) => this.report_error(
                        tr!(devices::load_or_link_cloud_device),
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
                .map(|item| tr!(devices::linked_device, item.label))
        });
        let status: String = match phase {
            Some(RingPhase::Ringing) => tr!(devices::device_is_ringing).into(),
            Some(RingPhase::Stopped) => tr!(devices::device_stopped_ringing).into(),
            Some(RingPhase::Failed) => tr!(devices::command_failed).into(),
            Some(RingPhase::Unknown) => tr!(devices::execution_result_unknown).into(),
            Some(RingPhase::AwaitingConfirmation) => {
                tr!(devices::waiting_confirmation).into()
            }
            Some(_) => tr!(devices::contacting_xiaomi_cloud).into(),
            None => linked_label.unwrap_or_else(|| {
                tr!(devices::link_benefits)
                .into()
            }),
        };

        let stop_button = matches!(phase, Some(RingPhase::Unknown | RingPhase::Failed)).then(|| {
            let target = device.id.clone();
            ui_button(
                "cloud-ring-stop",
                tr!(devices::try_stopping_ring),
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
                            tr!(devices::stopping_ring),
                            cx,
                        ),
                        Err(error) => view.report_error(tr!(devices::stop_ringing), error, cx),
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
                            .child(tr!(devices::xiaomi_cloud_find_device)),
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
                            tr!(devices::manage_link),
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

        let subtitle = tr!(devices::link_description, device.display_name());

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
                    .child(tr!(devices::xiaomi_cloud_find_device)),
            )
            .child(
                ui_icon_button(
                    "dev-cloud-peer-close",
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .with_hint(tr!(devices::close_cloud_device_link), palette)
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
                .child(tr!(devices::loading_xiaomi_cloud_devices))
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
                    .child(tr!(devices::no_devices_hint))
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
                        (true, true) => tr!(devices::confirm_unlink),
                        (true, false) => tr!(devices::unlink),
                        (false, true) => tr!(devices::confirm_link),
                        (false, false) => tr!(devices::link),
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
                        (true, true) => Some(tr!(devices::currently_linked)),
                        (true, false) => Some(tr!(devices::currently_linked_ring_unsupported)),
                        (false, false) => Some(tr!(devices::ring_unsupported)),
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
                                    .child(tr!(devices::link_missing)),
                            )
                            .child(
                                ui_button(
                                    "forget-cloud-target",
                                    tr!(devices::remove_expired_link),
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
                .child(tr!(devices::device_list_failed))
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
                        tr!(devices::refreshing)
                    } else {
                        tr!(devices::refresh_list)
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
                    tr!(devices::done),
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
                    tr!(devices::xiaomi_cloud_find_device),
                    dialog,
                )),
        )
    }
}
