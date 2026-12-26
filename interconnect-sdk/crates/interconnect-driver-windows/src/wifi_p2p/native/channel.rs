//! 虚拟 GO 就绪后读取工作信道。WinRT 广播器没有承诺采用手机偏好的频率。

use super::{adapter_addresses, enumerate_interfaces, is_virtual_interface, open_handle};
use std::net::Ipv4Addr;
use windows::{
    core::GUID,
    Win32::{
        Foundation::{ERROR_SUCCESS, HANDLE},
        NetworkManagement::{
            IpHelper::ConvertInterfaceLuidToGuid,
            Ndis::NET_LUID_LH,
            WiFi::{wlan_intf_opcode_channel_number, WlanCloseHandle, WlanFreeMemory, WlanQueryInterface},
        },
    },
};

fn query(handle: HANDLE, guid: &GUID) -> Option<u32> {
    let mut size = 0;
    let mut data = std::ptr::null_mut();
    let code = unsafe {
        WlanQueryInterface(handle, guid, wlan_intf_opcode_channel_number, None, &mut size, &mut data, None)
    };
    if data.is_null() {
        return None;
    }
    // WLAN_INTF_OPCODE 的 channel_number 返回 ULONG，缓冲区由 WLAN API 分配。
    let channel = (code == ERROR_SUCCESS.0 && size as usize >= size_of::<u32>())
        .then(|| unsafe { data.cast::<u32>().read_unaligned() });
    unsafe { WlanFreeMemory(data) };
    channel.filter(|value| *value != 0)
}

fn virtual_channel(handle: HANDLE, addr: Ipv4Addr) -> Option<u32> {
    let adapter = adapter_addresses().ok()?.into_iter()
        .find(|iface| iface.is_up && iface.ipv4.contains(&addr))?;
    let luid = NET_LUID_LH { Value: adapter.interface_luid };
    let mut guid = GUID::default();
    if unsafe { ConvertInterfaceLuidToGuid(&luid, &mut guid) } != ERROR_SUCCESS {
        return None;
    }
    query(handle, &guid)
}

/// 部分驱动拒绝查询虚拟接口（项目 issue #4）。仅有一个已关联的物理无线接口时，
/// 以它的信道作为同信道并发提示；多接口、离线或查询失败时用 0 表示未知。
pub(in crate::wifi_p2p) fn hosted_channel(addr: Ipv4Addr) -> u32 {
    let Ok(handle) = open_handle() else { return 0 };
    let channel = virtual_channel(handle, addr).or_else(|| {
        let interfaces = enumerate_interfaces(handle).ok()?;
        let mut active = interfaces.iter().filter(|iface| {
            iface.ready && iface.connected && !is_virtual_interface(&iface.description)
        });
        let interface = active.next()?;
        if active.next().is_some() {
            return None;
        }
        query(handle, &interface.guid)
    });
    unsafe { let _ = WlanCloseHandle(handle, None); }
    channel.unwrap_or(0)
}
