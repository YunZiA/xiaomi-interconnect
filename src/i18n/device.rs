//! 设备分类、连接通道、互联能力、无线网卡诊断与两阶段自检文案。

/// 设备完整类别名（与 `interconnect_core::sdk::protocol::device_type::DeviceKind` 一一对应）。
pub fn device_category_label(
    kind: interconnect_core::sdk::protocol::device_type::DeviceKind,
) -> &'static str {
    use interconnect_core::sdk::protocol::device_type::DeviceKind;
    match kind {
        DeviceKind::XiaomiPhone => tr!(brand::phone),
        DeviceKind::XiaomiPad => tr!(common::xiaomi_pad),
        DeviceKind::XiaomiPc => tr!(common::xiaomi_pc),
        DeviceKind::OtherPc => tr!(device::personal_computer),
        DeviceKind::AppleMac => "Mac",
        DeviceKind::AppleIphone => "iPhone",
        DeviceKind::AppleIpad => "iPad",
        DeviceKind::Tv => tr!(device::xiaomi_tv),
        DeviceKind::Speaker => tr!(device::smart_speaker),
        DeviceKind::Wearable => tr!(device::wearable_device),
        DeviceKind::Watch => tr!(device::xiaomi_watch),
        DeviceKind::Car => tr!(device::xiaomi_car),
        DeviceKind::Router => tr!(device::xiaomi_router),
        DeviceKind::Camera => tr!(device::smart_camera),
        DeviceKind::Glasses => tr!(device::smart_glasses),
        DeviceKind::Nas => tr!(device::xiaomi_nas),
        DeviceKind::Unknown => tr!(common::interconnect_device),
    }
}

/// 设备紧凑短标签。
pub fn device_short_label(
    kind: interconnect_core::sdk::protocol::device_type::DeviceKind,
) -> &'static str {
    use interconnect_core::sdk::protocol::device_type::DeviceKind;
    match kind {
        DeviceKind::XiaomiPhone => tr!(device::phone),
        DeviceKind::XiaomiPad => tr!(device::tablet),
        DeviceKind::XiaomiPc | DeviceKind::OtherPc => tr!(device::pc),
        DeviceKind::AppleMac => "Mac",
        DeviceKind::AppleIphone => "iPhone",
        DeviceKind::AppleIpad => "iPad",
        DeviceKind::Tv => tr!(device::tv),
        DeviceKind::Speaker => tr!(device::speaker),
        DeviceKind::Wearable => tr!(device::wearable),
        DeviceKind::Watch => tr!(device::watch),
        DeviceKind::Car => tr!(device::car),
        DeviceKind::Router => tr!(device::router),
        DeviceKind::Camera => tr!(device::camera),
        DeviceKind::Glasses => tr!(device::glasses),
        DeviceKind::Nas => "NAS",
        DeviceKind::Unknown => tr!(device::device),
    }
}

/// 将标准能力名称投影为当前界面语言标签。
pub fn capability_label(canonical: &str) -> &'static str {
    match canonical {
        "跨端剪贴板" => tr!(device::clipboard),
        "小米互传" => tr!(common::mishare),
        "通知流转" => tr!(common::notifications),
        "响铃查找" => tr!(device::ring_to_find),
        "镜像投屏" => tr!(common::screen_mirroring),
        _ => "",
    }
}

/// 默认未命名设备占位名。
pub fn default_device_name() -> &'static str {
    tr!(brand::device)
}

/// 默认手机占位名。
pub fn default_phone_name() -> &'static str {
    tr!(brand::phone)
}

/// 设备连接通道紧凑标签。
pub fn channel_label(connected: bool, has_wlan: bool, has_ble: bool) -> &'static str {
    if !connected {
        return tr!(common::disconnected);
    }
    if has_wlan && has_ble {
        tr!(device::wifi_bluetooth)
    } else if has_wlan {
        "Wi-Fi"
    } else if has_ble {
        tr!(common::bluetooth)
    } else {
        tr!(common::lan)
    }
}

/// 设备详情连接通道完整说明。
pub fn channel_detail_label(connected: bool, has_wlan: bool, has_ble: bool) -> &'static str {
    if !connected {
        return tr!(device::no_authenticated_channel);
    }
    if has_wlan && has_ble {
        tr!(device::wifi_lan_bluetooth)
    } else if has_wlan {
        tr!(device::wifi_lan)
    } else if has_ble {
        tr!(device::bluetooth_low_energy_ble)
    } else {
        tr!(device::lan_discovery)
    }
}

/// 首页设备连接状态短句。
pub fn connection_status_label(connected: bool, has_wlan: bool, has_ble: bool) -> &'static str {
    if !connected {
        return tr!(common::disconnected);
    }
    match (has_wlan, has_ble) {
        (true, true) => tr!(device::connected_via_wifi_bluetooth),
        (true, false) => tr!(device::connected_via_wifi),
        (false, true) => tr!(device::connected_via_bluetooth),
        (false, false) => tr!(common::connected),
    }
}

