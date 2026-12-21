//! `诊断`分页：按无线电分组只读展示蓝牙与 Wi-Fi Direct 的能力及运行时状态。

use gpui::{
    ClipboardItem, Context, Div, Hsla, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, div, px,
};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

/// 只读展示本机两块无线电（蓝牙 / Wi-Fi）的能力与运行时状态。
///
/// 页面按无线电分组，不按数据来源分组：蓝牙相关条目（状态、能力、已发现设备）
/// 全部位于「蓝牙 (BLE)」段落内，Wi-Fi / Wi-Fi Direct 相关条目位于「局域网与 Wi-Fi
/// Direct」段落内。每个段落标题右侧提供独立「复制」，页面顶部提供「复制全部」。
///
/// 数据全部来自 `service.snapshot` 的 `ble` / `p2p` 字段；视图层不直接访问底层协议句柄。
impl InterconnectWorkspace {
    pub(super) fn render_control_tab_diagnostics(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let divider = Self::control_row_divider(palette);
        let label_col = palette.text_secondary;
        let val_col = palette.text_primary;
        let muted = palette.text_muted;
        let ok_col = palette.connected;
        let ble = &self.snapshot.ble;
        let p2p = &self.snapshot.p2p;

        // 三段复制文本：整页 / 蓝牙 / 局域网（Wi-Fi）。
        let all_line = format!(
            "version={} build={} platform={} service_running={}\n{}\n{}",
            self.snapshot.app_version,
            self.snapshot.build_id,
            std::env::consts::OS,
            self.snapshot.service_running,
            ble.diagnostic_line(),
            p2p.diagnostic_line(),
        );
        let ble_line = {
            let mut text = ble.diagnostic_line();
            for device in &ble.observed {
                text.push_str(&format!(
                    "\nble.device={} ble.address={}",
                    device.device_id, device.address
                ));
            }
            text
        };
        let p2p_line = p2p.diagnostic_line();

        let (radio, radio_color): (String, Hsla) = match ble.radio_on {
            Some(true) => ("已开启".to_owned(), ok_col),
            Some(false) => ("已关闭".to_owned(), muted),
            None => ("未知".to_owned(), muted),
        };
        let flag = |supported: bool| -> (String, Hsla) {
            if supported {
                ("支持".to_owned(), ok_col)
            } else {
                ("不支持".to_owned(), muted)
            }
        };
        let (observe, observe_col) = flag(ble.observe);
        let (connect, connect_col) = flag(ble.connect);
        let (serve, serve_col) = flag(ble.serve);
        let (adv_mfg, adv_mfg_col) = flag(ble.advertise_manufacturer);
        let (adv_conn, adv_conn_col) = flag(ble.advertise_connectable);
        let (ext_adv, ext_adv_col) = flag(ble.extended_advertising);
        let mtu = ble
            .mtu_hint
            .map(|mtu| format!("{mtu} 字节（栈协商）"))
            .unwrap_or_else(|| "平台未提供".to_owned());

        // Wi-Fi Direct：手机建组、本机按普通 WPA2-PSK 站点加入。
        let (p2p_state, p2p_state_color): (String, Hsla) = if p2p.is_ready() {
            (p2p.state_label().to_owned(), ok_col)
        } else if p2p.state == "failed" {
            (p2p.state_label().to_owned(), palette.danger)
        } else {
            (p2p.state_label().to_owned(), muted)
        };
        let medium_color: Hsla = if p2p.advertised_medium {
            ok_col
        } else {
            muted
        };
        let (join_text, join_color): (String, Hsla) = match p2p.last_join.as_ref() {
            None => (p2p.last_join_label(), muted),
            Some(join) if join.succeeded() => (p2p.last_join_label(), ok_col),
            Some(_) => (p2p.last_join_label(), palette.danger),
        };
        let last_error = p2p
            .last_join
            .as_ref()
            .map(|join| clip(join.error.trim(), 60))
            .filter(|error| !error.is_empty())
            .unwrap_or_else(|| "—".to_owned());

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            // 页面顶栏：只读说明与整页复制
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(muted)
                            .child("只读无线电与通道状态快照，用于排查连接问题"),
                    )
                    .child(
                        ui_button(
                            "diag-copy-all-btn",
                            "复制全部",
                            ButtonVariant::AccentTint,
                            ButtonSize::Sm,
                            palette,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(all_line.clone()));
                            this.show_toast("已复制全部诊断信息", cx);
                        })),
                    ),
            )
            // ================= 蓝牙 (BLE) =================
            .child(
                div()
                    .w_full()
                    .pt_1()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        section_header("蓝牙 (BLE)", palette).child(
                            ui_button(
                                "diag-copy-ble-btn",
                                "复制",
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(ble_line.clone()));
                                this.show_toast("已复制蓝牙诊断信息", cx);
                            })),
                        ),
                    )
                    .child(
                        ui_grouped_card(palette)
                            .child(card_header("运行状态", ble.state_label(), palette, divider))
                            .child(row(
                                label_col,
                                divider,
                                "原因",
                                if ble.reason.is_empty() {
                                    "—".to_owned()
                                } else {
                                    ble.reason.clone()
                                },
                                if ble.reason.is_empty() { muted } else { val_col },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "适配器",
                                ble.adapter
                                    .clone()
                                    .unwrap_or_else(|| "平台未提供".to_owned()),
                                if ble.adapter.is_some() { val_col } else { muted },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "适配器地址",
                                if ble.adapter_address.is_empty() {
                                    "—".to_owned()
                                } else {
                                    ble.adapter_address.clone()
                                },
                                if ble.adapter_address.is_empty() {
                                    muted
                                } else {
                                    val_col
                                },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "蓝牙无线电",
                                radio,
                                radio_color,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "观测到的设备",
                                ble.observed_devices.to_string(),
                                val_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "已认证对端",
                                ble.authenticated_peers.to_string(),
                                val_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "剪贴板通道就绪",
                                if ble.clipboard_ready {
                                    "是".to_owned()
                                } else if self.snapshot.devices.iter().any(|d| d.has_wlan()) {
                                    // 同网时剪贴板投递优先走 WLAN（clipboard_sync.rs）；BLE 周期拉取兜底继续。
                                    // 此处仅表示 BLE 通道尚未完成首次成功拉取。
                                    "否（Wi-Fi 通道优先）".to_owned()
                                } else {
                                    "否".to_owned()
                                },
                                if ble.clipboard_ready { ok_col } else { muted },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "长文本拉取",
                                if ble.long_text_refusals == 0 && ble.wlan_deliveries == 0 {
                                    "未发生".to_owned()
                                } else {
                                    // BLE 计数表示连续两次 GATT 拉取均未取得正文，不代表手机一律拒绝。
                                    format!(
                                        "WLAN 成功 {} 次 / BLE 未返回正文 {} 次",
                                        ble.wlan_deliveries, ble.long_text_refusals
                                    )
                                },
                                muted,
                                true,
                            )),
                    )
                    .child(
                        ui_grouped_card(palette)
                            .child(card_header(
                                "协议能力",
                                "由平台蓝牙栈上报",
                                palette,
                                divider,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "广播扫描 (observe)",
                                observe,
                                observe_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "GATT central (connect)",
                                connect,
                                connect_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "GATT peripheral (serve)",
                                serve,
                                serve_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "厂商数据广播 (0x038F)",
                                adv_mfg,
                                adv_mfg_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "可连接广播",
                                adv_conn,
                                adv_conn_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "扩展广播",
                                ext_adv,
                                ext_adv_col,
                                false,
                            ))
                            .child(row(label_col, divider, "MTU", mtu, muted, true)),
                    )
                    .child({
                        let mut card = ui_grouped_card(palette).child(card_header(
                            "已发现的设备",
                            "来自广播扫描；地址随手机 RPA 轮换",
                            palette,
                            divider,
                        ));
                        if ble.observed.is_empty() {
                            card = card.child(row(
                                label_col,
                                divider,
                                "状态",
                                "暂无（等待手机广播）".to_owned(),
                                muted,
                                true,
                            ));
                        } else {
                            let total = ble.observed.len();
                            for (index, device) in ble.observed.iter().enumerate() {
                                let last = index + 1 == total;
                                let mut entry = div()
                                    .w_full()
                                    .py_2()
                                    .min_h(px(36.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3();
                                if !last {
                                    entry = entry.border_b_1().border_color(divider);
                                }
                                card = card.child(
                                    entry
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(val_col)
                                                .child(device.device_id.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(muted)
                                                .child(device.address.clone()),
                                        ),
                                );
                            }
                        }
                        card
                    }),
            )
            // ================= 局域网 / Wi-Fi Direct =================
            .child(
                div()
                    .w_full()
                    .pt_1()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        section_header("局域网与 Wi-Fi Direct", palette).child(
                            ui_button(
                                "diag-copy-p2p-btn",
                                "复制",
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(p2p_line.clone()));
                                this.show_toast("已复制 Wi-Fi 诊断信息", cx);
                            })),
                        ),
                    )
                    .child(
                        ui_grouped_card(palette)
                            .child(card_header(
                                "Wi-Fi Direct (P2P)",
                                "后端已探测；手机 GO 入组需真机验证",
                                palette,
                                divider,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "状态",
                                p2p_state,
                                p2p_state_color,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "原因",
                                if p2p.reason.is_empty() {
                                    "—".to_owned()
                                } else {
                                    clip(&p2p.reason, 60)
                                },
                                muted,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "后端",
                                p2p.backend_label(),
                                val_col,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "网卡",
                                if p2p.interface.is_empty() {
                                    "—".to_owned()
                                } else {
                                    p2p.interface.clone()
                                },
                                if p2p.interface.is_empty() {
                                    muted
                                } else {
                                    val_col
                                },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "本机 Wi-Fi 地址",
                                if p2p.wifi_mac.is_empty() {
                                    "—".to_owned()
                                } else {
                                    p2p.wifi_mac.clone()
                                },
                                if p2p.wifi_mac.is_empty() {
                                    muted
                                } else {
                                    val_col
                                },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "当前信道",
                                p2p.channel_label(),
                                muted,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "对端在局域网内",
                                if p2p.lan_peer {
                                    "是（局域网优先）".to_owned()
                                } else {
                                    "否".to_owned()
                                },
                                if p2p.lan_peer { ok_col } else { muted },
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "声明 P2P 介质",
                                p2p.advertised_medium_label(),
                                medium_color,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "介质优先级",
                                p2p.preference_label().to_owned(),
                                muted,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "上次加入",
                                join_text,
                                join_color,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "加入统计",
                                p2p.join_stats_label(),
                                muted,
                                false,
                            ))
                            .child(row(
                                label_col,
                                divider,
                                "最近错误",
                                last_error,
                                muted,
                                true,
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .pt_0p5()
                    .text_size(px(11.5))
                    .text_color(muted)
                    .child("能力为「不支持」时相关业务会自动改走局域网通道。"),
            )
    }
}

/// 无线电分组栏目标题行，右侧挂载分段复制按钮。
fn section_header(title: &'static str, palette: ThemePalette) -> Div {
    div()
        .w_full()
        .pl_0p5()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_secondary)
                .child(title),
        )
}

/// 诊断卡片表头：加粗卡片名 + 单行说明副标题。
fn card_header(
    title: &'static str,
    subtitle: &str,
    palette: ThemePalette,
    divider: Hsla,
) -> Div {
    div()
        .w_full()
        .py_2p5()
        .min_h(px(42.0))
        .border_b_1()
        .border_color(divider)
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_muted)
                        .child(subtitle.to_owned()),
                ),
        )
}

/// 紧凑只读诊断键值行。
fn row(
    label_color: Hsla,
    divider: Hsla,
    label: &'static str,
    value: String,
    value_color: Hsla,
    last: bool,
) -> Div {
    let row = div()
        .w_full()
        .py_2()
        .min_h(px(34.0))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(label_color)
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.5))
                .text_color(value_color)
                .child(value),
        );
    if last {
        row
    } else {
        row.border_b_1().border_color(divider)
    }
}

/// 按字符数截断过长文本，保证单行不撑破卡片。
fn clip(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut clipped: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}
