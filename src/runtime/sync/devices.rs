//! 设备发现过滤、序列化、BLE/WLAN 端点缓存持久化及 D2D 会话密钥查询。

use crate::runtime::Runtime;
use crate::continuity::discovery::endpoint_cache::{device_id_key, same_device_id, load_account_endpoints, automatic_cached_type};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

mod connection;

pub(crate) fn filter_visible_discovered_devices(
    devices: Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice>,
    local_device_id: Option<&str>,
    expected_account_hash: Option<[u8; 2]>,
) -> Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice> {
    let Some(expected_account_hash) = expected_account_hash else {
        return Vec::new();
    };
    let local_id = local_device_id.and_then(device_id_key);
    let mut unique =
        BTreeMap::<String, crate::continuity::discovery::mdns::DiscoveredXiaomiDevice>::new();

    for device in devices {
        if !device.matches_account_hash(expected_account_hash) {
            continue;
        }
        let Some(device_id) = device_id_key(&device.device_id) else { continue; };
        if local_id.as_ref() == Some(&device_id) {
            continue;
        }
        if let Some(existing) = unique.get_mut(&device_id) {
                let mut addresses = BTreeSet::new();
                addresses.extend(existing.ip_addresses.iter().cloned());
                addresses.extend(device.ip_addresses.iter().cloned());
                existing.ip_addresses = addresses.into_iter().collect();
                existing.observed_at_ms = existing.observed_at_ms.max(device.observed_at_ms);
                if existing.model_name.is_empty() && !device.model_name.is_empty() {
                    existing.model_name = device.model_name.clone();
                }
                if existing.market_name.is_empty() && !device.market_name.is_empty() {
                    existing.market_name = device.market_name.clone();
                }

                // 同一设备的 mDNS 元数据可以补全 BLE 发现，但不得改写身份。
                if existing.protocol == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
                    && device.protocol != crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
                {
                    if !device.device_name.is_empty() && device.name_source != "instance" {
                        existing.device_name = device.device_name;
                        existing.name_source = device.name_source;
                    }
                    if device.device_type != "xiaomi_unknown" {
                        existing.device_type = device.device_type;
                    }
                    existing.hostname = device.hostname;
                    existing.discovery_port = device.discovery_port;
                    existing.kcp_port = device.kcp_port.or(existing.kcp_port);
                    if device.kcp_endpoint_source.is_some() {
                        existing.kcp_endpoint_source = device.kcp_endpoint_source;
                    }
                    existing.protocol = device.protocol;
                    existing.transport = "wlan + ble".to_string();
                    existing.medium_type = Some(256 | 2);
                } else if device.protocol
                    == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
                    && existing.has_wlan()
                {
                    if (existing.device_type.is_empty() || existing.device_type == "xiaomi_unknown")
                        && device.device_type != "xiaomi_unknown"
                    {
                        existing.device_type = device.device_type;
                    }
                    if existing.kcp_port.is_none() {
                        existing.kcp_port = device.kcp_port;
                        existing.kcp_endpoint_source = device.kcp_endpoint_source;
                    }
                    existing.transport = "wlan + ble".to_string();
                    existing.medium_type = Some(256 | 2);
                }
        } else {
            unique.insert(device_id, device);
        }
    }
    unique.into_values().collect()
}

/// 显式目标优先按 ID 定位，兼容旧的名称/IP 输入，但不允许歧义匹配。
pub(crate) fn resolve_visible_device<'a>(devices: &'a [crate::continuity::discovery::mdns::DiscoveredXiaomiDevice], target: &str) -> anyhow::Result<Option<&'a crate::continuity::discovery::mdns::DiscoveredXiaomiDevice>> {
    let target = target.trim();
    if target.is_empty() { return Ok(None); }
    if let Some(device) = devices.iter().find(|device| same_device_id(&device.device_id, target)) { return Ok(Some(device)); }
    let mut matches = devices.iter().filter(|device| device.device_name.eq_ignore_ascii_case(target) || device.ip_addresses.iter().any(|ip| ip == target));
    let first = matches.next();
    if matches.next().is_some() { anyhow::bail!("目标设备存在重名或地址歧义，请指定设备 ID"); }
    Ok(first)
}

/// API 预览与真实互传使用同一默认选择策略；只有手机和平板可被自动选中。
pub(crate) fn select_mishare_target<'a>(devices: &'a [crate::continuity::discovery::mdns::DiscoveredXiaomiDevice], target: &str) -> anyhow::Result<Option<&'a crate::continuity::discovery::mdns::DiscoveredXiaomiDevice>> {
    if !target.trim().is_empty() { return resolve_visible_device(devices, target); }
    Ok(default_automatic_device(devices))
}

