//! 后台只读取连接配置中的 SSID，避免查询包含 BSSID 的当前连接详情而触发位置访问。
//! 参见微软 2025-05-30 的说明 <https://learn.microsoft.com/windows/win32/nativewifi/wi-fi-access-location-changes>。

use interconnect_core::driver_api::network::SsidCache;
use std::sync::OnceLock;
use std::time::Duration;
use windows::core::{GUID, HSTRING};
use windows::Networking::Connectivity::{
    ConnectionProfile, NetworkConnectivityLevel, NetworkInformation,
    NetworkStatusChangedEventHandler,
};

// 所有身份共享同一份系统网络状态。仅注册一次进程级通知，不捕获运行时或账号对象。
static CACHE: SsidCache = SsidCache::new(Duration::from_secs(60), Duration::from_secs(15));
static SUBSCRIPTION: OnceLock<Option<i64>> = OnceLock::new();

/// 主动使进程级 SSID 缓存失效，确保下次读取重新向系统查询。
pub(crate) fn invalidate_ssid_cache() {
    CACHE.invalidate();
}

/// 指定无线网卡当前活跃连接的 SSID 与系统配置名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdapterConnectionProfile {
    pub ssid: String,
    pub profile_name: String,
}

/// 通过 WinRT `NetworkInformation` 查询指定网卡 GUID 当前已连接的 WLAN SSID 与配置名。
///
/// 该路径不读取 BSSID，不触发 Windows 位置权限门控。
pub(crate) fn connected_profile_for_adapter(guid: &GUID) -> Option<AdapterConnectionProfile> {
    crate::com::ensure_com_initialized();
    let profiles = NetworkInformation::GetConnectionProfiles().ok()?;
    let count = profiles.Size().ok()?;
    for index in 0..count {
        let Ok(profile) = profiles.GetAt(index) else {
            continue;
        };
        if profile.IsWlanConnectionProfile() != Ok(true) {
            continue;
        }
        let Ok(level) = profile.GetNetworkConnectivityLevel() else {
            continue;
        };
        if level == NetworkConnectivityLevel::None {
            continue;
        }
        let Ok(adapter) = profile.NetworkAdapter() else {
            continue;
        };
        if adapter.NetworkAdapterId().ok() != Some(*guid) {
            continue;
        }
        let ssid = profile
            .WlanConnectionProfileDetails()
            .ok()
            .and_then(|details| details.GetConnectedSsid().ok())
            .map(|value| value.to_string_lossy());
        let profile_name = profile
            .ProfileName()
            .ok()
            .map(|value| value.to_string_lossy());
        if let Some(found) = build_adapter_connection_profile(ssid, profile_name) {
            return Some(found);
        }
    }
    None
}

/// 从读取到的 SSID 与系统配置名构造 `AdapterConnectionProfile`；SSID 缺失或为空时返回 `None`。
fn build_adapter_connection_profile(
    ssid: Option<String>,
    profile_name: Option<String>,
) -> Option<AdapterConnectionProfile> {
    let ssid = ssid.filter(|value| !value.is_empty())?;
    let profile_name = profile_name
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ssid.clone());
    Some(AdapterConnectionProfile { ssid, profile_name })
}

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

    #[test]
    fn adapter_connection_profile_falls_back_to_ssid_and_rejects_empty_ssid() {
        assert_eq!(
            build_adapter_connection_profile(
                Some("示例热点".to_owned()),
                Some("示例配置".to_owned()),
            ),
            Some(AdapterConnectionProfile {
                ssid: "示例热点".to_owned(),
                profile_name: "示例配置".to_owned(),
            })
        );
        assert_eq!(
            build_adapter_connection_profile(Some("示例热点".to_owned()), Some(String::new())),
            Some(AdapterConnectionProfile {
                ssid: "示例热点".to_owned(),
                profile_name: "示例热点".to_owned(),
            })
        );
        assert_eq!(
            build_adapter_connection_profile(Some("示例热点".to_owned()), None),
            Some(AdapterConnectionProfile {
                ssid: "示例热点".to_owned(),
                profile_name: "示例热点".to_owned(),
            })
        );
        assert_eq!(
            build_adapter_connection_profile(Some(String::new()), Some("示例配置".to_owned())),
            None
        );
        assert_eq!(
            build_adapter_connection_profile(None, Some("示例配置".to_owned())),
            None
        );
    }
}
