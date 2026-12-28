//! 设备分类、连接通道、互联能力、无线网卡诊断与两阶段自检文案。

use super::{current_locale, tr, Locale};

/// 设备完整类别名（与 `interconnect_core::sdk::protocol::device_type::DeviceKind` 一一对应）。
pub fn device_category_label(
    kind: interconnect_core::sdk::protocol::device_type::DeviceKind,
) -> &'static str {
    use interconnect_core::sdk::protocol::device_type::DeviceKind;
    match kind {
        DeviceKind::XiaomiPhone => tr("小米手机", "Xiaomi Phone"),
        DeviceKind::XiaomiPad => tr("小米平板", "Xiaomi Pad"),
        DeviceKind::XiaomiPc => tr("小米电脑", "Xiaomi PC"),
        DeviceKind::OtherPc => tr("个人电脑", "PC"),
        DeviceKind::AppleMac => "Mac",
        DeviceKind::AppleIphone => "iPhone",
        DeviceKind::AppleIpad => "iPad",
        DeviceKind::Tv => tr("小米电视", "Xiaomi TV"),
        DeviceKind::Speaker => tr("智能音箱", "Smart Speaker"),
        DeviceKind::Wearable => tr("穿戴设备", "Wearable"),
        DeviceKind::Watch => tr("小米手表", "Xiaomi Watch"),
        DeviceKind::Car => tr("小米汽车", "Xiaomi Car"),
        DeviceKind::Router => tr("小米路由器", "Xiaomi Router"),
        DeviceKind::Camera => tr("智能摄像机", "Smart Camera"),
        DeviceKind::Glasses => tr("智能眼镜", "Smart Glasses"),
        DeviceKind::Nas => tr("小米 NAS", "Xiaomi NAS"),
        DeviceKind::Unknown => tr("小米互联设备", "Xiaomi Device"),
    }
}

/// 设备紧凑短标签。
pub fn device_short_label(
    kind: interconnect_core::sdk::protocol::device_type::DeviceKind,
) -> &'static str {
    use interconnect_core::sdk::protocol::device_type::DeviceKind;
    match kind {
        DeviceKind::XiaomiPhone => tr("手机", "Phone"),
        DeviceKind::XiaomiPad => tr("平板", "Tablet"),
        DeviceKind::XiaomiPc | DeviceKind::OtherPc => tr("电脑", "PC"),
        DeviceKind::AppleMac => "Mac",
        DeviceKind::AppleIphone => "iPhone",
        DeviceKind::AppleIpad => "iPad",
        DeviceKind::Tv => tr("电视", "TV"),
        DeviceKind::Speaker => tr("音箱", "Speaker"),
        DeviceKind::Wearable => tr("穿戴", "Wearable"),
        DeviceKind::Watch => tr("手表", "Watch"),
        DeviceKind::Car => tr("汽车", "Car"),
        DeviceKind::Router => tr("路由器", "Router"),
        DeviceKind::Camera => tr("摄像机", "Camera"),
        DeviceKind::Glasses => tr("眼镜", "Glasses"),
        DeviceKind::Nas => "NAS",
        DeviceKind::Unknown => tr("设备", "Device"),
    }
}

/// 将标准能力名称投影为当前界面语言标签。
pub fn capability_label(canonical: &str) -> &'static str {
    match canonical {
        "跨端剪贴板" => tr("跨端剪贴板", "Clipboard"),
        "小米互传" => tr("小米互传", "MiShare"),
        "通知流转" => tr("通知流转", "Notifications"),
        "响铃查找" => tr("响铃查找", "Ring to Find"),
        "镜像投屏" => tr("镜像投屏", "Screen Mirroring"),
        _ => "",
    }
}

/// 默认未命名设备占位名。
pub fn default_device_name() -> &'static str {
    tr("小米设备", "Xiaomi Device")
}

/// 默认手机占位名。
pub fn default_phone_name() -> &'static str {
    tr("小米手机", "Xiaomi Phone")
}

