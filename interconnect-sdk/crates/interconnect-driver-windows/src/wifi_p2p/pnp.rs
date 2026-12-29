//! Windows 无线网卡免提权 PnP 硬件识别与并发能力画像采集。
//!
//! 通过 `cfgmgr32.dll` 只读枚举网络适配器设备节点（`GUID_DEVCLASS_NET`），
//! 读取 `DEVPKEY_Device_HardwareIds` 与 `DEVPKEY_Device_DriverVersion`（无需管理员权限），
//! 结合 `wlanapi` 的接口能力与 Windows 11 Dual-STA 查询构造 `WifiConcurrencyCapabilities`。
//! 任意系统 API 不可用或查询失败时均优雅降级，绝不 panic。

use super::native;
use interconnect_core::driver_api::wifi_p2p::{
    desensitized_adapter_fingerprint, parse_windows_pnp_hardware_ids, CapabilityState, WifiBand,
    WifiConcurrencyCapabilities,
};
use windows::core::{GUID, HSTRING};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_DevNode_Registry_PropertyW, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Locate_DevNodeW, CM_DRP_DEVICEDESC, CM_DRP_FRIENDLYNAME,
    CM_DRP_HARDWAREID, CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT,
    CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_DriverVersion, DEVPKEY_Device_FriendlyName,
    DEVPKEY_Device_HardwareIds, DEVPROPTYPE,
};
use windows::Win32::Foundation::{DEVPROPKEY, ERROR_NOT_SUPPORTED, ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::WiFi::{
    dot11_phy_type_dsss, dot11_phy_type_eht, dot11_phy_type_erp, dot11_phy_type_he,
    dot11_phy_type_hrdsss, dot11_phy_type_ht, dot11_phy_type_ofdm, dot11_phy_type_vht,
    wlan_intf_opcode_secondary_sta_synchronized_connections, WlanCloseHandle, WlanFreeMemory,
    WlanGetInterfaceCapability, WlanQueryInterface, WLAN_INTERFACE_CAPABILITY,
};

/// Windows 网络适配器设备类 GUID（`GUID_DEVCLASS_NET`）。
const GUID_DEVCLASS_NET: &str = "{4d36e972-e325-11ce-bfc1-08002be10318}";

/// PnP 采集到的单张无线网卡只读硬件元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PnpAdapterIdentity {
    pub hardware_ids: Vec<String>,
    pub driver_version: Option<String>,
}

/// 采集当前主物理无线网卡的并发能力画像。
///
/// `winrt_go_available` 仅映射为 `CapabilityState::Advertised`（不可用时为 `Unsupported`），
/// 绝不在此处直接晋升为 `Verified`。
pub(super) fn probe_concurrency_capabilities(
    interface_description: &str,
    interface_guid: &str,
    winrt_go_available: bool,
) -> WifiConcurrencyCapabilities {
    let identity = if interface_description.is_empty() {
        PnpAdapterIdentity::default()
    } else {
        query_adapter_pnp_identity(interface_description)
    };
    let (vendor, vendor_id, device_id, bus_type) =
        parse_windows_pnp_hardware_ids(&identity.hardware_ids);
    let adapter_fingerprint =
        desensitized_adapter_fingerprint(vendor_id, device_id, bus_type, interface_guid);

    let (dual_sta, bands) = query_wlan_hardware_traits(interface_guid);

    let sta_go = if winrt_go_available {
        CapabilityState::Advertised
    } else {
        CapabilityState::Unsupported
    };
    let same_channel = if sta_go == CapabilityState::Advertised {
        CapabilityState::Advertised
    } else {
        CapabilityState::Unsupported
    };

    WifiConcurrencyCapabilities {
        vendor,
        vendor_id,
        device_id,
        bus_type,
        driver_version: identity.driver_version,
        os_version: None,
        adapter_fingerprint,
        sta_go,
        // Windows 公共 WinRT/wlanapi 未提供不切主网的独立 Legacy P2P GC 入组能力。
        sta_gc: CapabilityState::Unsupported,
        // 仅记录系统 Dual-STA 同步连接能力，绝不假定可直接用于任意关联手机 GO。
        dual_sta,
        same_channel,
        // 免提权用户态无法读取底层 WDI 并发信道 TLV，保持 Unknown 由运行期观测确认。
        multi_channel: CapabilityState::Unknown,
        bands,
        max_concurrent_channels: None,
    }
}

