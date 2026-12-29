//! 后台只读取连接配置中的 SSID，避免查询包含 BSSID 的当前连接详情而触发位置访问。
//! 参见微软 2025-05-30 的说明 <https://learn.microsoft.com/windows/win32/nativewifi/wi-fi-access-location-changes>。

mod cache;

use self::cache::SsidCache;
use std::sync::OnceLock;
use windows::core::HSTRING;
use windows::Networking::Connectivity::{
    ConnectionProfile, NetworkConnectivityLevel, NetworkInformation,
    NetworkStatusChangedEventHandler,
};

// 所有身份共享同一份系统网络状态。仅注册一次进程级通知，不捕获运行时或账号对象。
static CACHE: SsidCache = SsidCache::new();
static SUBSCRIPTION: OnceLock<Option<i64>> = OnceLock::new();

/// 优先取系统首选连接的 SSID。无活跃 WLAN、无法唯一确定名称或查询失败时返回 `None`。
pub fn preferred_lan_ssid() -> Option<String> {
    crate::com::ensure_com_initialized();
    let subscription = SUBSCRIPTION.get_or_init(|| {
        let changed = NetworkStatusChangedEventHandler::new(|_| {
            CACHE.invalidate();
            Ok(())
        });
        NetworkInformation::NetworkStatusChanged(&changed).ok()
    });
    CACHE.get(subscription.is_some(), query_ssid)
}

fn query_ssid() -> Option<String> {
    if let Some(ssid) = NetworkInformation::GetInternetConnectionProfile()
        .ok()
        .and_then(profile_ssid)
    {
        return Some(ssid);
    }

    // 默认出口可能是以太网或 VPN，也可能只有无互联网的局域网可用。
    let profiles = NetworkInformation::GetConnectionProfiles().ok()?;
    let names = (0..profiles.Size().ok()?)
        .filter_map(|index| profiles.GetAt(index).ok())
        .filter_map(profile_ssid);
    unique_ssid(names)
}

// GetConnectionProfiles 的枚举顺序不代表优先级，多网卡连到不同网络时不猜测。
// 参见 <https://learn.microsoft.com/uwp/api/windows.networking.connectivity.networkinformation.getconnectionprofiles?view=winrt-26100>。
fn unique_ssid(mut names: impl Iterator<Item = String>) -> Option<String> {
    let first = names.next()?;
    names.all(|name| name == first).then_some(first)
}

fn profile_ssid(profile: ConnectionProfile) -> Option<String> {
    active_wlan_ssid(
        profile.IsWlanConnectionProfile().ok()?,
        || profile.GetNetworkConnectivityLevel().ok(),
        || {
            let details = profile.WlanConnectionProfileDetails().ok()?;
            details.GetConnectedSsid().ok()
        },
    )
}

// GetConnectionProfiles 也会列出已断开的历史配置，读取名称前必须先判断连接状态。
fn active_wlan_ssid(
    is_wlan: bool,
    level: impl FnOnce() -> Option<NetworkConnectivityLevel>,
    read_ssid: impl FnOnce() -> Option<HSTRING>,
) -> Option<String> {
    if !is_wlan || level()? == NetworkConnectivityLevel::None {
        return None;
    }
    let ssid = read_ssid()?;
    (!ssid.is_empty()).then(|| ssid.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_and_non_wlan_profiles_never_query_ssid() {
        let forbidden = || -> Option<HSTRING> { panic!("不应读取此配置的 SSID") };
        assert_eq!(
            active_wlan_ssid(false, || panic!("非 WLAN 不查询连接级别"), forbidden),
            None
        );
        assert_eq!(
            active_wlan_ssid(true, || Some(NetworkConnectivityLevel::None), forbidden),
            None
        );
        assert_eq!(active_wlan_ssid(true, || None, forbidden), None);
    }

    #[test]
    fn ambiguous_wifi_names_do_not_depend_on_enumeration_order() {
        let select = |names: &[&str]| unique_ssid(names.iter().map(|s| s.to_string()));
        assert_eq!(select(&[]), None);
        assert_eq!(select(&["示例甲", "示例甲"]).as_deref(), Some("示例甲"));
        assert_eq!(select(&["示例甲", "示例乙"]), None);
        assert_eq!(select(&["示例乙", "示例甲"]), None);
    }

    #[test]
    fn local_only_wifi_preserves_the_exact_network_name() {
        let name = " 示例网络 ";
        assert_eq!(
            active_wlan_ssid(
                true,
                || Some(NetworkConnectivityLevel::LocalAccess),
                || Some(HSTRING::from(name)),
            )
            .as_deref(),
            Some(name)
        );
    }

    #[test]
    fn failed_or_empty_ssid_is_unavailable() {
        for value in [None, Some(HSTRING::new())] {
            assert_eq!(
                active_wlan_ssid(
                    true,
                    || Some(NetworkConnectivityLevel::InternetAccess),
                    || value,
                ),
                None
            );
        }
    }
}
