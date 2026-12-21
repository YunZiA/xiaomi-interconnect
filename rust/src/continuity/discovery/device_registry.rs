//! Unified Xiaomi device topology and capability registry (DevRepo).
//!
//! Merges multi-medium topology information from mDNS (`_lyra-mdns._udp.local.`),
//! legacy BLE advertisements (`0xFDAA`), and BLE 5.0 extended advertisements (`0xFCC0`).
//! Maintains an online map of nearby peers, their transport endpoints, and supported service masks.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::bluetooth::ble_scanner::XiaomiBleAdvertisement;
use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;

/// Supported interconnect service capability masks.
pub use crate::services::service_mask;

/// Unified representation of an online Xiaomi device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    pub device_id: String,
    pub device_name: String,
    pub device_type: String, // "phone", "pad", "pc"
    pub account_hash: Option<[u8; 2]>,
    pub ip_addresses: Vec<String>,
    pub kcp_port: Option<u16>,
    pub ble_address: Option<String>,
    pub ble_rssi: Option<i16>,
    pub supported_services: u32,
    pub last_seen_ms: u64,
    pub is_authenticated: bool,
    pub has_wlan: bool,
    pub has_ble: bool,
}

impl DiscoveredDevice {
    pub fn new(
        device_id: impl Into<String>,
        device_name: impl Into<String>,
        device_type: impl Into<String>,
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            device_id: device_id.into(),
            device_name: device_name.into(),
            device_type: device_type.into(),
            account_hash: None,
            ip_addresses: Vec::new(),
            kcp_port: None,
            ble_address: None,
            ble_rssi: None,
            supported_services: service_mask::CLIPBOARD, // Base capability
            last_seen_ms: now,
            is_authenticated: false,
            has_wlan: false,
            has_ble: false,
        }
    }

    pub fn supports_service(&self, mask: u32) -> bool {
        (self.supported_services & mask) != 0
    }

    pub fn add_service(&mut self, mask: u32) {
        self.supported_services |= mask;
    }
}

/// Thread-safe online device registry and topology coordinator (DevRepo).
pub struct DeviceRegistry {
    devices: RwLock<HashMap<String, DiscoveredDevice>>,
}

/// Alias for `DeviceRegistry` matching official `DevRepo` terminology.
pub type DevRepo = DeviceRegistry;

impl Default for DeviceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceRegistry {
    pub fn new() -> Self {
        Self {
            devices: RwLock::new(HashMap::new()),
        }
    }

    /// Upsert or merge an existing device record.
    pub fn upsert_device(&self, device: DiscoveredDevice) {
        let mut map = self.devices.write().unwrap();
        map.entry(device.device_id.clone())
            .and_modify(|existing| {
                if !device.device_name.is_empty()
                    && !device.device_name.starts_with("Xiaomi Device")
                {
                    existing.device_name = device.device_name.clone();
                }
                if existing.device_type.is_empty() {
                    existing.device_type = device.device_type.clone();
                }
                for ip in &device.ip_addresses {
                    if !existing.ip_addresses.contains(ip) {
                        existing.ip_addresses.push(ip.clone());
                    }
                }
                if device.kcp_port.is_some() {
                    existing.kcp_port = device.kcp_port;
                }
                if device.ble_address.is_some() {
                    existing.ble_address = device.ble_address.clone();
                }
                if device.ble_rssi.is_some() {
                    existing.ble_rssi = device.ble_rssi;
                }
                existing.supported_services |= device.supported_services;
                existing.has_wlan |= device.has_wlan;
                existing.has_ble |= device.has_ble;
                existing.is_authenticated |= device.is_authenticated;
                existing.last_seen_ms = existing.last_seen_ms.max(device.last_seen_ms);
            })
            .or_insert(device);
    }

    /// Merge BLE advertisement update into registry topology.
    pub fn merge_ble_advertisement(&self, adv: &XiaomiBleAdvertisement) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let dev_id = if let Some(ref id_hash) = adv.id_hash {
            hex::encode_upper(id_hash)
        } else {
            adv.address.to_string().replace(':', "").to_uppercase()
        };