/// 通过免提权 `cfgmgr32` 枚举在场网络适配器节点，按描述匹配目标主无线网卡。
fn query_adapter_pnp_identity(target_description: &str) -> PnpAdapterIdentity {
    let device_ids = enumerate_present_net_device_ids();
    if device_ids.is_empty() {
        return PnpAdapterIdentity::default();
    }

    let mut fallback: Option<PnpAdapterIdentity> = None;
    for instance_id in &device_ids {
        let Some(devinst) = locate_devnode(instance_id) else {
            continue;
        };
        let desc = read_devnode_string_property(devinst, &DEVPKEY_Device_DeviceDesc)
            .or_else(|| read_devnode_registry_string(devinst, CM_DRP_DEVICEDESC))
            .unwrap_or_default();
        let friendly = read_devnode_string_property(devinst, &DEVPKEY_Device_FriendlyName)
            .or_else(|| read_devnode_registry_string(devinst, CM_DRP_FRIENDLYNAME))
            .unwrap_or_default();

        match match_adapter_description(target_description, &desc, &friendly) {
            MatchStrength::Exact => {
                return read_identity_for_devnode(devinst);
            }
            MatchStrength::Fuzzy => {
                if fallback.is_none() {
                    fallback = Some(read_identity_for_devnode(devinst));
                }
            }
            MatchStrength::None => {}
        }
    }

    fallback.unwrap_or_default()
}

/// 读取指定设备节点的 `HardwareIds` 与 `DriverVersion`。
fn read_identity_for_devnode(devinst: u32) -> PnpAdapterIdentity {
    let hardware_ids = read_devnode_string_list_property(devinst, &DEVPKEY_Device_HardwareIds)
        .or_else(|| read_devnode_registry_multi_string(devinst, CM_DRP_HARDWAREID))
        .unwrap_or_default();
    let driver_version = read_devnode_string_property(devinst, &DEVPKEY_Device_DriverVersion)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    PnpAdapterIdentity {
        hardware_ids,
        driver_version,
    }
}

/// 枚举当前在场的全部网络适配器 PnP 设备实例 ID。
fn enumerate_present_net_device_ids() -> Vec<String> {
    let filter = HSTRING::from(GUID_DEVCLASS_NET);
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    // SAFETY: `&mut len` 与 `&filter` 均为有效栈变量，`CM_Get_Device_ID_List_SizeW` 为只读长度查询。
    let ret = unsafe { CM_Get_Device_ID_List_SizeW(&mut len, &filter, flags) };
    if ret != CR_SUCCESS || len == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `buffer` 已按上一步返回的 UTF-16 码元长度 `len` 分配且独占可写，`&filter` 在调用期间有效。
    let ret = unsafe { CM_Get_Device_ID_ListW(&filter, &mut buffer, flags) };
    if ret != CR_SUCCESS {
        return Vec::new();
    }
    parse_utf16_multi_sz(&buffer)
}

/// 按 PnP 实例 ID 定位设备节点句柄。
fn locate_devnode(instance_id: &str) -> Option<u32> {
    let id_wide = HSTRING::from(instance_id);
    let mut devinst = 0u32;
    // SAFETY: `&mut devinst` 与 `&id_wide` 均为有效栈变量，查询不转移任何堆内存所有权。
    let ret = unsafe { CM_Locate_DevNodeW(&mut devinst, &id_wide, CM_LOCATE_DEVNODE_NORMAL) };
    (ret == CR_SUCCESS && devinst != 0).then_some(devinst)
}