/// 设备连接通道紧凑标签。
pub fn channel_label(connected: bool, has_wlan: bool, has_ble: bool) -> &'static str {
    if !connected {
        return tr("未连接", "Disconnected");
    }
    if has_wlan && has_ble {
        tr("Wi-Fi + 蓝牙", "Wi-Fi + Bluetooth")
    } else if has_wlan {
        "Wi-Fi"
    } else if has_ble {
        tr("蓝牙", "Bluetooth")
    } else {
        tr("局域网", "LAN")
    }
}

/// 设备详情连接通道完整说明。
pub fn channel_detail_label(connected: bool, has_wlan: bool, has_ble: bool) -> &'static str {
    if !connected {
        return tr("无在线认证通道", "No authenticated channel");
    }
    if has_wlan && has_ble {
        tr("Wi-Fi 局域网与蓝牙双通道", "Wi-Fi LAN & Bluetooth")
    } else if has_wlan {
        tr("Wi-Fi 局域网通道", "Wi-Fi LAN")
    } else if has_ble {
        tr("低功耗蓝牙 (BLE) 通道", "Bluetooth Low Energy (BLE)")
    } else {
        tr("局域网发现", "LAN Discovery")
    }
}

/// 首页设备连接状态短句。
pub fn connection_status_label(connected: bool, has_wlan: bool, has_ble: bool) -> &'static str {
    if !connected {
        return tr("未连接", "Disconnected");
    }
    match (has_wlan, has_ble) {
        (true, true) => tr("已通过 Wi-Fi 和蓝牙连接", "Connected via Wi-Fi & Bluetooth"),
        (true, false) => tr("已通过 Wi-Fi 连接", "Connected via Wi-Fi"),
        (false, true) => tr("已通过蓝牙连接", "Connected via Bluetooth"),
        (false, false) => tr("已连接", "Connected"),
    }
}

/// 屏幕亮灭状态标签。
pub fn screen_state_label(on: bool) -> &'static str {
    if on {
        tr("屏幕已点亮", "Screen On")
    } else {
        tr("已息屏", "Screen Off")
    }
}

/// 蓝牙服务状态标签。
pub fn ble_state_label(state: &str) -> Option<&'static str> {
    match state {
        "running" => Some(tr("运行中", "Running")),
        "not_started" => Some(tr("未启动", "Not Started")),
        "unsupported" => Some(tr("平台/硬件不支持", "Unsupported")),
        "failed" => Some(tr("启动失败", "Failed to Start")),
        _ => None,
    }
}

/// Wi-Fi Direct 后端状态标签。
pub fn p2p_state_label(state: &str) -> &'static str {
    match state {
        "ready" => tr("后端可用", "Ready"),
        "unsupported" => tr("平台/硬件不支持", "Unsupported"),
        "failed" => tr("探测失败", "Probe Failed"),
        _ => tr("未探测", "Not Probed"),
    }
}

/// P2P 偏好策略标签。
pub fn p2p_preference_label(preference: &str) -> &'static str {
    match preference {
        "always" => tr("始终", "Always"),
        "never" => tr("从不", "Never"),
        _ => tr("自动（同网不升级）", "Auto (Stay on LAN)"),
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
        return tr("是", "Yes");
    }
    match state {
        _ if preference == "never" => tr("否（已禁用）", "No (Disabled)"),
        "unsupported" => tr("否（平台不支持）", "No (Unsupported)"),
        "failed" => tr("否（探测失败）", "No (Probe Failed)"),
        "ready" if preference == "auto" && lan_peer => tr("否（同网直连）", "No (Same LAN)"),
        "ready" => tr("否", "No"),
        _ => tr("否（未探测）", "No (Not Probed)"),
    }
}