pub(crate) fn default_automatic_device(devices: &[crate::continuity::discovery::mdns::DiscoveredXiaomiDevice]) -> Option<&crate::continuity::discovery::mdns::DiscoveredXiaomiDevice> {
    let eligible = || devices.iter().filter(|device| device.device_kind().is_xiaomi_mobile());
    eligible().find(|device| !device.ip_addresses.is_empty() && device.kcp_port.is_some())
        .or_else(|| eligible().find(|device| device.sync_capable || device.has_ble() || device.has_wlan()))
}

#[cfg(test)]
mod device_selection_tests {
    use super::*;
    use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;

    fn fixture(id: [u8; 4], kind: u8) -> DiscoveredXiaomiDevice {
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(id, [5, 6], "示例设备", &[]);
        bytes[2] = kind;
        let mut adv = interconnect_core::sdk::ble::XiaomiBleAdvertisement::parse_fcc0(interconnect_core::driver_api::BleAddress::default(), None, &bytes).unwrap();
        adv.name = Some("同名设备".into());
        DiscoveredXiaomiDevice::from_ble_advertisement(&adv).unwrap()
    }

    #[test]
    fn identical_display_names_do_not_merge_or_select_ambiguous_peers() {
        let phone = fixture([1, 2, 3, 4], 1);
        let mut pc = fixture([4, 3, 2, 1], 4);
        pc.ip_addresses = vec!["192.0.2.1".into()];
        pc.kcp_port = Some(1234);
        let visible = filter_visible_discovered_devices(vec![pc.clone(), phone.clone()], None, Some([5, 6]));
        assert_eq!(visible.len(), 2);
        assert!(resolve_visible_device(&visible, "同名设备").is_err());
        assert_eq!(select_mishare_target(&visible, "").unwrap().unwrap().device_id, phone.device_id);
        assert_eq!(select_mishare_target(&visible, &pc.device_id).unwrap().unwrap().device_id, pc.device_id);
        assert!(default_automatic_device(&[pc]).is_none());
    }
}

/// 对外与 UI 共用的强类型已发现设备快照。
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct DiscoveredDeviceSnapshot {
    pub device_id: String,
    pub device_name: String,
    pub name: String,
    pub name_source: String,
    pub device_type: String,
    pub model: String,
    pub model_name: String,
    pub market_name: String,
    pub image_url: String,
    pub detail_image_url: String,
    pub full_image_url: String,
    pub image_path: String,
    pub ip: String,
    pub ip_addresses: Vec<String>,
    pub hostname: String,
    pub discovery_port: u16,
    pub port: u16,
    pub kcp_port: Option<u16>,
    pub kcp_endpoint_source: Option<String>,
    pub service: String,
    pub service_fullname: String,
    pub protocol: crate::continuity::discovery::mdns::DiscoveryProtocol,
    pub transport: String,
    pub medium_type: Option<u32>,
    pub wifi_channel: Option<u16>,
    pub advertised_at_ms: Option<i64>,
    pub observed_at_ms: i64,
    pub app_data_len: Option<usize>,
    pub app_data_sha256: Option<String>,
    pub trust_state: crate::continuity::discovery::mdns::TrustState,
    pub connection_state: crate::continuity::discovery::mdns::ConnectionState,
    pub sync_capable: bool,
    pub screen_state: Option<i32>,
    pub lyra_version: String,
    pub ssid: String,
    pub capabilities: Vec<String>,
}