/// 通过 `CM_Get_DevNode_PropertyW` 读取单字符串属性。
fn read_devnode_string_property(devinst: u32, key: &DEVPROPKEY) -> Option<String> {
    let bytes = read_devnode_property_bytes(devinst, key)?;
    let words = bytes_to_u16_vec(&bytes);
    let text = parse_utf16_sz(&words);
    (!text.is_empty()).then_some(text)
}

/// 通过 `CM_Get_DevNode_PropertyW` 读取 `MULTI_SZ` 字符串列表属性。
fn read_devnode_string_list_property(devinst: u32, key: &DEVPROPKEY) -> Option<Vec<String>> {
    let bytes = read_devnode_property_bytes(devinst, key)?;
    let words = bytes_to_u16_vec(&bytes);
    let list = parse_utf16_multi_sz(&words);
    (!list.is_empty()).then_some(list)
}

/// 两段式调用 `CM_Get_DevNode_PropertyW` 获取原始属性字节缓冲区。
fn read_devnode_property_bytes(devinst: u32, key: &DEVPROPKEY) -> Option<Vec<u8>> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut size = 0u32;
    // SAFETY: 首段查询仅传入 `None` 缓冲区探测所需字节数，`prop_type` 与 `size` 为有效栈变量输出指针。
    let first =
        unsafe { CM_Get_DevNode_PropertyW(devinst, key, &mut prop_type, None, &mut size, 0) };
    if (first != CR_BUFFER_SMALL && first != CR_SUCCESS) || size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: `buffer` 已按 `size` 字节分配且独占可写，长度与传入的 `&mut size` 严格一致。
    let second = unsafe {
        CM_Get_DevNode_PropertyW(
            devinst,
            key,
            &mut prop_type,
            Some(buffer.as_mut_ptr()),
            &mut size,
            0,
        )
    };
    if second != CR_SUCCESS {
        return None;
    }
    buffer.truncate(size as usize);
    Some(buffer)
}

/// 通过 `CM_Get_DevNode_Registry_PropertyW` 读取单字符串注册表属性（作为降级路径）。
fn read_devnode_registry_string(devinst: u32, property: u32) -> Option<String> {
    let bytes = read_devnode_registry_bytes(devinst, property)?;
    let words = bytes_to_u16_vec(&bytes);
    let text = parse_utf16_sz(&words);
    (!text.is_empty()).then_some(text)
}

/// 通过 `CM_Get_DevNode_Registry_PropertyW` 读取 `REG_MULTI_SZ` 列表（作为降级路径）。
fn read_devnode_registry_multi_string(devinst: u32, property: u32) -> Option<Vec<String>> {
    let bytes = read_devnode_registry_bytes(devinst, property)?;
    let words = bytes_to_u16_vec(&bytes);
    let list = parse_utf16_multi_sz(&words);
    (!list.is_empty()).then_some(list)
}

/// 两段式调用 `CM_Get_DevNode_Registry_PropertyW` 读取设备节点注册表属性字节。
fn read_devnode_registry_bytes(devinst: u32, property: u32) -> Option<Vec<u8>> {
    let mut size = 0u32;
    // SAFETY: 首段查询传入 `None` 缓冲区仅探测所需字节长度，`&mut size` 为有效栈变量输出指针。
    let first = unsafe {
        CM_Get_DevNode_Registry_PropertyW(devinst, property, None, None, &mut size, 0)
    };
    if (first != CR_BUFFER_SMALL && first != CR_SUCCESS) || size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: `buffer` 已按 `size` 字节分配且独占可写，指针与传入的 `&mut size` 严格匹配。
    let second = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            devinst,
            property,
            None,
            Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
            &mut size,
            0,
        )
    };
    if second != CR_SUCCESS {
        return None;
    }
    buffer.truncate(size as usize);
    Some(buffer)
}

