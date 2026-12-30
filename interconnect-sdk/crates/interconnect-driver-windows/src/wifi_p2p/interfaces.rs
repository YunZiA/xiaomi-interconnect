//! 入组前的候选网卡与主网状态观测。两者来自同一次枚举，多网卡时可以是不同接口。
//! 入组后的握手由原生守卫直接读取实际接口，不再经过这里的选卡策略。

use super::cache::InterfaceCache;
use super::native::{self, WlanInterface};
use crate::network::connected_profile_for_adapter;
use crate::wlan_acm::query_interface_state;
use interconnect_core::driver_api::wifi_p2p::{
    LiveWifiAssociation, NetworkInterfaceId, WifiConnectionState, WifiInterfaceInfo,
};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{wlan_interface_state_connected, WlanCloseHandle};

const STATE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct Selection {
    /// 枚举失败时为 Unknown，不能当作已断网。
    state: WifiConnectionState,
    /// 入组候选优先取空闲网卡；候选网卡的 MAC 与频率始终归属于同一接口。
    candidate: Option<WlanInterface>,
}

impl Selection {
    fn from_interfaces(interfaces: &[WlanInterface]) -> Self {
        let candidate = native::pick_interface(interfaces);
        let connected = interfaces.iter().any(|iface| {
            iface.ready && iface.connected && !native::is_virtual_interface(&iface.description)
        });
        Self {
            state: if connected {
                WifiConnectionState::Connected
            } else {
                WifiConnectionState::Disconnected
            },
            candidate,
        }
    }
}

#[derive(Default)]
pub(super) struct WifiInterfaces {
    selection: Mutex<Option<(Instant, Selection)>>,
    mac: InterfaceCache<String>,
    frequency: InterfaceCache<u32>,
}

impl WifiInterfaces {
    pub(super) fn clear(&self) {
        if let Ok(mut slot) = self.selection.lock() {
            *slot = None;
        }
        self.mac.clear();
        self.frequency.clear();
    }

    fn recent(&self) -> Option<Selection> {
        let slot = self.selection.lock().ok()?;
        let (at, selection) = slot.as_ref()?;
        (at.elapsed() < STATE_TTL).then(|| selection.clone())
    }

    /// 重新枚举并返回当前入组候选。状态探测缓存较长时也必须用它校验拓扑仍有效。
    pub(super) fn current_candidate(&self) -> Option<WlanInterface> {
        self.refresh(|selection, _| selection.candidate)
    }

    /// 实时检查与主动协商都刷新短期快照。只在枚举期间持锁，后台读取不等待 BSS 查询。
    fn refresh<T: Default>(&self, read: impl FnOnce(Selection, HANDLE) -> T) -> T {
        let mut slot = self.selection.lock().ok();
        let handle = native::open_handle().ok();
        let selection = handle
            .and_then(|handle| native::enumerate_interfaces(handle).ok())
            .map(|interfaces| Selection::from_interfaces(&interfaces))
            .unwrap_or_default();
        if let Some(slot) = slot.as_deref_mut() {
            *slot = Some((Instant::now(), selection.clone()));
        }
        drop(slot);
        let Some(handle) = handle else {
            return T::default();
        };
        let result = read(selection, handle);
        // SAFETY: 句柄由本次调用独占，所有同步查询结束后关闭一次。
        unsafe {
            let _ = WlanCloseHandle(handle, None);
        }
        result
    }

    /// 设备发现和诊断只复用候选接口的实测频率，不能为了填齐字段查询位置数据。
    pub(super) fn passive(&self) -> WifiInterfaceInfo {
        let selection = self
            .recent()
            .unwrap_or_else(|| self.refresh(|selection, _| selection));
        self.info(selection, None)
    }

    /// 直连协商或自检绕过短期选卡缓存，只有同一接口的测量结果可以复用。
    pub(super) fn active(&self) -> WifiInterfaceInfo {
        self.refresh(|selection, handle| self.info(selection, Some(handle)))
    }

