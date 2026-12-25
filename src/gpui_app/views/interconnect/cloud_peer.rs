//! 仅在用户操作设备详情时获取可关联的同账号云设备。候选名称只用于展示，提交时携带范围和目标摘要。

use super::*;
use crate::application_api::{CloudPeerOptions, DeviceInfo, RingPhase};
use crate::gpui_app::store::Confirmable;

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
                            this.show_toast(if options.selected.is_some() { "已关联云设备" } else { "已解除关联" }, cx);
                        }
                        this.cloud_peer.options = Some(options);
                    }
                    Err(error) => this.report_error("读取或关联云设备", error, cx),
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
            Some(RingPhase::Ringing) => "设备正在响铃",
            Some(RingPhase::Stopped) => "设备已停止响铃",
            Some(RingPhase::Failed) => "命令未执行",
            Some(RingPhase::Unknown) => "执行结果未知",
            Some(RingPhase::AwaitingConfirmation) => "已提交，等待设备确认",
            Some(_) => "正在请求云服务",
            None => "关联后可查看上报电量和使用云端响铃",
        };
        let title = if loading { "读取中…" } else if options.is_some() { "刷新状态" } else { "管理关联" };
        let mut card = div().w_full().mb_3().px_4().py_3().rounded_lg().bg(palette.elevated_bg)
            .flex().flex_col().gap_2().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
            .child(div().flex().items_center().justify_between().gap_2()
                .child(div().flex().flex_col().gap_1()
                    .child(div().text_color(palette.text_primary).child("小米云查找设备"))
                    .child(status))
                .child(ui_button("device-cloud-peers", title, ButtonVariant::Subtle, ButtonSize::Sm, palette)
                    .debug_selector(|| "device-cloud-peers".into())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_cloud_peer(None, cx)))));
        if matches!(phase, Some(RingPhase::Unknown | RingPhase::Failed)) {
            let target = device.id.clone();
            card = card.child(ui_button("cloud-ring-stop", "尝试停止响铃",
                ButtonVariant::Subtle, ButtonSize::Sm, palette)
                .debug_selector(|| "cloud-ring-stop".into())
                .on_click(cx.listener(move |view, _, _, cx| {
                    let client = view.client.clone();
                    let target = target.clone();
                    cx.spawn(async move |this, cx| {
                        let result = client.ring().stop(target).await;
                        let _ = this.update(cx, |view, cx| match result {
                            Ok(()) => view.show_toast("已请求停止响铃，等待设备确认", cx),
                            Err(error) => view.report_error("停止响铃", error, cx),
                        });
                    }).detach();
                })));
        }
        if let Some(options) = options {
            let matched = options.devices.iter().any(|device| Some(&device.key) == options.selected.as_ref());
            if options.devices.is_empty() && options.selected.is_none() {
                card = card.child("暂无可选设备，请确认手机已开启查找设备后刷新");
            }
            let rows = options.devices.iter().enumerate().map(|(index, item)| {
                let selected = Some(&item.key) == options.selected.as_ref();
                let key = format!("cloud-binding-{}-{}", options.scope, item.key);
                let confirm = self.confirm.as_deref() == Some(key.as_str());
                let label = match (selected, confirm) {
                    (true, true) => "确认解除",
                    (true, false) => "解除关联",
                    (false, true) => "确认关联",
                    (false, false) => "关联",
                };
                let change = (options.scope.clone(), (!selected).then(|| item.key.clone()));
                let description = if item.can_ring { item.label.clone() } else { format!("{} · 不支持响铃", item.label) };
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
                card = card.child(ui_button("forget-cloud-target", "解除已失效的关联",
                    ButtonVariant::Subtle, ButtonSize::Sm, palette)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_cloud_peer(Some((scope.clone(), None)), cx);
                    })));
            }
        }
        card
    }
}
