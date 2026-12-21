//! Device discovery filtering, serialization, BLE/WLAN endpoint persistence, and D2D key lookup.

use crate::runtime::Runtime;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

mod connection;

/// 缓存端点用于补全发现信息的短期新鲜度（毫秒），不代表认证路由在线。
pub(crate) const WLAN_ENDPOINT_FRESHNESS_MS: i64 = 45_000;

pub(crate) fn filter_visible_discovered_devices(
    devices: Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice>,
    local_device_id: Option<&str>,
    local_device_name: &str,
    expected_account_hash: Option<[u8; 2]>,
) -> Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice> {
    let Some(expected_account_hash) = expected_account_hash else {
        return Vec::new();
    };
    let local_id = local_device_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let local_name = normalized_device_name(local_device_name);
    let mut unique =
        BTreeMap::<String, crate::continuity::discovery::mdns::DiscoveredXiaomiDevice>::new();

    for device in devices {
        if !device.matches_account_hash(expected_account_hash) {
            continue;
        }
        let device_id = device.device_id.trim();
        let is_local_id = local_id.is_some_and(|local| device_id.eq_ignore_ascii_case(local));
        let is_local_pc_name = device.device_type == "xiaomi_pc"
            && !local_name.is_empty()
            && normalized_device_name(&device.device_name) == local_name;
        if is_local_id || is_local_pc_name {
            continue;
        }

        let existing_key = unique.iter().find_map(|(k, d)| {
            let same_id = d.device_id.eq_ignore_ascii_case(device_id);
            let same_name = !device.device_name.is_empty()
                && !device.device_name.starts_with("Xiaomi Device")
                && !d.device_name.starts_with("Xiaomi Device")
                && normalized_device_name(&d.device_name)
                    == normalized_device_name(&device.device_name);
            if same_id || same_name {
                Some(k.clone())
            } else {
                None
            }
        });

        if let Some(key) = existing_key {
            if let Some(existing) = unique.get_mut(&key) {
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

                // Merge rich metadata from mDNS if existing was BLE-only
                if existing.protocol == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
                    && device.protocol != crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
                {
                    existing.device_id = device.device_id;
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
            }
        } else {
            let key = if device_id.is_empty() {
                format!("service:{}", device.service_fullname.to_ascii_lowercase())
            } else {
                format!("device:{}", device_id.to_ascii_uppercase())
            };
            unique.insert(key, device);
        }
    }
    unique.into_values().collect()
}

pub(crate) fn normalized_device_name(value: &str) -> String {
    value.trim().to_lowercase()
}

pub(crate) fn discovered_device_values(
    devices: &[crate::continuity::discovery::mdns::DiscoveredXiaomiDevice],
) -> Vec<serde_json::Value> {
    let data_dir = crate::paths::default_data_directory();
    let persisted_meta = std::fs::read(data_dir.join("xiaomi").join("ble-wlan-endpoints.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
        .unwrap_or_default();
    devices
        .iter()
        .map(|device| {
            let id_upper = device.device_id.trim().to_ascii_uppercase();
            let meta = persisted_meta.get(&id_upper);
            let screen_state = meta
                .and_then(|m| m.get("screen_state"))
                .and_then(serde_json::Value::as_i64)
                .map(|v| v as i32);
            let lyra_version = meta
                .and_then(|m| m.get("lyra_version"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let ssid = meta
                .and_then(|m| m.get("ssid"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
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
            let cached_img = crate::host::device_image_cache::resolve_or_fetch_device_model(
                &data_dir,
                &device.model_name,
                &device.market_name,
                &device.device_name,
                false,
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
            serde_json::json!({
                "device_id": device.device_id,
                "device_name": device.device_name,
                "name": device.device_name,
                "name_source": device.name_source,
                "device_type": device.device_type,
                "model": resolved_model,
                "model_name": resolved_model,
                "market_name": resolved_market,
                "image_url": cached_img.as_ref().map(|c| c.list_image_url.as_str()).unwrap_or(""),
                "detail_image_url": cached_img.as_ref().map(|c| c.detail_image_url.as_str()).unwrap_or(""),
                "full_image_url": cached_img.as_ref().map(|c| c.full_image_url.as_str()).unwrap_or(""),
                "image_path": cached_img.as_ref().map(|c| c.local_image_path.as_str()).unwrap_or(""),
                "ip": device.ip_addresses.first().cloned().unwrap_or_default(),
                "ip_addresses": device.ip_addresses,
                "hostname": device.hostname,
                "discovery_port": device.discovery_port,
                "port": device.discovery_port,
                "kcp_port": device.kcp_port,
                "kcp_endpoint_source": device.kcp_endpoint_source,
                "service": device.service_type,
                "service_fullname": device.service_fullname,
                "protocol": device.protocol,
                "transport": device.transport,
                "medium_type": device.medium_type,
                "wifi_channel": device.wifi_channel,
                "advertised_at_ms": device.advertised_at_ms,
                "observed_at_ms": device.observed_at_ms,
                "app_data_len": device.app_data_len,
                "app_data_sha256": device.app_data_sha256,
                "trust_state": device.trust_state,
                "connection_state": device.connection_state,
                "sync_capable": device.sync_capable,
                "screen_state": screen_state,
                "lyra_version": lyra_version,
                "ssid": ssid,
                "capabilities": capabilities,
            })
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
        let endpoints_path = self.config.data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
        let mut map = std::fs::read(&endpoints_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
            .unwrap_or_default();
        let entry = map
            .entry(id_upper.clone())
            .or_insert_with(|| serde_json::json!({ "device_id": id_upper }));
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        if let Some(obj) = entry.as_object_mut() {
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
        }
        if let Ok(bytes) = serde_json::to_vec(&map) {
            let _ = std::fs::write(&endpoints_path, bytes);
        }
        let _ = crate::host::device_image_cache::resolve_or_fetch_device_model(
            &self.config.data_dir,
            model_name,
            market_name,
            device_name,
            false,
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
        let devices = self
            .transport
            .discovery
            .lock()
            .unwrap()
            .as_ref()
            .map(crate::continuity::discovery::mdns::ContinuityDiscovery::get_discovered)
            .unwrap_or_default();
        let same_account_hash = *self
            .account
            .same_account_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut devices = filter_visible_discovered_devices(
            devices,
            self.local_lyra_device_id.as_deref(),
            &self.device_name(),
            same_account_hash,
        );
        let connected = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .clone();
        let ble_authenticated = self
            .transport
            .ble_authenticated_devices
            .lock()
            .unwrap()
            .clone();
        let persisted_meta = std::fs::read(
            self.config.data_dir.join("xiaomi").join("ble-wlan-endpoints.json"),
        )
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
        .unwrap_or_default();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let local_id_upper = self
            .local_lyra_device_id
            .as_deref()
            .unwrap_or("")
            .to_ascii_uppercase();
        for (meta_id, meta) in &persisted_meta {
            let id_upper = meta_id.to_ascii_uppercase();
            if id_upper.is_empty() || id_upper == local_id_upper {
                continue;
            }
            let saved_name = meta
                .get("device_name")
                .and_then(|v| v.as_str())
                .unwrap_or("Xiaomi Device");
            if let Some(existing_same_name) = devices.iter_mut().find(|d| {
                d.device_id.eq_ignore_ascii_case(&id_upper)
                    || (!saved_name.is_empty()
                        && !saved_name.starts_with("Xiaomi Device")
                        && !d.device_name.is_empty()
                        && !d.device_name.starts_with("Xiaomi Device")
                        && normalized_device_name(&d.device_name)
                            == normalized_device_name(saved_name))
            }) {
                if existing_same_name.device_id.len() != 8 && id_upper.len() == 8 {
                    existing_same_name.device_id = id_upper;
                }
                continue;
            }
            let updated_at = meta.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let is_fresh = now_ms.saturating_sub(updated_at) <= WLAN_ENDPOINT_FRESHNESS_MS;
            let has_same_subnet_wlan = meta
                .get("ip")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty() && is_same_lan_subnet(s))
                && meta
                    .get("kcp_port")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|p| p > 0)
                && now_ms.saturating_sub(updated_at) <= 86_400_000;
            if !is_fresh
                && !has_same_subnet_wlan
                && !connected.contains(&id_upper)
                && !ble_authenticated.contains(&id_upper)
            {
                continue;
            }
            let ip = meta
                .get("ip")
                .and_then(|v| v.as_str())
                .filter(|s| is_same_lan_subnet(s))
                .unwrap_or("");
            let kcp_port = if ip.is_empty() {
                None
            } else {
                meta.get("kcp_port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0)
            };
            let saved_model = meta
                .get("model_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let saved_market = meta
                .get("market_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            devices.push(crate::continuity::discovery::mdns::DiscoveredXiaomiDevice {
                device_id: id_upper.clone(),
                account_hash: same_account_hash,
                device_name: saved_name.to_string(),
                name_source: "ble_MessageCenter".to_string(),
                device_type: "phone".to_string(),
                model_name: saved_model.to_string(),
                market_name: saved_market.to_string(),
                ip_addresses: if ip.is_empty() {
                    Vec::new()
                } else {
                    vec![ip.to_string()]
                },
                hostname: format!("{id_upper}.ble.local."),
                discovery_port: 0,
                kcp_port,
                kcp_endpoint_source: Some("ble_MessageCenter".to_string()),
                service_type: "_xiaomi-ble._ble.local.".to_string(),
                service_fullname: format!("{id_upper}._xiaomi-ble._ble.local."),
                protocol: crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle,
                transport: if !ip.is_empty() && kcp_port.is_some() {
                    "wlan + ble".to_string()
                } else {
                    "ble".to_string()
                },
                medium_type: Some(if !ip.is_empty() && kcp_port.is_some() {
                    256 | 2
                } else {
                    2
                }),
                wifi_channel: None,
                advertised_at_ms: None,
                observed_at_ms: updated_at,
                app_data_len: None,
                app_data_sha256: None,
                trust_state: crate::continuity::discovery::mdns::TrustState::Authenticated,
                connection_state: crate::continuity::discovery::mdns::ConnectionState::Connected,
                sync_capable: true,
            });
        }
        for device in &mut devices {
            let id_upper = device.device_id.to_ascii_uppercase();
            if let Some(meta) = persisted_meta.get(&id_upper) {
                if (device.device_name.is_empty()
                    || device.device_name.starts_with("Xiaomi Device")
                    || device.name_source == "ble_advertisement")
                    && meta
                        .get("device_name")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                {
                    if let Some(saved_name) = meta.get("device_name").and_then(serde_json::Value::as_str) {
                        device.device_name = saved_name.to_string();
                    }
                }
                if device.model_name.is_empty() {
                    if let Some(saved_model) = meta.get("model_name").and_then(serde_json::Value::as_str) {
                        if !saved_model.is_empty() {
                            device.model_name = saved_model.to_string();
                        }
                    }
                }
                if device.market_name.is_empty() {
                    if let Some(saved_market) = meta.get("market_name").and_then(serde_json::Value::as_str) {
                        if !saved_market.is_empty() {
                            device.market_name = saved_market.to_string();
                        }
                    }
                }
                let updated_at = meta.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
                // 缓存只补全发现与重连线索，在线状态在后面按当前认证路由覆盖。
                let has_same_subnet_wlan = meta
                    .get("ip")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty() && is_same_lan_subnet(s))
                    && meta
                        .get("kcp_port")
                        .and_then(|v| v.as_u64())
                        .is_some_and(|p| p > 0)
                    && now_ms.saturating_sub(updated_at) <= 86_400_000;
                if now_ms.saturating_sub(updated_at) <= WLAN_ENDPOINT_FRESHNESS_MS
                    || has_same_subnet_wlan
                    || connected.contains(&id_upper)
                {
                    if let Some(ip) = meta
                        .get("ip")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty() && is_same_lan_subnet(s))
                    {
                        if !device.ip_addresses.iter().any(|existing| existing == ip) {
                            device.ip_addresses.push(ip.to_string());
                        }
                        if let Some(port) = meta
                            .get("kcp_port")
                            .and_then(|v| v.as_u64())
                            .and_then(|p| u16::try_from(p).ok())
                            .filter(|&p| p > 0)
                        {
                            if device.kcp_port.is_none() {
                                device.kcp_port = Some(port);
                            }
                        }
                    }
                }
            }
            device.ip_addresses.retain(|ip| is_same_lan_subnet(ip));
            let has_wlan_route = connected.contains(&id_upper);
            if !has_wlan_route {
                device.ip_addresses.clear();
                device.kcp_port = None;
            }
            let has_ble_route = ble_authenticated.contains(&id_upper);
            connection::apply_live_routes(device, has_wlan_route, has_ble_route);
        }
        // Drop unauthenticated 6-char legacy 0x038F smart-home / non-Lyra BLE advertisements
        // (e.g. TVs/speakers or transient RPA aliases) and run a final pass of deduplication
        // after persisted_meta name enrichment.
        devices.retain(|d| {
            let id_up = d.device_id.trim().to_ascii_uppercase();
            id_up.len() == 8
                || connected.contains(&id_up)
                || ble_authenticated.contains(&id_up)
                || persisted_meta.contains_key(&id_up)
        });
        let mut deduped: Vec<crate::continuity::discovery::mdns::DiscoveredXiaomiDevice> =
            Vec::with_capacity(devices.len());
        for dev in devices {
            let dev_name_norm = normalized_device_name(&dev.device_name);
            if let Some(existing) = deduped.iter_mut().find(|d| {
                d.device_id.eq_ignore_ascii_case(&dev.device_id)
                    || (!dev_name_norm.is_empty()
                        && !dev.device_name.starts_with("Xiaomi Device")
                        && !d.device_name.starts_with("Xiaomi Device")
                        && normalized_device_name(&d.device_name) == dev_name_norm)
            }) {
                let existing_in_meta =
                    persisted_meta.contains_key(&existing.device_id.to_ascii_uppercase());
                let new_in_meta = persisted_meta.contains_key(&dev.device_id.to_ascii_uppercase());
                if (!existing_in_meta && new_in_meta)
                    || (existing.device_id.len() != 8 && dev.device_id.len() == 8)
                {
                    *existing = dev;
                }
            } else {
                deduped.push(dev);
            }
        }
        deduped
    }

}

pub(crate) fn is_same_lan_subnet(ip: &str) -> bool {
    match (
        crate::continuity::discovery::lan_ip::preferred_lan_ipv4()
            .and_then(|s| s.parse::<std::net::Ipv4Addr>().ok()),
        ip.parse::<std::net::Ipv4Addr>().ok(),
    ) {
        (Some(local_ip), Some(peer_ip)) => local_ip.octets()[..3] == peer_ip.octets()[..3],
        _ => false,
    }
}

/// 把 BLE 通道上学到的对端 adv_key 写回 `<data>/xiaomi/adv-keys.json`。
///
/// 只更新已存在、且 `did` 匹配的记录（不新建条目）。返回值：`true` 表示记录已是最新
/// 或写入成功，`false` 表示没有匹配记录/读写失败。key 未变化时不重写文件。
pub(crate) fn persist_remote_adv_key(data_dir: &Path, did: &str, key: &[u8; 32]) -> bool {
    let path = data_dir.join("xiaomi").join("adv-keys.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return false;
    };
    let Ok(mut file) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let Some(records) = file.get_mut("remote_keys").and_then(|v| v.as_array_mut()) else {
        return false;
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(key);
    let mut matched = false;
    let mut changed = false;
    for record in records.iter_mut() {
        if record.get("did").and_then(serde_json::Value::as_str) != Some(did) {
            continue;
        }
        matched = true;
        let current = record
            .get("key_base64")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if current != encoded {
            if let Some(obj) = record.as_object_mut() {
                obj.insert(
                    "key_base64".to_string(),
                    serde_json::Value::String(encoded.clone()),
                );
                changed = true;
            }
        }
        break;
    }
    if !matched {
        return false;
    }
    if !changed {
        return true;
    }
    match serde_json::to_vec_pretty(&file) {
        Ok(encoded) => std::fs::write(&path, encoded).is_ok(),
        Err(_) => false,
    }
}

/// Map a four-byte BLE discovery id (e.g. `A1B2C3D4`) to the full peer DID
/// stored with the advertising keys.
pub(crate) fn peer_did_for_short_id(data_dir: &Path, short_id: &str) -> Option<String> {
    let content = std::fs::read_to_string(data_dir.join("xiaomi").join("adv-keys.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;
    for entry in value.get("remote_keys")?.as_array()? {
        let Some(did) = entry.get("did").and_then(|value| value.as_str()) else {
            continue;
        };
        let Ok(bytes) = URL_SAFE_NO_PAD.decode(did) else {
            continue;
        };
        if bytes.len() >= 4 {
            let candidate = format!(
                "{:02X}{:02X}{:02X}{:02X}",
                bytes[0], bytes[1], bytes[2], bytes[3]
            );
            if candidate.eq_ignore_ascii_case(short_id) {
                return Some(did.to_owned());
            }
        }
    }
    None
}

/// Newest stored D2D session key for a peer DID.
pub(crate) fn load_peer_d2d_key(data_dir: &Path, peer_did: &str) -> Option<([u8; 32], u32)> {
    let content = std::fs::read_to_string(data_dir.join("xiaomi").join("d2d-keys.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;
    let mut newest: Option<([u8; 32], u32, u64)> = None;
    for record in value.get("records")?.as_object()?.values() {
        if record.get("peer_did").and_then(|value| value.as_str()) != Some(peer_did) {
            continue;
        }
        let Some(key_b64) = record
            .get("shared_session_key_b64")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let Some(index) = record
            .get("peer_key_index")
            .and_then(|value| value.as_u64())
        else {
            continue;
        };
        let Ok(key) = base64::engine::general_purpose::STANDARD.decode(key_b64) else {
            continue;
        };
        if key.len() != 32 {
            continue;
        }
        let mut array = [0_u8; 32];
        array.copy_from_slice(&key);
        let updated_at_ms = record
            .get("updated_at_ms")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        if newest
            .as_ref()
            .map_or(true, |(_, _, previous)| updated_at_ms > *previous)
        {
            newest = Some((array, index as u32, updated_at_ms));
        }
    }
    newest.map(|(key, index, _)| (key, index))
}

pub(crate) fn select_freshest_d2d(
    live: Option<([u8; 32], u32)>,
    disk: Option<([u8; 32], u32)>,
) -> Option<([u8; 32], u32)> {
    disk.or(live)
}

pub(crate) fn save_peer_d2d_key(
    data_dir: &Path,
    peer_did: &str,
    key: [u8; 32],
    peer_key_index: u32,
    local_key_index: Option<u32>,
) {
    if peer_did.is_empty() || peer_key_index == 0 {
        return;
    }
    let path = data_dir.join("xiaomi").join("d2d-keys.json");
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
        return;
    };
    let Some(records) = value.get_mut("records").and_then(|v| v.as_object_mut()) else {
        return;
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(key);
    let mut template_rec: Option<(serde_json::Value, i64)> = None;
    for rec in records.values() {
        if rec.get("peer_did").and_then(|v| v.as_str()) == Some(peer_did) {
            let ts = rec.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            if template_rec.as_ref().map_or(true, |(_, prev_ts)| ts >= *prev_ts) {
                template_rec = Some((rec.clone(), ts));
            }
        }
    }
    if let Some((mut rec_val, _)) = template_rec {
        if let Some(rec_obj) = rec_val.as_object_mut() {
            if let Some(l_idx) = local_key_index.filter(|&v| v != 0) {
                rec_obj.insert("local_key_index".to_string(), serde_json::Value::from(l_idx));
            }
            rec_obj.insert("peer_key_index".to_string(), serde_json::Value::from(peer_key_index));
            rec_obj.insert("shared_session_key_b64".to_string(), serde_json::Value::String(key_b64));
            rec_obj.insert("updated_at_ms".to_string(), serde_json::Value::from(now_ms));
            let record_id = {
                use sha2::{Digest, Sha256};
                let mut digest = Sha256::new();
                digest.update(peer_did.as_bytes());
                digest.update([0]);
                digest.update(peer_key_index.to_be_bytes());
                hex::encode(digest.finalize())
            };
            records.insert(record_id, rec_val);
            if let Ok(out) = serde_json::to_vec_pretty(&value) {
                let _ = std::fs::write(&path, out);
            }
        }
    }
}

pub(crate) fn fallback_persisted_kcp_addr(
    data_dir: &Path,
    device_id: &str,
) -> Option<std::net::SocketAddr> {
    let id_upper = device_id.trim().to_ascii_uppercase();
    if id_upper.is_empty() {
        return None;
    }
    let endpoints_path = data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
    let bytes = std::fs::read(&endpoints_path).ok()?;
    let map = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).ok()?;
    let meta = map.get(&id_upper)?;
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

