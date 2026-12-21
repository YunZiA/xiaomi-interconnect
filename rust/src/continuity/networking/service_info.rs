//! `INetworkingManager` service-info registry and trusted-device views.
//!
//! Mirrors `com.xiaomi.continuity.networking.INetworkingManager`:
//! `addServiceInfo(V2/V3)`, `removeServiceInfo`, service listeners,
//! `getLocalDeviceInfo`, `getTrustedDeviceInfo(+List)`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use prost::Message;

use super::property::{DeviceFilter, PropertyValue, ServiceFilter};
use crate::continuity::netbus::device_info::{device_type_v2, DeviceInfo};

/// `networking.ServiceInfo`.
#[derive(Clone, PartialEq, Message)]
pub struct ServiceInfo {
    #[prost(string, tag = "1")]
    pub service_name: String,
    #[prost(string, tag = "2")]
    pub package_name: String,
    #[prost(bytes = "vec", tag = "3")]
    pub service_data: Vec<u8>,
    #[prost(int32, tag = "4")]
    pub flag: i32,
    #[prost(string, tag = "5")]
    pub customized_app_name: String,
}

impl ServiceInfo {
    pub fn new(service_name: impl Into<String>, package_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            package_name: package_name.into(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        }
    }

    pub fn key(&self) -> (String, String) {
        (self.service_name.clone(), self.package_name.clone())
    }
}

/// `networking.TrustedDeviceInfo` — peer device record plus its Networking
/// properties.
#[derive(Debug, Clone, Default)]
pub struct TrustedDeviceInfo {
    pub device_info: Option<DeviceInfo>,
    /// `mTrustedTypes` (`SAME_ACCOUNT`/`P2P_GROUP`/`SHARED_ACCOUNT` bits).
    pub trusted_types: u32,
    pub properties: HashMap<super::property::PropertyType, PropertyValue>,
}

impl TrustedDeviceInfo {
    pub fn device_id(&self) -> &str {
        self.device_info
            .as_ref()
            .map(|info| info.device_id.as_str())
            .unwrap_or_default()
    }

    pub fn device_name(&self) -> &str {
        self.device_info
            .as_ref()
            .map(|info| info.device_name.as_str())
            .unwrap_or_default()
    }

    pub fn device_type(&self) -> i32 {
        self.device_info
            .as_ref()
            .map(|info| info.device_type)
            .unwrap_or(device_type_v2::NONE)
    }

    /// `NearbyDeviceHelper.isNearbyBleSupported(deviceType)` — phones,
    /// tablets, wearables and PCs can carry the BLE side channel.
    pub fn is_nearby_ble_supported(&self) -> bool {
        matches!(
            self.device_type(),
            device_type_v2::PHONE
                | device_type_v2::PAD
                | device_type_v2::PC
                | device_type_v2::VELA_WEAR
                | device_type_v2::VELA_SOUND
                | device_type_v2::WATCH
                | device_type_v2::GLASSES
        )
    }

    pub fn property(&self, property: super::property::PropertyType) -> Option<&PropertyValue> {
        self.properties.get(&property)
    }
}

/// `networking.INetworkingManager.ServiceListener` equivalent.
pub trait ServiceInfoListener: Send + Sync {
    fn on_service_added(&self, info: &ServiceInfo);
    fn on_service_removed(&self, info: &ServiceInfo);
}

/// Local service-info registry exposing the same CRUD the APK offers.
pub struct ServiceInfoRegistry {
    services: Mutex<HashMap<(String, String), ServiceInfo>>,
    listeners: Mutex<Vec<Arc<dyn ServiceInfoListener>>>,
    local_device: Mutex<Option<DeviceInfo>>,
    trusted: Mutex<HashMap<String, TrustedDeviceInfo>>,
}

impl Default for ServiceInfoRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceInfoRegistry {
    pub fn new() -> Self {
        Self {
            services: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
            local_device: Mutex::new(None),
            trusted: Mutex::new(HashMap::new()),
        }
    }

    pub fn add_listener(&self, listener: Arc<dyn ServiceInfoListener>) {
        self.listeners.lock().unwrap().push(listener);
    }

    /// `addServiceInfo`/`addServiceInfoV2`/`addServiceInfoV3`: idempotent on
    /// `(serviceName, packageName)`; V2/V3 payloads land in `service_data`.
    pub fn add_service_info(&self, info: ServiceInfo) {
        let key = info.key();
        let replaced = self
            .services
            .lock()
            .unwrap()
            .insert(key, info.clone())
            .is_some();
        if !replaced {
            for listener in self.listeners.lock().unwrap().iter() {
                listener.on_service_added(&info);
            }
        }
    }