/// 只查询与能力画像指纹对应的接口，避免重新选卡时将其他网卡能力写入此画像。
fn query_wlan_hardware_traits(interface_guid: &str) -> (CapabilityState, Vec<WifiBand>) {
    let Ok(handle) = native::open_handle() else {
        return (CapabilityState::Unknown, Vec::new());
    };
    let result = (|| {
        let interfaces = native::enumerate_interfaces(handle).ok()?;
        let iface = interfaces
            .iter()
            .find(|iface| iface.ready && native::guid_to_string(&iface.guid) == interface_guid)?;
        let dual_sta = query_dual_sta_capability(handle, &iface.guid);
        // 能力画像也由后台诊断刷新，只读驱动声明，不能为补充频段查询含位置数据的 BSS 列表。
        let bands = query_interface_bands(handle, &iface.guid);
        Some((dual_sta, bands))
    })();
    // SAFETY: `handle` 由本函数通过 `native::open_handle()` 打开并独占，所有查询已结束，此处仅关闭一次。
    unsafe {
        let _ = WlanCloseHandle(handle, None);
    }
    result.unwrap_or((CapabilityState::Unknown, Vec::new()))
}

/// 查询 Windows 11 `wlan_intf_opcode_secondary_sta_synchronized_connections` 能力。
///
/// 仅记录到 `dual_sta` 字段，不代表可直接用于任意关联手机 GO。
fn query_dual_sta_capability(handle: HANDLE, guid: &GUID) -> CapabilityState {
    let mut size = 0u32;
    let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在调用期间有效，`size` 与 `data` 为有效输出指针；非空 `data` 均在下方通过 `WlanFreeMemory` 释放。
    let code = unsafe {
        WlanQueryInterface(
            handle,
            guid,
            wlan_intf_opcode_secondary_sta_synchronized_connections,
            None,
            &mut size,
            &mut data,
            None,
        )
    };
    if code == ERROR_SUCCESS.0 && !data.is_null() && size >= 4 {
        // SAFETY: 已确认 `WlanQueryInterface` 成功、`data` 非空且 `size >= 4`，该操作码返回 `BOOL`/`u32` 值。
        let supported = unsafe { *(data as *const u32) } != 0;
        // SAFETY: `data` 由本次 `WlanQueryInterface` 分配，读取完成后仅释放一次。
        unsafe { WlanFreeMemory(data) };
        if supported {
            CapabilityState::Advertised
        } else {
            CapabilityState::Unsupported
        }
    } else {
        if !data.is_null() {
            // SAFETY: `data` 由 `WlanQueryInterface` 分配且非空，异常路径同样需释放一次防泄漏。
            unsafe { WlanFreeMemory(data) };
        }
        if code == ERROR_NOT_SUPPORTED.0 {
            CapabilityState::Unsupported
        } else {
            CapabilityState::Unknown
        }
    }
}

/// 根据网卡描述判断是否明确标识支持 6 GHz（用于识别仅上报 `dot11_phy_type_he` 的 Wi-Fi 6E 网卡）。
fn description_indicates_6ghz(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    if lower.contains("wi-fi 6e")
        || lower.contains("wifi 6e")
        || lower.contains("wi-fi 7")
        || lower.contains("wifi 7")
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == "6e")
}

