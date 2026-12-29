//! 设备概览依次展示设备与状态、快捷操作和最近应用。活动会话和剪贴板各自占用整行。

use gpui::{div, prelude::*, px, Context, Window};

use super::InterconnectView;
use crate::application_api::{AppSnapshot, DeviceCapabilities, DeviceInfo, HotspotDeviceView};
use crate::gpui_app::components::{
    scroll_view, ClipboardRowScope, FONT_BODY_COMPACT, FONT_CAPTION, RADIUS_CONTROL,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page_layout::PageLayout;
use crate::i18n::tr;

#[path = "device_detail/info.rs"]
mod info;
#[path = "device_detail/overview.rs"]
mod overview;
#[path = "device_detail/recents.rs"]
mod recents;
#[path = "device_detail/sessions.rs"]
mod sessions;

pub(super) const CLIPBOARD_SCROLL: &str = "device-detail-clipboard-list";

struct DetailHint(String, ThemePalette);

impl Render for DetailHint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(300.0))
            .px_2()
            .py_1()
            .rounded(px(RADIUS_CONTROL))
            .bg(self.1.toast_bg)
            .text_color(gpui::white())
            .text_size(px(FONT_CAPTION))
            .child(self.0.clone())
    }
}

struct DeviceDetail<'a> {
    device: &'a DeviceInfo,
    actions: DeviceCapabilities,
    can_unlock: bool,
    palette: ThemePalette,
    mirroring: bool,
    ringing: bool,
    hotspot: Option<&'a HotspotDeviceView>,
}

impl InterconnectView {
    /// 详情和信息弹窗始终按同一设备 ID 读取快照，设备移除后不回退到其他设备。
    pub(crate) fn detail_device<'a>(&self, snapshot: &'a AppSnapshot) -> Option<&'a DeviceInfo> {
        let id = self.detail.as_deref()?;
        snapshot.devices.iter().find(|device| device.id == id)
    }

    pub(super) fn render_device_detail_subpage(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let size = window.bounds().size;
        let layout = PageLayout::new(f32::from(size.width));
        let snapshot = self.snapshot(cx);
        let Some(device) = self.detail_device(&snapshot) else {
            return div()
                .size_full()
                .px(layout.inset)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(FONT_BODY_COMPACT))
                .text_color(palette.text_secondary)
                .child(tr(
                    "暂时找不到这台设备，请返回设备互联重新发现",
                    "This device could not be found. Return to Interconnect to rediscover it.",
                ))
                .into_any_element();
        };
        let device_id = device.id.as_str();
        let actions = super::actions::action_capabilities(&snapshot, device);
        let detail = DeviceDetail {
            device,
            actions,
            can_unlock: super::actions::can_unlock_phone(&snapshot, device, actions),
            palette,
            mirroring: snapshot.is_device_mirroring(device_id, &device.ip_addresses),
            ringing: snapshot
                .ringfind_operations
                .iter()
                .any(|op| op.target.eq_ignore_ascii_case(device_id) && op.wants_ringing()),
            hotspot: snapshot.hotspot_for_device(device_id),
        };
        let windows = detail.mirror_controls(&snapshot, cx);
        let hotspot = detail.hotspot.filter(|hs| hs.should_show_card());
        let minimum = crate::gpui_app::workspace_window_sizes(true).1;
        let extra = f32::from(size.height - minimum.height).max(0.0);
        // 最小窗口能容纳五行。新增高度由概览和列表共享，按整行分配后将余量均分到概览上下。
        let row_height = f32::from(ClipboardRowScope::SingleDevice.row_height());
        let extra_rows = ((extra - (extra * 0.5).min(96.0)) / row_height).round();
        let extra_gap = (extra - extra_rows * row_height) / 2.0;
        let show_cloud_peer = snapshot.device_profile.mode
            == crate::application_api::DeviceMode::MacBook
            && device.supports_ringfind();
        let has_sessions = !windows.is_empty() || hotspot.is_some() || show_cloud_peer;
        let recent_apps = if !detail.actions.screen_mirror {
            Vec::new()
        } else {
            snapshot.recent_apps_for_device(device_id)
        };
        let apps_expanded =
            self.recent_apps_expanded && recent_apps.len() > recents::APP_PREVIEW_LIMIT;
        let apps = detail.recent_apps(recent_apps, apps_expanded, &self.recent_apps_sync, cx);
        let show_clips =
            detail.actions.clipboard_sync || !snapshot.history.is_empty();
        let body = div()
            .w_full()
            .max_w(px(880.0))
            .flex()
            .flex_col()
            .items_center()
            .child(detail.overview(
                window.scale_factor(),
                if has_sessions { 0.0 } else { extra_gap },
                apps,
                cx,
            ))
            .children(windows)
            .when(show_cloud_peer, |body| {
                body.child(self.cloud_peer_entry_row(device, palette, cx))
            })
            .when_some(hotspot, |body, hs| {
                body.child(detail.hotspot_status(hs, cx))
            })
            .when(show_clips, |body| {
                let visible_rows = if has_sessions || apps_expanded {
                    4
                } else {
                    5 + extra_rows as usize
                };
                body.child(detail.clipboard(&snapshot, visible_rows, cx))
            });
        scroll_view(
            "device-detail-scroll",
            div().px(layout.inset).pb_3().items_center().child(body),
        )
        .bg(palette.bg_canvas)
        .into_any_element()
    }
}
