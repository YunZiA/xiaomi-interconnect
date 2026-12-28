//! 仅在用户操作设备详情时获取可关联的同账号云设备。候选名称只用于展示，提交时携带范围和目标摘要。

use super::*;
use crate::application_api::{CloudPeerOptions, DeviceInfo, RingPhase};
use crate::gpui_app::store::Confirmable;
use crate::i18n::{current_locale, tr, Locale};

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
    fn refresh_cloud_peer(
        &mut self, change: Option<(String, Option<String>)>, cx: &mut Context<Self>,
    ) {
        let Some(target) = self.detail.clone() else { return };
        if self.cloud_peer.loading { return; }
        self.cloud_peer.loading = true;
        let epoch = self.cloud_peer.epoch;
        let client = self.client.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let changed = change.is_some();
            let result = client.device().cloud_peer_options(target.clone(), change).await;
            let _ = this.update(cx, |this, cx| {
                if this.cloud_peer.epoch != epoch || this.detail.as_ref() != Some(&target) { return; }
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
        }).detach();
    }

    pub(super) fn cloud_peer_card(
        &self, device: &DeviceInfo, palette: ThemePalette, cx: &Context<Self>,
    ) -> gpui::Div {
        let loading = self.cloud_peer.loading;
        let options = self.cloud_peer.options.as_ref();
        let snapshot = self.snapshot(cx);
        let phase = snapshot.ringfind_operations.iter()
            .find(|op| op.target.eq_ignore_ascii_case(&device.id)).map(|op| op.phase);
        let status = match phase {
            Some(RingPhase::Ringing) => tr("设备正在响铃", "Device is ringing"),
            Some(RingPhase::Stopped) => tr("设备已停止响铃", "Device stopped ringing"),
            Some(RingPhase::Failed) => tr("命令未执行", "Command failed"),
            Some(RingPhase::Unknown) => tr("执行结果未知", "Execution result unknown"),
            Some(RingPhase::AwaitingConfirmation) => {
                tr("已提交，等待设备确认", "Submitted; awaiting device confirmation")
            }
            Some(_) => tr("正在请求云服务", "Contacting Xiaomi Cloud"),
            None => tr(
                "关联后可查看上报电量和使用云端响铃",
                "Link to view reported battery level and use cloud ring",
            ),
        };
        let title = if loading {
            tr("读取中…", "Loading…")
        } else if options.is_some() {
            tr("刷新状态", "Refresh")
        } else {
            tr("管理关联", "Manage Link")
        };
        let mut card = div().w_full().mb_3().px_4().py_3().rounded_lg().bg(palette.elevated_bg)
            .flex().flex_col().gap_2().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
            .child(div().flex().items_center().justify_between().gap_2()
                .child(div().flex().flex_col().gap_1()
                    .child(div().text_color(palette.text_primary).child(tr("小米云查找设备", "Xiaomi Cloud Find Device")))
                    .child(status))
                .child(ui_button("device-cloud-peers", title, ButtonVariant::Subtle, ButtonSize::Sm, palette)
                    .debug_selector(|| "device-cloud-peers".into())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_cloud_peer(None, cx)))));
        if matches!(phase, Some(RingPhase::Unknown | RingPhase::Failed)) {
            let target = device.id.clone();
            card = card.child(ui_button("cloud-ring-stop", tr("尝试停止响铃", "Try Stopping Ring"),
                ButtonVariant::Subtle, ButtonSize::Sm, palette)
                .debug_selector(|| "cloud-ring-stop".into())
                .on_click(cx.listener(move |view, _, _, cx| {
                    let client = view.client.clone();
                    let target = target.clone();
                    cx.spawn(async move |this, cx| {
                        let result = client.ring().stop(target).await;
                        let _ = this.update(cx, |view, cx| match result {
                            Ok(()) => view.show_toast(
                                tr("已请求停止响铃，等待设备确认", "Requested to stop ringing; awaiting confirmation"),
                                cx,
                            ),
                            Err(error) => view.report_error(tr("停止响铃", "Stop ringing"), error, cx),
                        });
                    }).detach();
                })));
        }
        if let Some(options) = options {
            let matched = options.devices.iter().any(|device| Some(&device.key) == options.selected.as_ref());
            if options.devices.is_empty() && options.selected.is_none() {
                card = card.child(tr(
                    "暂无可选设备，请确认手机已开启查找设备后刷新",
                    "No devices available. Enable Find Device on your phone and refresh.",
                ));
            }
            let rows = options.devices.iter().enumerate().map(|(index, item)| {
                let selected = Some(&item.key) == options.selected.as_ref();
                let key = format!("cloud-binding-{}-{}", options.scope, item.key);
                let confirm = self.confirm.as_deref() == Some(key.as_str());
                let label = match (selected, confirm) {
                    (true, true) => tr("确认解除", "Confirm Unlink"),
                    (true, false) => tr("解除关联", "Unlink"),
                    (false, true) => tr("确认关联", "Confirm Link"),
                    (false, false) => tr("关联", "Link"),
                };
                let change = (options.scope.clone(), (!selected).then(|| item.key.clone()));
                let description = if item.can_ring {
                    item.label.clone()
                } else {
                    match current_locale() {
                        Locale::ZhCn => format!("{} · 不支持响铃", item.label),
                        Locale::EnUs => format!("{} · Ring unsupported", item.label),
                    }
                };
                div().w_full().flex().items_center().justify_between().gap_2()
                    .child(div().flex_1().truncate().text_color(if selected { palette.accent } else { palette.text_primary })
                        .child(description))
                    .child(ui_button(("cloud-binding", index), label, ButtonVariant::AccentTint, ButtonSize::Sm, palette)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !loading && this.request_confirm(key.clone(), cx) {
                                this.refresh_cloud_peer(Some(change.clone()), cx);
                            }
                        })))
            });
            card = card.children(rows);
            if !matched && options.selected.is_some() {
                let scope = options.scope.clone();
                card = card.child(ui_button("forget-cloud-target", tr("解除已失效的关联", "Remove Expired Link"),
                    ButtonVariant::Subtle, ButtonSize::Sm, palette)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_cloud_peer(Some((scope.clone(), None)), cx);
                    })));
            }
        }
        card
    }
}
