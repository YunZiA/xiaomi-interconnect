//! 只在需要恢复 WLAN 端点或手动刷新时，随剪贴板拉取主动同步设备信息。

use crate::runtime::Runtime;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) use interconnect_core::sdk::protocol::session::ble_identity_refresh::DeviceInfoRefresh;

/// 端点记忆只用于没有已认证 WLAN 会话时的重试间隔，不能据此判定设备在线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerWlanState {
    Unknown,
    OnWlan,
    OffWlan,
}

/// 长于降级拉取周期，避免每轮都把刚学到的端点判为过期。
const PEER_WLAN_MEMORY: Duration = Duration::from_secs(300);

fn peer_wlan_state_from_entry(
    entry: Option<&serde_json::Map<String, serde_json::Value>>,
    now_ms: i64,
) -> PeerWlanState {
    let Some(entry) = entry else {
        return PeerWlanState::Unknown;
    };
    let updated_at = entry
        .get("updated_at_ms")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if updated_at <= 0 || now_ms.saturating_sub(updated_at) > PEER_WLAN_MEMORY.as_millis() as i64 {
        return PeerWlanState::Unknown;
    }
    let has_endpoint = !entry
        .get("ip")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .is_empty()
        && entry.get("kcp_port").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
    if has_endpoint {
        PeerWlanState::OnWlan
    } else {
        PeerWlanState::OffWlan
    }
}

pub(super) fn cached_peer_wlan_state(
    runtime: &Runtime,
    device_id: &str,
    data_dir: &Path,
) -> PeerWlanState {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let account = runtime.current_credential();
    let endpoints = crate::continuity::discovery::endpoint_cache::load_account_endpoints(
        data_dir,
        account.as_ref().map(|token| token.user_id.as_str()),
    );
    let entry = endpoints
        .as_ref()
        .and_then(|map| map.get(&device_id.trim().to_ascii_uppercase()))
        .and_then(|v| v.as_object());
    peer_wlan_state_from_entry(entry, now_ms)
}

/// WLAN 可能在等待 GATT 连接或逻辑应答时就绪。重试间隔只判一次，实际发起
/// `00150323` 前再检查该对端的 WLAN 会话，避免短连接让手机反复报告介质变化。
pub(super) fn device_info_sync_gate(
    forced: bool,
    wlan_ready: impl Fn() -> bool,
    since_sync: Option<Duration>,
    cached_state: impl FnOnce() -> PeerWlanState,
) -> impl Fn() -> bool {
    let due = !forced
        && !wlan_ready()
        && since_sync.is_none_or(|elapsed| {
            let interval = match cached_state() {
                PeerWlanState::OnWlan => Duration::from_secs(15),
                // 已确认对端无局域网 IP 时拉长后台 00150323 同步间隔，减少非同网从设备的重复握手开销。
                PeerWlanState::OffWlan => Duration::from_secs(90),
                PeerWlanState::Unknown => Duration::from_secs(10),
            };
            elapsed > interval
        });
    move || forced || (due && !wlan_ready())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wlan_suppresses_first_and_expired_ble_sync_but_allows_manual_refresh() {
        let no_cache = || panic!("已有 WLAN 会话时不应读取端点缓存");
        for age in [None, Some(Duration::ZERO), Some(Duration::from_secs(90))] {
            let automatic = device_info_sync_gate(false, || true, age, no_cache);
            let manual = device_info_sync_gate(true, || true, age, no_cache);
            assert!(!automatic());
            assert!(manual());
        }
    }

    #[test]
    fn wlan_becoming_ready_during_gatt_setup_cancels_only_automatic_sync() {
        let ready = std::cell::Cell::new(false);
        let no_cache = || panic!("首次同步无需读取端点缓存");
        let automatic = device_info_sync_gate(false, || ready.get(), None, no_cache);
        let manual = device_info_sync_gate(true, || ready.get(), None, no_cache);
        assert!(automatic());
        ready.set(true);
        assert!(!automatic());
        assert!(manual());
    }

    #[test]
    fn missing_wlan_preserves_endpoint_retry_intervals() {
        for (state, seconds) in [
            (PeerWlanState::OnWlan, 15),
            (PeerWlanState::OffWlan, 90),
            (PeerWlanState::Unknown, 10),
        ] {
            let due = |forced, age| {
                let gate = device_info_sync_gate(forced, || false, Some(age), || state);
                gate()
            };
            let interval = Duration::from_secs(seconds);
            assert!(!due(false, interval));
            assert!(due(false, interval + Duration::from_millis(1)));
            assert!(due(true, Duration::ZERO));
        }
    }

    #[test]
    fn peer_wlan_state_falls_back_to_unknown_when_record_expires() {
        let on_wlan = serde_json::json!({
            "ip": "192.0.2.10",
            "kcp_port": 37180,
            "updated_at_ms": 999_999_000_i64,
        });
        let off_wlan = serde_json::json!({
            "ip": "",
            "kcp_port": 0,
            "updated_at_ms": 999_999_000_i64,
        });
        let now = 1_000_000_000_i64;
        assert_eq!(
            peer_wlan_state_from_entry(on_wlan.as_object(), now),
            PeerWlanState::OnWlan
        );
        assert_eq!(
            peer_wlan_state_from_entry(off_wlan.as_object(), now),
            PeerWlanState::OffWlan
        );
        assert_eq!(
            peer_wlan_state_from_entry(on_wlan.as_object(), now + 301_000),
            PeerWlanState::Unknown
        );
        assert_eq!(
            peer_wlan_state_from_entry(None, now),
            PeerWlanState::Unknown
        );
        assert_eq!(
            peer_wlan_state_from_entry(serde_json::json!({}).as_object(), now),
            PeerWlanState::Unknown
        );
    }
}