/// 组装强类型的已发现设备列表（合并缓存元数据、图像模型信息与实时能力）。
pub(crate) fn discovered_device_snapshots(
    devices: &[crate::continuity::discovery::mdns::DiscoveredXiaomiDevice],
    data_dir: &Path,
    account_uid: Option<&str>,
    device_images: &crate::host::device_image_cache::DeviceImageCache,
) -> Vec<DiscoveredDeviceSnapshot> {
    let persisted_meta = load_account_endpoints(data_dir, account_uid).unwrap_or_default();
    devices
        .iter()
        .map(|device| {
            let meta = device_id_key(&device.device_id).and_then(|id| persisted_meta.get(&id));
            let screen_state = meta
                .and_then(|m| m.get("screen_state"))
                .and_then(serde_json::Value::as_i64)
                .map(|v| v as i32);
            let lyra_version = meta
                .and_then(|m| m.get("lyra_version"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let ssid = meta
                .and_then(|m| m.get("ssid"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let capabilities: Vec<String> = meta
                .and_then(|m| m.get("capabilities"))
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let cached_img = device_images.lookup(
                &device.model_name,
                &device.market_name,
                &device.device_name,
            );
            let resolved_model = if !device.model_name.is_empty() {
                device.model_name.clone()
            } else {
                cached_img
                    .as_ref()
                    .map(|c| c.model_code.clone())
                    .unwrap_or_default()
            };
            let resolved_market = if !device.market_name.is_empty() {
                device.market_name.clone()
            } else {
                cached_img
                    .as_ref()
                    .map(|c| c.market_name.clone())
                    .unwrap_or_default()
            };
            DiscoveredDeviceSnapshot {
                device_id: device.device_id.clone(),
                device_name: device.device_name.clone(),
                name: device.device_name.clone(),
                name_source: device.name_source.clone(),
                device_type: device.device_type.clone(),
                model: resolved_model.clone(),
                model_name: resolved_model,
                market_name: resolved_market,
                image_url: cached_img
                    .as_ref()
                    .map(|c| c.list_image_url.clone())
                    .unwrap_or_default(),
                detail_image_url: cached_img
                    .as_ref()
                    .map(|c| c.detail_image_url.clone())
                    .unwrap_or_default(),
                full_image_url: cached_img
                    .as_ref()
                    .map(|c| c.full_image_url.clone())
                    .unwrap_or_default(),
                image_path: cached_img
                    .as_ref()
                    .map(|c| c.local_image_path.clone())
                    .unwrap_or_default(),
                ip: device.ip_addresses.first().cloned().unwrap_or_default(),
                ip_addresses: device.ip_addresses.clone(),
                hostname: device.hostname.clone(),
                discovery_port: device.discovery_port,
                port: device.discovery_port,
                kcp_port: device.kcp_port,
                kcp_endpoint_source: device.kcp_endpoint_source.clone(),
                service: device.service_type.clone(),
                service_fullname: device.service_fullname.clone(),
                protocol: device.protocol,
                transport: device.transport.clone(),
                medium_type: device.medium_type,
                wifi_channel: device.wifi_channel,
                advertised_at_ms: device.advertised_at_ms,
                observed_at_ms: device.observed_at_ms,
                app_data_len: device.app_data_len,
                app_data_sha256: device.app_data_sha256.clone(),
                trust_state: device.trust_state,
                connection_state: device.connection_state,
                sync_capable: device.sync_capable,
                screen_state,
                lyra_version,
                ssid,
                capabilities,
            }
        })
        .collect()
}

impl Runtime {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_peer_device_metadata(
        &self,
        device_id: &str,
        device_name: &str,
        model_name: &str,
        market_name: &str,
        screen_state: Option<i32>,
        lyra_version: &str,
        ssid: &str,
        capabilities: &[String],
    ) {
        let id_upper = device_id.trim().to_ascii_uppercase();
        if id_upper.is_empty() {
            return;
        }
        if let Ok(guard) = self.transport.discovery.lock() {
            if let Some(disc) = guard.as_ref() {
                disc.update_device_metadata(&id_upper, device_name, model_name, market_name);
            }
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let account_uid = self.current_credential().map(|cred| cred.user_id);
        let _ = crate::continuity::discovery::endpoint_cache::upsert_endpoint_entry(
            &self.config.data_dir,
            account_uid.as_deref(),
            &id_upper,
            |obj| {
                obj.insert("updated_at_ms".to_string(), serde_json::Value::from(now_ms));
                if !device_name.trim().is_empty() {
                    obj.insert(
                        "device_name".to_string(),
                        serde_json::Value::String(device_name.trim().to_string()),
                    );
                }
                if !model_name.trim().is_empty() && !crate::paths::is_generic_pc_name(model_name) {
                    obj.insert(
                        "model_name".to_string(),
                        serde_json::Value::String(model_name.trim().to_string()),
                    );
                }
                if !market_name.trim().is_empty() && !crate::paths::is_generic_pc_name(market_name) {
                    obj.insert(
                        "market_name".to_string(),
                        serde_json::Value::String(market_name.trim().to_string()),
                    );
                }
                if let Some(sc) = screen_state {
                    obj.insert("screen_state".to_string(), serde_json::Value::from(sc));
                }
                if !lyra_version.trim().is_empty() {
                    obj.insert(
                        "lyra_version".to_string(),
                        serde_json::Value::String(lyra_version.trim().to_string()),
                    );
                }
                if !ssid.trim().is_empty() {
                    obj.insert(
                        "ssid".to_string(),
                        serde_json::Value::String(ssid.trim().to_string()),
                    );
                }
                if !capabilities.is_empty() {
                    obj.insert(
                        "capabilities".to_string(),
                        serde_json::json!(capabilities),
                    );
                }
            },
        );
        self.device_images.request(
            model_name,
            market_name,
            device_name,
        );
    }

    pub(crate) fn current_visible_discovered_devices(
        self: &Arc<Self>,
    ) -> Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice> {
        if !self.cross_device_flow_enabled()
            || !self
                .transport
                .service_requested
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Vec::new();
        }
        let account_generation = self.account_session_generation();
        let devices = self
            .transport
            .discovery
            .lock()
            .unwrap()
            .as_ref()
            .map(|disc| disc.get_discovered())
            .unwrap_or_default();
        let same_account_hash = *self
            .account
            .same_account_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let devices = filter_visible_discovered_devices(
            devices,
            self.local_lyra_device_id.as_deref(),
            same_account_hash,
        );
        let Some(account) = self.current_credential().filter(|_| same_account_hash.is_some()) else {
            return Vec::new();
        };
        let connected = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .clone();
        let ble_authenticated = self.authenticated_ble_device_ids();
        let persisted_meta = load_account_endpoints(&self.config.data_dir, Some(&account.user_id)).unwrap_or_default();
        let devices = connection::assemble_visible_devices(
            devices,
            self.local_lyra_device_id.as_deref(),
            same_account_hash,
            &persisted_meta,
            &connected,
            &ble_authenticated,
            is_same_lan_subnet,
        );
        if self.account_session_generation() == account_generation { devices } else { Vec::new() }
    }

    /// 面向后台连接与未指定目标的业务，和完整的可见设备列表分开。
    pub(crate) fn automatic_discovered_devices(self: &Arc<Self>) -> Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice> {
        self.current_visible_discovered_devices().into_iter().filter(|device| device.supports_automatic_session()).collect()
    }

}

pub(crate) use crate::continuity::discovery::lan_ip::is_same_lan_subnet;

/// 后台连接只承认当前账号的已认证广播密钥记录，不能沿用其他账号或未知类型记录。
pub(crate) fn peer_did_for_short_id_in_account(
    data_dir: &Path,
    short_id: &str,
    account_uid: &str,
) -> Option<String> {
    let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(data_dir);
    crate::continuity::auth::adv_key_store::AdvKeyStore::find_peer_did_for_short_id(
        &paths.adv_keys,
        short_id,
        Some(account_uid),
    )
}

/// 获取指定对端 DID 最新保存的 D2D 会话密钥。
pub(crate) fn load_peer_d2d_key(data_dir: &Path, peer_did: &str) -> Option<([u8; 32], u32)> {
    let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(data_dir);
    crate::continuity::auth::d2d_store::D2dKeyStore::load_newest_for_peer(&paths.d2d_keys, peer_did)
}

pub(crate) fn select_freshest_d2d(
    live: Option<([u8; 32], u32)>,
    disk: Option<([u8; 32], u32)>,
) -> Option<([u8; 32], u32)> {
    match (live, disk) {
        (Some(live), Some(disk)) => {
            // 同连接轮次新协商的内存密钥索引更大时优先使用内存态，避免被旧落盘密钥覆盖。
            if live.1 > disk.1 {
                Some(live)
            } else {
                Some(disk)
            }
        }
        (Some(live), None) => Some(live),
        (None, Some(disk)) => Some(disk),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::select_freshest_d2d;

    #[test]
    fn select_freshest_d2d_prefers_higher_key_index_and_handles_absent_sides() {
        let older = ([0x11; 32], 3);
        let newer = ([0x22; 32], 7);
        assert_eq!(select_freshest_d2d(Some(newer), Some(older)), Some(newer));
        assert_eq!(select_freshest_d2d(Some(older), Some(newer)), Some(newer));
        assert_eq!(select_freshest_d2d(Some(older), Some(([0x33; 32], 3))), Some(([0x33; 32], 3)));
        assert_eq!(select_freshest_d2d(Some(newer), None), Some(newer));
        assert_eq!(select_freshest_d2d(None, Some(older)), Some(older));
        assert_eq!(select_freshest_d2d(None, None), None);
    }
}

pub(crate) fn save_peer_d2d_key(
    data_dir: &Path,
    peer_did: &str,
    key: [u8; 32],
    peer_key_index: u32,
    local_key_index: Option<u32>,
) {
    let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(data_dir);
    let _ = crate::continuity::auth::d2d_store::D2dKeyStore::update_peer_key(
        &paths.d2d_keys,
        peer_did,
        key,
        peer_key_index,
        local_key_index,
    );
}

pub(crate) fn fallback_persisted_kcp_addr(
    data_dir: &Path,
    device_id: &str,
    account_uid: Option<&str>,
) -> Option<std::net::SocketAddr> {
    let id_upper = device_id_key(device_id)?;
    let map = load_account_endpoints(data_dir, account_uid)?;
    let meta = map.get(&id_upper)?;
    automatic_cached_type(meta)?;
    let updated_at = meta.get("updated_at_ms")?.as_i64()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    if updated_at <= 0 || now.saturating_sub(updated_at) > 86_400_000 { return None; }
    let ip_str = meta
        .get("ip")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && is_same_lan_subnet(s))?;
    let port = meta
        .get("kcp_port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)?;
    let ip_addr = ip_str.parse::<std::net::IpAddr>().ok()?;
    Some(std::net::SocketAddr::new(ip_addr, port))
}