/// 判断指定无线接口是否支持 6 GHz，用于旧版信道号降级路径对重叠信道做防歧义过滤。
///
/// 除直接声明 `dot11_phy_type_eht`（Wi-Fi 7）外，若网卡声明 `dot11_phy_type_he` 且描述表明为
/// Wi-Fi 6E / 7，同样视为支持 6 GHz。
pub(super) fn interface_supports_6ghz(handle: HANDLE, guid: &GUID, description: &str) -> bool {
    let mut cap_ptr: *mut WLAN_INTERFACE_CAPABILITY = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在同步调用期间有效，`&mut cap_ptr` 为有效输出指针；非空结果由下方 `WlanFreeMemory` 释放。
    let code = unsafe { WlanGetInterfaceCapability(handle, guid, None, &mut cap_ptr) };
    if code != ERROR_SUCCESS.0 || cap_ptr.is_null() {
        if !cap_ptr.is_null() {
            // SAFETY: `cap_ptr` 由 `WlanGetInterfaceCapability` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(cap_ptr as *const core::ffi::c_void) };
        }
        return false;
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `cap_ptr` 非空，指向有效对齐的 `WLAN_INTERFACE_CAPABILITY`。
    let cap = unsafe { &*cap_ptr };
    let count = (cap.dwNumberOfSupportedPhys as usize).min(cap.dot11PhyTypes.len());
    let mut has_he = false;
    let mut has_eht = false;
    for phy in &cap.dot11PhyTypes[..count] {
        if *phy == dot11_phy_type_eht {
            has_eht = true;
        } else if *phy == dot11_phy_type_he {
            has_he = true;
        }
    }
    // SAFETY: `cap_ptr` 由本次 `WlanGetInterfaceCapability` 分配，此前对 `cap` 的借用已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(cap_ptr as *const core::ffi::c_void) };
    has_eht || (has_he && description_indicates_6ghz(description))
}

/// 通过 `WlanGetInterfaceCapability` 推导接口支持的无线频段。
fn query_interface_bands(handle: HANDLE, guid: &GUID) -> Vec<WifiBand> {
    let mut cap_ptr: *mut WLAN_INTERFACE_CAPABILITY = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在调用期间有效，`&mut cap_ptr` 为有效输出指针；非空结果由下方 `WlanFreeMemory` 释放。
    let code = unsafe { WlanGetInterfaceCapability(handle, guid, None, &mut cap_ptr) };
    if code != ERROR_SUCCESS.0 || cap_ptr.is_null() {
        if !cap_ptr.is_null() {
            // SAFETY: `cap_ptr` 由 `WlanGetInterfaceCapability` 分配且非空，失败路径释放一次防泄漏。
            unsafe { WlanFreeMemory(cap_ptr as *const core::ffi::c_void) };
        }
        return Vec::new();
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `cap_ptr` 非空，指向有效对齐的 `WLAN_INTERFACE_CAPABILITY`。
    let cap = unsafe { &*cap_ptr };
    let count = (cap.dwNumberOfSupportedPhys as usize).min(cap.dot11PhyTypes.len());
    let mut has_24 = false;
    let mut has_5 = false;
    let mut has_6 = false;
    for phy in &cap.dot11PhyTypes[..count] {
        match *phy {
            p if p == dot11_phy_type_dsss
                || p == dot11_phy_type_hrdsss
                || p == dot11_phy_type_erp
                || p == dot11_phy_type_ht =>
            {
                has_24 = true;
            }
            p if p == dot11_phy_type_ofdm
                || p == dot11_phy_type_vht
                || p == dot11_phy_type_he =>
            {
                has_5 = true;
            }
            p if p == dot11_phy_type_eht => {
                has_5 = true;
                has_6 = true;
            }
            _ => {}
        }
    }
    // SAFETY: `cap_ptr` 由本次 `WlanGetInterfaceCapability` 分配，此前对 `cap` 的借用已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(cap_ptr as *const core::ffi::c_void) };

    let mut bands = Vec::new();
    if has_24 {
        bands.push(WifiBand::Band24Ghz);
    }
    if has_5 {
        bands.push(WifiBand::Band5Ghz);
    }
    if has_6 {
        bands.push(WifiBand::Band6Ghz);
    }
    bands
}

/// 设备描述与目标 WLAN 网卡描述的匹配强度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchStrength {
    None,
    Fuzzy,
    Exact,
}

/// 比较 PnP 节点的 `DeviceDesc` / `FriendlyName` 与 `WlanEnumInterfaces` 的接口描述。
fn match_adapter_description(target: &str, device_desc: &str, friendly_name: &str) -> MatchStrength {
    let target = target.trim();
    if target.is_empty() {
        return MatchStrength::None;
    }
    let target_lower = target.to_ascii_lowercase();
    for candidate in [friendly_name.trim(), device_desc.trim()] {
        if candidate.is_empty() {
            continue;
        }
        let lower = candidate.to_ascii_lowercase();
        if lower == target_lower {
            return MatchStrength::Exact;
        }
    }
    for candidate in [friendly_name.trim(), device_desc.trim()] {
        if candidate.is_empty() {
            continue;
        }
        let lower = candidate.to_ascii_lowercase();
        if target_lower.contains(&lower) || lower.contains(&target_lower) {
            return MatchStrength::Fuzzy;
        }
    }
    MatchStrength::None
}

/// 将小端字节切片按 2 字节解码为 UTF-16 码元序列。
fn bytes_to_u16_vec(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

/// 解析以单个 NUL 结尾的 UTF-16 字符串。
fn parse_utf16_sz(words: &[u16]) -> String {
    let end = words.iter().position(|&w| w == 0).unwrap_or(words.len());
    String::from_utf16_lossy(&words[..end])
}

/// 解析以双 NUL 结尾的 Windows `REG_MULTI_SZ` / `DEVPROP_TYPE_STRING_LIST` 缓冲区。
fn parse_utf16_multi_sz(words: &[u16]) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0usize;
    while start < words.len() {
        if words[start] == 0 {
            break;
        }
        let rel_end = words[start..]
            .iter()
            .position(|&w| w == 0)
            .unwrap_or(words.len() - start);
        let item = String::from_utf16_lossy(&words[start..start + rel_end]);
        if !item.is_empty() {
            result.push(item);
        }
        start += rel_end + 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::wifi_p2p::{WifiBusType, WifiVendor};

    #[test]
    fn parse_utf16_multi_sz_splits_double_nul_list() {
        let mut buf: Vec<u16> = "PCI\\VEN_8086&DEV_2725".encode_utf16().collect();
        buf.push(0);
        buf.extend("PCI\\VEN_8086&DEV_2725&REV_1A".encode_utf16());
        buf.push(0);
        buf.push(0);
        buf.extend("IGNORED_TAIL".encode_utf16());

        let parsed = parse_utf16_multi_sz(&buf);
        assert_eq!(
            parsed,
            vec![
                "PCI\\VEN_8086&DEV_2725".to_owned(),
                "PCI\\VEN_8086&DEV_2725&REV_1A".to_owned(),
            ]
        );
        let (vendor, vid, did, bus) = parse_windows_pnp_hardware_ids(&parsed);
        assert_eq!(vendor, WifiVendor::Intel);
        assert_eq!(vid, Some(0x8086));
        assert_eq!(did, Some(0x2725));
        assert_eq!(bus, WifiBusType::Pcie);
    }

    #[test]
    fn match_adapter_description_prefers_exact_then_fuzzy() {
        assert_eq!(
            match_adapter_description("Example Wi-Fi 6 Adapter", "Example Wi-Fi 6 Adapter", ""),
            MatchStrength::Exact
        );
        assert_eq!(
            match_adapter_description(
                "Example Wi-Fi 6 Adapter #2",
                "Example Wi-Fi 6 Adapter",
                ""
            ),
            MatchStrength::Fuzzy
        );
        assert_eq!(
            match_adapter_description("Example Wi-Fi 6 Adapter", "Ethernet Controller", ""),
            MatchStrength::None
        );
    }

    #[test]
    fn description_indicates_6ghz_matches_wifi_6e_and_7_tokens() {
        assert!(description_indicates_6ghz("Example Wi-Fi 6E Wireless Adapter"));
        assert!(description_indicates_6ghz("Example WiFi 6E NIC"));
        assert!(description_indicates_6ghz("Example Wi-Fi 7 Adapter"));
        assert!(description_indicates_6ghz("Example WiFi 7 Card"));
        assert!(description_indicates_6ghz("Example Wireless (6E) Adapter"));
        assert!(!description_indicates_6ghz("Example Wi-Fi 6 Adapter"));
        assert!(!description_indicates_6ghz("Example 6E200 Legacy Adapter"));
        assert!(!description_indicates_6ghz("Example Ethernet Controller"));
    }
}