        let mut entry = DiscoveredDevice::new(
            dev_id,
            adv.name
                .clone()
                .unwrap_or_else(|| "Xiaomi Device".to_string()),
            match adv.device_type.unwrap_or(1) {
                1 => "phone",
                2 => "pad",
                4 => "pc",
                _ => "phone",
            },
        );

        entry.account_hash = adv.uid_hash;
        entry.ble_address = Some(adv.address.to_string());
        entry.ble_rssi = adv.rssi;
        entry.has_ble = true;
        entry.last_seen_ms = now;
        entry.add_service(service_mask::CLIPBOARD);

        self.upsert_device(entry);
    }

    /// Merge mDNS discovery result into registry topology.
    pub fn merge_mdns_device(&self, mdns_dev: &DiscoveredXiaomiDevice) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let mut entry = DiscoveredDevice::new(
            mdns_dev.device_id.clone(),
            mdns_dev.device_name.clone(),
            mdns_dev.device_type.clone(),
        );

        entry.account_hash = mdns_dev.account_hash;
        entry.ip_addresses = mdns_dev.ip_addresses.clone();
        entry.kcp_port = mdns_dev.kcp_port;
        entry.has_wlan = true;
        entry.last_seen_ms = now;
        entry.add_service(service_mask::CLIPBOARD | service_mask::FILE_TRANSFER);

        self.upsert_device(entry);
    }

    /// Fetch a device by ID.
    pub fn get_device(&self, device_id: &str) -> Option<DiscoveredDevice> {
        let map = self.devices.read().unwrap();
        map.get(device_id).cloned()
    }

    /// List all currently discovered devices.
    pub fn list_devices(&self) -> Vec<DiscoveredDevice> {
        let map = self.devices.read().unwrap();
        map.values().cloned().collect()
    }

    /// Set authenticated state for a peer.
    pub fn mark_authenticated(&self, device_id: &str, authenticated: bool) {
        let mut map = self.devices.write().unwrap();
        if let Some(dev) = map.get_mut(device_id) {
            dev.is_authenticated = authenticated;
        }
    }

    /// Prune devices not seen within TTL duration.
    pub fn prune_stale(&self, ttl: Duration) -> usize {
        let cutoff = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let threshold = cutoff.saturating_sub(ttl.as_millis() as u64);

        let mut map = self.devices.write().unwrap();
        let initial_len = map.len();
        map.retain(|_, dev| dev.last_seen_ms >= threshold);
        initial_len - map.len()
    }

    /// Total count of active devices in registry.
    pub fn count(&self) -> usize {
        self.devices.read().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_ble_and_mdns_topology() {
        let registry = DeviceRegistry::new();
        let dev_id = "01020304";

        // 1. Initial observation via BLE
        let addr = crate::bluetooth::bluez_adapter::Address::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let ble_adv = XiaomiBleAdvertisement {
            address: addr,
            rssi: Some(-52),
            version: Some((1, 0)),
            id_hash: Some(hex::decode(dev_id).unwrap()),
            device_type: Some(1),
            uid_hash: Some([0x05, 0x06]),
            name: Some("DemoDev1 Xiaomi 17".to_string()),
            apps_data: None,
            raw_data: vec![],
            is_fcc0: true,
            fcc0_a2_payload: None,
        };

        registry.merge_ble_advertisement(&ble_adv);

        let dev = registry.get_device(dev_id).expect("found by ID");
        assert_eq!(dev.device_name, "DemoDev1 Xiaomi 17");
        assert_eq!(dev.ble_rssi, Some(-52));
        assert!(dev.has_ble);
        assert!(!dev.has_wlan);

        // 2. Later observation via mDNS adds IP and KCP port
        let mut mdns = DiscoveredXiaomiDevice::from_ble_advertisement(&ble_adv).unwrap();
        mdns.ip_addresses = vec!["192.168.31.55".to_string()];
        mdns.kcp_port = Some(52117);

        registry.merge_mdns_device(&mdns);

        let merged = registry.get_device(dev_id).expect("found merged");
        assert!(merged.has_ble);
        assert!(merged.has_wlan);
        assert_eq!(merged.kcp_port, Some(52117));
        assert_eq!(merged.ip_addresses.len(), 1);
        assert!(merged.supports_service(service_mask::CLIPBOARD));
        assert!(merged.supports_service(service_mask::FILE_TRANSFER));
    }
}