/// 屏幕亮灭状态标签。
pub fn screen_state_label(on: bool) -> &'static str {
    if on {
        tr!(device::screen_on)
    } else {
        tr!(device::screen_off)
    }
}

/// 蓝牙服务状态标签。
pub fn ble_state_label(state: &str) -> Option<&'static str> {
    match state {
        "running" => Some(tr!(common::running)),
        "not_started" => Some(tr!(common::not_started)),
        "unsupported" => Some(tr!(device::unsupported)),
        "failed" => Some(tr!(device::failed_to_start)),
        _ => None,
    }
}

/// Wi-Fi Direct 后端状态标签。
pub fn p2p_state_label(state: &str) -> &'static str {
    match state {
        "ready" => tr!(device::ready),
        "unsupported" => tr!(device::unsupported),
        "failed" => tr!(common::probe_failed),
        _ => tr!(common::not_probed),
    }
}

/// P2P 偏好策略标签。
pub fn p2p_preference_label(preference: &str) -> &'static str {
    match preference {
        "always" => tr!(device::always),
        "never" => tr!(device::never),
        _ => tr!(device::auto_stay_on_lan),
    }
}

/// P2P 介质声明状态标签。
pub fn p2p_advertised_medium_label(
    advertised: bool,
    state: &str,
    preference: &str,
    lan_peer: bool,
) -> &'static str {
    if advertised {
        return tr!(device::yes);
    }
    match state {
        _ if preference == "never" => tr!(device::no_disabled),
        "unsupported" => tr!(device::no_unsupported),
        "failed" => tr!(device::no_probe_failed),
        "ready" if preference == "auto" && lan_peer => tr!(device::no_same_lan),
        "ready" => tr!(device::no),
        _ => tr!(device::no_not_probed),
    }
}

/// P2P 上次入组结果标签。
pub fn p2p_join_result_label(result: &str) -> &'static str {
    match result {
        "ok" => tr!(device::succeeded),
        "scan_miss" => tr!(device::network_not_found),
        "auth_failed" => tr!(device::auth_failed),
        "connect_timeout" => tr!(device::connection_timed_out),
        "no_dhcp_lease" => tr!(device::no_dhcp_lease),
        _ => tr!(device::aborted),
    }
}

/// P2P 信道展示标签。
pub fn wifi_channel_label(mhz: u32) -> String {
    if mhz < 2400 {
        return "—".to_owned();
    }
    let fmt_ch = |band: &str, ch: u32| tr!(device::wifi_channel, band = band, ch = ch);
    if mhz == 2484 {
        return fmt_ch("2.4 GHz", 14);
    }
    if (2412..2500).contains(&mhz) {
        return fmt_ch("2.4 GHz", (mhz - 2412) / 5 + 1);
    }
    if (2400..2412).contains(&mhz) {
        return tr!(device::wifi_frequency, mhz);
    }
    if (5950..7125).contains(&mhz) {
        return fmt_ch("6 GHz", (mhz - 5950) / 5);
    }
    if (5000..5900).contains(&mhz) {
        return fmt_ch("5 GHz", (mhz - 5000) / 5);
    }
    format!("{mhz} MHz")
}

/// P2P 上次加入摘要。
pub fn p2p_last_join_label(ssid: Option<&str>, result: &str, elapsed_ms: u64) -> String {
    let Some(ssid) = ssid else {
        return tr!(device::none).to_owned();
    };
    let seconds = elapsed_ms as f64 / 1000.0;
    let status = p2p_join_result_label(result);
    tr!(
        device::last_join,
        ssid = ssid,
        status = status,
        seconds = seconds
    )
}

/// P2P 加入统计摘要。
pub fn p2p_join_stats_label(joins: u64, failures: u64) -> String {
    tr!(device::join_stats, joins = joins, failures = failures)
}

/// Windows 防火墙状态标签。
pub fn firewall_status_label(
    supported: bool,
    probe_ok: bool,
    private_allowed: bool,
    public_allowed: bool,
) -> &'static str {
    if !supported {
        tr!(device::n_a)
    } else if !probe_ok {
        tr!(common::probe_failed)
    } else if private_allowed && public_allowed {
        tr!(device::allowed)
    } else if !private_allowed && !public_allowed {
        tr!(device::blocked_on_private_public)
    } else if !public_allowed {
        tr!(device::blocked_on_public_network)
    } else {
        tr!(device::blocked_on_private_network)
    }
}

/// Windows 防火墙阻拦入站规则的修复提示。
pub fn firewall_remediation_warning() -> &'static str {
    tr!(device::firewall_remediation)
}

/// 热点失败错误提示。
pub fn hotspot_route_rejected(status: u32) -> String {
    tr!(device::hotspot_rejected, status)
}

/// 热点开启失败错误码提示。
pub fn hotspot_open_failed_code(code: u8) -> String {
    tr!(device::hotspot_failed, code)
}

/// 热点默认失败提示。
pub fn hotspot_open_failed_generic() -> &'static str {
    tr!(device::hotspot_open_failed)
}
