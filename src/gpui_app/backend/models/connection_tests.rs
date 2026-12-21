//! 离线卡片不能把缓存的网络端点与屏幕状态当作实时状态。

use super::SyncDeviceView;
use crate::continuity::netbus::options::screen_state;

fn device(connected: bool) -> SyncDeviceView {
    SyncDeviceView::from_json(&serde_json::json!({
        "device_id": "AABBCCDD", "device_name": "示例手机",
        "transport": "wlan + ble", "ip_addresses": ["192.0.2.10"],
        "medium_type": 258, "screen_state": screen_state::ON,
        "connection_state": if connected { "connected" } else { "not_connected" },
        "sync_capable": connected
    }))
}

#[test]
fn offline_card_hides_cached_channels_and_screen_state() {
    let device = device(false);
    assert_eq!(device.channel_label(), "未连接");
    assert_eq!(device.channel_detail_label(), "无在线认证通道");
    assert_eq!(device.status_label(), "未连接");
    assert_eq!(device.screen_state_label(), None);
}

#[test]
fn connected_card_keeps_live_channels_and_screen_state() {
    let device = device(true);
    assert_eq!(device.channel_label(), "Wi-Fi + 蓝牙");
    assert_eq!(device.status_label(), "已通过 Wi-Fi 和蓝牙连接");
    assert_eq!(device.screen_state_label(), Some(("屏幕已点亮", true)));
}

#[test]
fn connection_text_only_names_detected_channels() {
    let mut device = device(true);
    device.ip_addresses.clear();
    device.medium_type = 0;
    for (transport, label) in [
        ("wlan", "已通过 Wi-Fi 连接"),
        ("ble", "已通过蓝牙连接"),
        ("", "已连接"),
    ] {
        device.transport = transport.into();
        assert_eq!(device.status_label(), label);
    }
    device.medium_type = 258;
    assert_eq!(device.status_label(), "已通过 Wi-Fi 和蓝牙连接");
    device.sync_capable = false;
    assert_eq!(device.status_label(), "未连接");
    assert_eq!(device.screen_state_label(), None);
}

#[test]
fn screen_indicator_distinguishes_off_from_unreported() {
    let mut device = device(true);
    for (state, expected) in [
        (Some(screen_state::UNLOCK), Some(true)),
        (Some(screen_state::OFF), Some(false)),
        (None, None),
        (Some(i32::MAX), None),
    ] {
        device.screen_state = state;
        assert_eq!(device.screen_state_label().map(|(_, on)| on), expected);
    }
}
