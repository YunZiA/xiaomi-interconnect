//! Device discovery filtering, serialization, BLE/WLAN endpoint persistence, and D2D key lookup.

#![allow(unused_imports)]
use crate::runtime::Runtime;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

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

pub(crate) fn serialize_discovered_devices(
    devices: &[crate::continuity::discovery::mdns::DiscoveredXiaomiDevice],
) -> String {
    serde_json::to_string(&discovered_device_values(devices)).unwrap_or_else(|_| "[]".into())
}

pub(crate) fn discovered_device_values(
    devices: &[crate::continuity::discovery::mdns::DiscoveredXiaomiDevice],
) -> Vec<serde_json::Value> {
    let data_dir = crate::daemon::default_data_directory();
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
        if let Some(obj) = entry.as_object_mut() {
            if !device_name.trim().is_empty() {
                obj.insert(
                    "device_name".to_string(),
                    serde_json::Value::String(device_name.trim().to_string()),
                );
            }
            if !model_name.trim().is_empty() && model_name.trim() != "Linux PC" {
                obj.insert(
                    "model_name".to_string(),
                    serde_json::Value::String(model_name.trim().to_string()),
                );
            }
            if !market_name.trim().is_empty() && market_name.trim() != "Linux PC" {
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
            &self.config.device_name,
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
            if devices
                .iter()
                .any(|d| d.device_id.eq_ignore_ascii_case(&id_upper))
            {
                continue;
            }
            let updated_at = meta.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let is_fresh = now_ms.saturating_sub(updated_at) <= 180_000;
            if !is_fresh && !connected.contains(&id_upper) && !ble_authenticated.contains(&id_upper) {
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
            let saved_name = meta
                .get("device_name")
                .and_then(|v| v.as_str())
                .unwrap_or("Xiaomi Device");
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
            let mut has_fresh_persisted_wlan = false;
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
                if now_ms.saturating_sub(updated_at) <= 15_000 || connected.contains(&id_upper) {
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
                            has_fresh_persisted_wlan = true;
                        }
                    }
                }
            }
            device.ip_addresses.retain(|ip| is_same_lan_subnet(ip));
            let has_wlan_route = connected.contains(&id_upper) || has_fresh_persisted_wlan;
            if !has_wlan_route {
                device.ip_addresses.clear();
                device.kcp_port = None;
            }
            let has_ble_route = ble_authenticated.contains(&id_upper)
                || device.protocol == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle;
            if has_wlan_route && has_ble_route {
                device.transport = "wlan + ble".to_string();
                device.medium_type = Some(256 | 2);
            } else if has_wlan_route {
                device.transport = "wlan".to_string();
                device.medium_type = Some(256);
            } else if has_ble_route {
                device.transport = "ble".to_string();
                device.medium_type = Some(2);
            }
            if has_wlan_route || has_ble_route {
                device.trust_state = crate::continuity::discovery::mdns::TrustState::Authenticated;
                device.connection_state = crate::continuity::discovery::mdns::ConnectionState::Connected;
                device.sync_capable = true;
            } else {
                device.connection_state = crate::continuity::discovery::mdns::ConnectionState::NotConnected;
                device.sync_capable = false;
            }
        }
        devices
    }

}

/// Map a four-byte BLE discovery id (e.g. `01020304`) to the full peer DID
/// stored with the advertising keys.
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

pub(crate) fn has_fresh_wlan_endpoint(data_dir: &Path, device_id: &str) -> bool {
    let endpoints_path = data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
    let Ok(bytes) = std::fs::read(&endpoints_path) else {
        return false;
    };
    let Ok(map) = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes) else {
        return false;
    };
    let Some(val) = map.get(&device_id.to_ascii_uppercase()) else {
        return false;
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let updated_at = val.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    if now_ms.saturating_sub(updated_at) > 15_000 {
        return false;
    }
    let Some(ip) = val.get("ip").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return false;
    };
    let port = val.get("kcp_port").and_then(|v| v.as_u64()).unwrap_or(0);
    if port == 0 || port > u16::MAX as u64 {
        return false;
    }
    is_same_lan_subnet(ip)
}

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