/// P2P 上次入组结果标签。
pub fn p2p_join_result_label(result: &str) -> &'static str {
    match result {
        "ok" => tr("成功", "Succeeded"),
        "scan_miss" => tr("未发现网络", "Network Not Found"),
        "auth_failed" => tr("密钥错误", "Auth Failed"),
        "connect_timeout" => tr("连接超时", "Connection Timed Out"),
        "no_dhcp_lease" => tr("未获取地址", "No DHCP Lease"),
        _ => tr("已中止", "Aborted"),
    }
}

/// P2P 信道展示标签。
pub fn wifi_channel_label(mhz: u32) -> String {
    if mhz < 2400 {
        return "—".to_owned();
    }
    let fmt_ch = |band: &str, ch: u32| match current_locale() {
        Locale::ZhCn => format!("{band}（信道 {ch}）"),
        Locale::EnUs => format!("{band} (Ch {ch})"),
    };
    if mhz == 2484 {
        return fmt_ch("2.4 GHz", 14);
    }
    if (2412..2500).contains(&mhz) {
        return fmt_ch("2.4 GHz", (mhz - 2412) / 5 + 1);
    }
    if (2400..2412).contains(&mhz) {
        return match current_locale() {
            Locale::ZhCn => format!("2.4 GHz（{mhz} MHz）"),
            Locale::EnUs => format!("2.4 GHz ({mhz} MHz)"),
        };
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
        return tr("未发生", "None").to_owned();
    };
    let seconds = elapsed_ms as f64 / 1000.0;
    let status = p2p_join_result_label(result);
    match current_locale() {
        Locale::ZhCn => format!("{ssid} {status}（{seconds:.1} s）"),
        Locale::EnUs => format!("{ssid} {status} ({seconds:.1}s)"),
    }
}

/// P2P 加入统计摘要。
pub fn p2p_join_stats_label(joins: u64, failures: u64) -> String {
    match current_locale() {
        Locale::ZhCn => format!("尝试 {joins} / 失败 {failures}"),
        Locale::EnUs => format!("Attempts {joins} / Failed {failures}"),
    }
}

/// Windows 防火墙状态标签。
pub fn firewall_status_label(
    supported: bool,
    probe_ok: bool,
    private_allowed: bool,
    public_allowed: bool,
) -> &'static str {
    if !supported {
        tr("不适用", "N/A")
    } else if !probe_ok {
        tr("探测失败", "Probe Failed")
    } else if private_allowed && public_allowed {
        tr("已放行", "Allowed")
    } else if !private_allowed && !public_allowed {
        tr("专用/公用均未放行", "Blocked on Private & Public")
    } else if !public_allowed {
        tr("公用网络未放行", "Blocked on Public Network")
    } else {
        tr("专用网络未放行", "Blocked on Private Network")
    }
}

/// Windows 防火墙阻拦入站规则的修复提示。
pub fn firewall_remediation_warning() -> &'static str {
    tr(
        "Windows 防火墙尚未放行本程序入站规则：Wi-Fi Direct 虚拟网卡默认划归「公用网络」，拦截入站端口会导致文件互传与投屏等待约 20 秒后超时",
        "Windows Firewall is blocking inbound rules for this app: Wi-Fi Direct virtual adapters default to Public networks, which can cause file transfer and mirroring to time out after ~20s.",
    )
}

/// 热点失败错误提示。
pub fn hotspot_route_rejected(status: u32) -> String {
    match current_locale() {
        Locale::ZhCn => format!("手机拒绝热点逻辑通道（status={status}）"),
        Locale::EnUs => format!("Phone rejected hotspot channel (status={status})"),
    }
}

/// 热点开启失败错误码提示。
pub fn hotspot_open_failed_code(code: u8) -> String {
    match current_locale() {
        Locale::ZhCn => format!("手机开启个人热点失败（错误码 {code}）"),
        Locale::EnUs => format!("Phone failed to enable hotspot (code {code})"),
    }
}

/// 热点默认失败提示。
pub fn hotspot_open_failed_generic() -> &'static str {
    tr(
        "手机个人热点开启失败，请确认设备在线后重试",
        "Failed to enable phone hotspot. Check that the device is online and try again.",
    )
}
