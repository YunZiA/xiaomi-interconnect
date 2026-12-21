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
    assert_eq!(device.screen_state_label(), Some(("屏幕已点亮", true)));
}