    pub fn remove_service_info(&self, service_name: &str, package_name: &str) -> Option<ServiceInfo> {
        let removed = self
            .services
            .lock()
            .unwrap()
            .remove(&(service_name.to_owned(), package_name.to_owned()));
        if let Some(info) = removed.as_ref() {
            for listener in self.listeners.lock().unwrap().iter() {
                listener.on_service_removed(info);
            }
        }
        removed
    }

    pub fn services(&self) -> Vec<ServiceInfo> {
        self.services.lock().unwrap().values().cloned().collect()
    }

    pub fn filtered(&self, filter: &ServiceFilter) -> Vec<ServiceInfo> {
        self.services
            .lock()
            .unwrap()
            .values()
            .filter(|info| filter.matches(&info.service_name, &info.package_name))
            .cloned()
            .collect()
    }

    pub fn set_local_device_info(&self, info: DeviceInfo) {
        *self.local_device.lock().unwrap() = Some(info);
    }

    /// `getLocalDeviceInfo`.
    pub fn local_device_info(&self) -> Option<DeviceInfo> {
        self.local_device.lock().unwrap().clone()
    }

    pub fn upsert_trusted(&self, info: TrustedDeviceInfo) {
        let device_id = info.device_id().to_owned();
        self.trusted.lock().unwrap().insert(device_id, info);
    }

    /// `getTrustedDeviceInfo(deviceId)`.
    pub fn trusted_device_info(&self, device_id: &str) -> Option<TrustedDeviceInfo> {
        self.trusted
            .lock()
            .unwrap()
            .get(device_id)
            .cloned()
    }

    /// `getTrustedDeviceInfoList(DeviceFilter)`.
    pub fn trusted_device_info_list(&self, filter: Option<&DeviceFilter>) -> Vec<TrustedDeviceInfo> {
        self.trusted
            .lock()
            .unwrap()
            .values()
            .filter(|info| {
                filter
                    .map(|filter| filter.matches(info.device_id()))
                    .unwrap_or(true)
            })
            .cloned()
            .collect()
    }

    pub fn remove_trusted(&self, device_id: &str) -> Option<TrustedDeviceInfo> {
        self.trusted.lock().unwrap().remove(device_id)
    }

    /// `updateNetworkingType` — the local medium mask used for advertising.
    pub fn set_networking_type(&self, medium_mask: u32) {
        if let Some(info) = self.local_device.lock().unwrap().as_mut() {
            info.disc_medium_types = medium_mask as i32;
            info.conn_medium_types = medium_mask as i32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counter(AtomicUsize);

    impl ServiceInfoListener for Counter {
        fn on_service_added(&self, _info: &ServiceInfo) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn on_service_removed(&self, _info: &ServiceInfo) {
            self.0.fetch_add(100, Ordering::SeqCst);
        }
    }

    #[test]
    fn service_registry_is_idempotent_and_filtered() {
        let registry = ServiceInfoRegistry::new();
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        registry.add_listener(counter.clone());

        let mut info = ServiceInfo::new("universalClipboard", "pcmanager");
        info.service_data = vec![1];
        registry.add_service_info(info.clone());
        registry.add_service_info(info);
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
        assert_eq!(registry.services().len(), 1);

        let filter = ServiceFilter::for_service("universalClipboard", "pcmanager");
        assert_eq!(registry.filtered(&filter).len(), 1);
        assert!(registry
            .filtered(&ServiceFilter::for_service("shared_channel", "com.milink.service"))
            .is_empty());

        registry.remove_service_info("universalClipboard", "pcmanager");
        assert_eq!(counter.0.load(Ordering::SeqCst), 101);
        assert!(registry.services().is_empty());
    }

    #[test]
    fn trusted_device_filters_by_id_and_reports_ble_support() {
        let registry = ServiceInfoRegistry::new();
        let mut phone = TrustedDeviceInfo {
            device_info: Some(DeviceInfo {
                device_type: device_type_v2::PHONE,
                device_name: "Xiaomi 17".into(),
                device_id: "did-phone".into(),
                ..Default::default()
            }),
            trusted_types: 1,
            properties: HashMap::new(),
        };
        phone
            .properties
            .insert(super::super::property::PropertyType::PropOstype, PropertyValue::Int(1));
        registry.upsert_trusted(phone);

        assert!(registry.trusted_device_info("did-phone").is_some());
        assert!(registry
            .trusted_device_info("did-phone")
            .unwrap()
            .is_nearby_ble_supported());
        assert_eq!(
            registry
                .trusted_device_info_list(Some(&DeviceFilter::new(["missing"])))
                .len(),
            0
        );
        assert_eq!(registry.trusted_device_info_list(None).len(), 1);
    }
}