    fn info(&self, selection: Selection, measure: Option<HANDLE>) -> WifiInterfaceInfo {
        let (interface, mac_addr, candidate_guid) = match selection.candidate {
            Some(iface) => {
                let id = native::guid_to_string(&iface.guid);
                let mac = self
                    .mac
                    .read_or_refresh(&id, || native::wifi_mac_for(&iface.guid));
                (Some(NetworkInterfaceId(id)), mac, Some(iface))
            }
            None => (None, String::new(), None),
        };
        // WifiInterfaceInfo 必须描述同一张网卡。空闲候选网卡没有当前连接，不能借用主网频率。
        let frequency_mhz = candidate_guid
            .filter(|iface| iface.connected)
            .map_or(0, |iface| {
                let guid = iface.guid;
                let id = native::guid_to_string(&guid);
                match measure {
                    Some(handle) => self.frequency.read_or_refresh(&id, || {
                        native::interface_frequency_mhz(handle, &guid).unwrap_or(0)
                    }),
                    None => self.frequency.fresh(&id).unwrap_or(0),
                }
            });
        WifiInterfaceInfo {
            state: selection.state,
            interface,
            mac_addr,
            frequency_mhz,
        }
    }

    /// 只有当前候选网卡仍处于连接状态时，才用它的实测频率补充自己的硬件能力画像。
    pub(super) fn frequency_on(&self, guid: &str) -> Option<u32> {
        let candidate = self.recent()?.candidate?;
        if !candidate.connected || native::guid_to_string(&candidate.guid) != guid {
            return None;
        }
        self.frequency.fresh(guid)
    }

    /// 入组前实时检查候选接口。其他网卡已连接并不意味着该接口需要切网。
    pub(super) fn live_association(&self) -> LiveWifiAssociation {
        self.refresh(|selection, handle| {
            let Some(candidate) = selection.candidate else {
                return LiveWifiAssociation {
                    state: selection.state,
                    ..Default::default()
                };
            };
            let guid = candidate.guid;
            let interface = Some(NetworkInterfaceId(native::guid_to_string(&guid)));
            if !candidate.connected {
                return LiveWifiAssociation {
                    state: WifiConnectionState::Disconnected,
                    connected_ssid: None,
                    interface,
                };
            }
            let connected_ssid =
                (query_interface_state(handle, &guid) == Some(wlan_interface_state_connected))
                    .then(|| connected_profile_for_adapter(&guid))
                    .flatten()
                    .and_then(|profile| {
                        let name = if profile.ssid.trim().is_empty() {
                            profile.profile_name.trim()
                        } else {
                            profile.ssid.trim()
                        };
                        (!name.is_empty()).then(|| name.to_owned())
                    });
            LiveWifiAssociation {
                state: WifiConnectionState::Connected,
                connected_ssid,
                interface,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::GUID;

    #[test]
    fn candidate_identity_and_frequency_follow_role_changes_even_with_identical_descriptions() {
        let mut interfaces = [1, 2].map(|index| WlanInterface {
            guid: GUID::from_u128(index),
            description: "示例同型号无线网卡".into(),
            connected: index == 1,
            ready: true,
        });
        let wifi = WifiInterfaces::default();
        let primary_id = native::guid_to_string(&interfaces[0].guid);
        let idle_id = native::guid_to_string(&interfaces[1].guid);
        wifi.frequency.read_or_refresh(&primary_id, || 5955);
        wifi.mac.read_or_refresh(&idle_id, || "示例地址乙".into());
        let first = wifi.info(Selection::from_interfaces(&interfaces), None);
        assert_eq!(first.interface.unwrap().0, idle_id);
        assert_eq!(first.mac_addr, "示例地址乙");
        assert_eq!(first.frequency_mhz, 0);

        interfaces[0].connected = false;
        interfaces[1].connected = true;
        wifi.mac
            .read_or_refresh(&primary_id, || "示例地址甲".into());
        let second = wifi.info(Selection::from_interfaces(&interfaces), None);
        assert_eq!(second.interface.unwrap().0, primary_id);
        assert_eq!(second.mac_addr, "示例地址甲");
        assert_eq!(second.frequency_mhz, 0);
    }

    #[test]
    fn connected_candidate_uses_its_own_frequency() {
        let interfaces = [WlanInterface {
            guid: GUID::from_u128(3),
            description: "示例无线网卡".into(),
            connected: true,
            ready: true,
        }];
        let wifi = WifiInterfaces::default();
        let guid = native::guid_to_string(&interfaces[0].guid);
        wifi.mac.read_or_refresh(&guid, || "示例地址丙".into());
        wifi.frequency.read_or_refresh(&guid, || 5955);

        let info = wifi.info(Selection::from_interfaces(&interfaces), None);
        assert_eq!(info.interface.unwrap().0, guid);
        assert_eq!(info.mac_addr, "示例地址丙");
        assert_eq!(info.frequency_mhz, 5955);
    }
}
