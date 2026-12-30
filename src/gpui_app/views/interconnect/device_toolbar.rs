//! 当前设备的快捷操作。按钮直接绑定设备 ID，收起或翻页不改变已发出的请求。

use gpui::{div, point, prelude::*, px, svg, BoxShadow, Context, Div, FontWeight, Role};

use super::InterconnectView;
use crate::application_api::AppSnapshot;
use crate::gpui_app::components::{FONT_CAPTION_COMPACT, FONT_XS, RADIUS_CARD_SM, RADIUS_DIALOG};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::PageEvent;
use crate::i18n::{current_locale, tr, Locale};

impl InterconnectView {
    pub(super) fn device_toolbar(
        &self,
        idx: usize,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let device = &snapshot.devices[idx];
        let ringing = snapshot
            .ringfind_operations
            .iter()
            .any(|op| op.target.eq_ignore_ascii_case(&device.id) && op.wants_ringing());
        let mirroring = snapshot.is_device_mirroring(&device.id, &device.ip_addresses);
        let hotspot = snapshot
            .hotspot_for_device(&device.id)
            .is_some_and(|state| state.is_active_or_opening());

        let actions = super::actions::action_capabilities(snapshot, device);
        let show_mirror = actions.screen_mirror || mirroring;
        let show_send = actions.file_transfer;
        let show_ring = actions.ringfind || ringing;
        let show_hotspot = hotspot;
        let show_unlock = super::actions::can_unlock_phone(snapshot, device, actions);
        let action_count = usize::from(show_mirror)
            + usize::from(show_send)
            + usize::from(show_ring)
            + usize::from(show_hotspot)
            + usize::from(show_unlock);
        if action_count == 0 {
            return None;
        }
        let compact = action_count >= 4;
        let button_width = if action_count >= 5 {
            42.0
        } else if compact {
            49.0
        } else {
            56.0
        };

        let dev_name = device.display_name();
        let button =
            |key: &'static str, label: &'static str, icon: &'static str, color: gpui::Hsla| {
                div()
                    .id((key, idx))
                    .role(Role::Button)
                    .aria_label(match current_locale() {
                        Locale::ZhCn => format!("{label}，{dev_name}"),
                        Locale::EnUs => format!("{label}, {dev_name}"),
                    })
                    .w(px(button_width))
                    .h(px(50.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(3.0))
                    .whitespace_nowrap()
                    .text_size(px(if compact {
                        FONT_XS
                    } else {
                        FONT_CAPTION_COMPACT
                    }))
                    .line_height(px(16.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .cursor_pointer()
                    .rounded(px(RADIUS_CARD_SM))
                    .hover(move |s| s.bg(color.opacity(0.10)))
                    .child(svg().path(icon).size(px(18.0)).text_color(color))
                    .child(label)
            };

        let mirror_id = device.id.clone();
        let mirror_name = device.name.clone();
        let mirror_ip = device.ip_addresses.first().cloned();
        let send_id = device.id.clone();
        let ring_id = device.id.clone();
        let ring_name = device.name.clone();
        let unlock_id = device.id.clone();
        let unlock_name = device.name.clone();
        let actions = div()
            .debug_selector(|| format!("device-actions-{idx}"))
            .flex()
            .items_center()
            .when(show_mirror, |row| {
                let mirror = button(
                    "find-dev-mirror-btn",
                    if mirroring {
                        tr("停止投屏", "Stop")
                    } else {
                        tr("投屏", "Mirror")
                    },
                    "icons/screen_cast.svg",
                    if mirroring {
                        palette.danger
                    } else {
                        palette.accent
                    },
                )
                .debug_selector(|| format!("device-mirror-{idx}"));
                row.child(mirror.on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_device_mirror(
                        mirror_id.clone(),
                        mirror_name.clone(),
                        mirror_ip.clone(),
                        cx,
                    );
                })))
            })
            .when(show_send, |row| {
                row.child(
                    button(
                        "find-dev-send-btn",
                        tr("传文件", "Send"),
                        "icons/file_send.svg",
                        palette.text_secondary,
                    )
                    .debug_selector(|| format!("device-send-{idx}"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PageEvent::SendFiles(Some(send_id.clone())));
                    })),
                )
            })
            .when(show_ring, |row| {
                let ring = button(
                    "find-dev-ring-btn",
                    if ringing {
                        tr("停止响铃", "Stop")
                    } else {
                        tr("响铃", "Ring")
                    },
                    "icons/ring.svg",
                    if ringing {
                        palette.danger
                    } else {
                        palette.text_secondary
                    },
                )
                .debug_selector(|| format!("device-ring-{idx}"));
                row.child(ring.on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_device_ring(ring_id.clone(), ring_name.clone(), cx);
                })))
            })
            .when(show_hotspot, |row| {
                let id = device.id.clone();
                let name = device.name.clone();
                row.child(
                    button(
                        "find-dev-hotspot-btn",
                        tr("关闭热点", "Hotspot"),
                        "icons/hotspot.svg",
                        palette.danger,
                    )
                    .debug_selector(|| format!("device-hotspot-{idx}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_device_hotspot(id.clone(), name.clone(), cx);
                    })),
                )
            })
            .when(show_unlock, |row| {
                row.child(
                    button(
                        "find-dev-unlock-btn",
                        tr("解锁手机", "Unlock"),
                        "icons/eye_open.svg",
                        palette.accent,
                    )
                    .debug_selector(|| format!("device-unlock-{idx}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.unlock_phone(unlock_id.clone(), unlock_name.clone(), cx);
                    })),
                )
            });

        Some(
            div()
                .debug_selector(|| "device-toolbar".into())
                .occlude()
                .flex_shrink_0()
                .mt(px(10.0))
                .p(px(6.0))
                .bg(palette.elevated_bg.opacity(0.96))
                .rounded(px(RADIUS_DIALOG))
                .shadow(vec![BoxShadow {
                    color: palette.shadow_sm,
                    blur_radius: px(18.0),
                    spread_radius: px(-2.0),
                    offset: point(px(0.0), px(6.0)),
                    inset: false,
                }])
                .child(actions),
        )
    }
}
