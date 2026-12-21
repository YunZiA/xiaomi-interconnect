//! Local property registry behind `INetworkingManager` get/set/listener.
//!
//! Xiaomi keeps these as a per-device map owned by the Networking service.
//! The Linux peer populates the same 47 keys from its real identity profile
//! instead of spoofing Android values: unsupported capabilities are reported
//! as `0`/empty rather than advertised optimistically.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::property::{PropertyType, PropertyValue};

/// `networking.INetworkingManager.PropertyListener` equivalent.
pub trait PropertyListener: Send + Sync {
    fn on_property_changed(&self, property: PropertyType, value: &PropertyValue);
}

/// Truthful capability set of the Linux peer.
#[derive(Debug, Clone, Default)]
pub struct LocalCapabilities {
    pub ip_addr: String,
    pub bt_addr: String,
    pub p2p_addr: String,
    pub support_p2p: bool,
    pub support_rfcomm: bool,
    pub support_link_data: bool,
    pub support_wifi_aware: bool,
    pub support_ble_apple: bool,
    pub support_remote: bool,
    pub support_cloud_service: bool,
    pub support_usb: bool,
    pub support_ble_adv_merge: bool,
    pub support_nogroup: bool,
    pub support_dual_core_wear: bool,
    pub lyra_version: i64,
    pub screen_state: i64,
    pub device_name: String,
    pub real_device_name: String,
    pub market_name: String,
    pub model_name: String,
    pub os_type: i64,
    pub os_version: String,
    pub uni_did: String,
    pub user_id: String,
    pub origin_user_id: String,
    pub device_id_base64: String,
    pub device_id_base64_non_url_safe: String,
    pub build_region: String,
    pub product_id: String,
    pub features_id: String,
    pub iot_device_id: String,
    pub battery_gear: i64,
    pub device_state: i64,
    pub hotspot_switch: bool,
    pub mobile_data_switch: bool,
    pub airplane_mode_switch: bool,
}

/// `PropertyType.PropOSType` value for Linux (Xiaomi's enum is
/// Android=1/iOS=2/PC=3; a Linux desktop advertises PC).
pub const OS_TYPE_PC: i64 = 3;

/// Thread-safe registry with change listeners.
pub struct PropertyRegistry {
    values: Mutex<HashMap<PropertyType, PropertyValue>>,
    listeners: Mutex<Vec<Arc<dyn PropertyListener>>>,
    dirty: AtomicBool,
}

impl Default for PropertyRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PropertyRegistry {
    pub fn new() -> Self {
        Self {
            values: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(false),
        }
    }

    /// Registry pre-populated from the local profile plus real capabilities.
    pub fn for_linux(capabilities: &LocalCapabilities) -> Self {
        let registry = Self::new();
        registry.populate_linux(capabilities);
        registry
    }

    pub fn add_listener(&self, listener: Arc<dyn PropertyListener>) {
        self.listeners.lock().unwrap().push(listener);
    }

    pub fn get(&self, property: PropertyType) -> Option<PropertyValue> {
        self.values.lock().unwrap().get(&property).cloned()
    }

    pub fn get_int(&self, property: PropertyType) -> Option<i64> {
        match self.get(property) {
            Some(PropertyValue::Int(value)) => Some(value),
            _ => None,
        }
    }

    pub fn get_string(&self, property: PropertyType) -> Option<String> {
        match self.get(property) {
            Some(PropertyValue::String(value)) => Some(value),
            _ => None,
        }
    }

    pub fn set(&self, property: PropertyType, value: PropertyValue) {
        let changed = {
            let mut values = self.values.lock().unwrap();
            values.insert(property, value.clone()).as_ref() != Some(&value)
        };
        self.dirty.store(true, Ordering::SeqCst);
        if changed {
            for listener in self.listeners.lock().unwrap().iter() {
                listener.on_property_changed(property, &value);
            }
        }
    }

    /// Every configured property, for `getTrustedDeviceInfo` replies.
    pub fn snapshot(&self) -> HashMap<PropertyType, PropertyValue> {
        self.values.lock().unwrap().clone()
    }

    /// Properties selected by an optional filter (all when empty).
    pub fn filtered(
        &self,
        filter: Option<&super::property::PropertyFilter>,
    ) -> HashMap<PropertyType, PropertyValue> {
        let values = self.values.lock().unwrap();
        values
            .iter()
            .filter(|(property, _)| filter.map(|f| f.contains(**property)).unwrap_or(true))
            .map(|(property, value)| (*property, value.clone()))
            .collect()
    }

    /// `updateNetworkingPolicy`-driven capability advertisement, e.g. after a
    /// switch toggles BLE or the Lyra switch.
    pub fn set_switch(
        &self,
        property: PropertyType,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if !matches!(
            property,
            PropertyType::PropWifiSwitch
                | PropertyType::PropBleSwitch
                | PropertyType::PropLyraSwitch
                | PropertyType::PropHotspotSwitch
                | PropertyType::PropMobileDataSwitch
                | PropertyType::PropAirplaneModeSwitch
                | PropertyType::PropWifiConnectStatus
        ) {
            return Err(anyhow::anyhow!(
                "{} is not a switch property",
                property.name()
            ));
        }
        self.set(property, PropertyValue::Int(i64::from(enabled)));
        Ok(())
    }

    fn populate_linux(&self, caps: &LocalCapabilities) {
        use PropertyType as P;
        let mut values = self.values.lock().unwrap();
        macro_rules! insert_int {
            ($property:expr, $value:expr $(,)?) => {
                values.insert($property, PropertyValue::Int($value));
            };
        }
        macro_rules! insert_str {
            ($property:expr, $value:expr $(,)?) => {
                values.insert($property, PropertyValue::String(($value).to_owned()));
            };
        }

        insert_str!(P::PropIpAddr, &caps.ip_addr);
        insert_str!(P::PropBtAddr, &caps.bt_addr);
        insert_str!(P::PropP2PAddr, &caps.p2p_addr);
        insert_int!(P::PropSupportP2p, i64::from(caps.support_p2p));
        insert_int!(P::PropSupportRfcomm, i64::from(caps.support_rfcomm));
        insert_int!(P::PropSupportNogroup, i64::from(caps.support_nogroup));
        insert_int!(P::PropOstype, OS_TYPE_PC);
        insert_str!(P::PropProductId, &caps.product_id);
        insert_int!(P::PropLyraVersion, caps.lyra_version);
        insert_int!(P::PropScreenState, caps.screen_state);
        insert_int!(P::PropSupportLinkData, i64::from(caps.support_link_data));
        insert_str!(P::PropBuildRegion, &caps.build_region);
        insert_str!(P::PropUserId, &caps.user_id);
        insert_str!(P::PropMarketName, &caps.market_name);
        insert_int!(P::PropIsBindDevice, 1);
        insert_str!(P::PropModelName, &caps.model_name);
        insert_int!(
            P::PropSupportBleAdvMerge,
            i64::from(caps.support_ble_adv_merge),
        );
        insert_int!(P::PropWifiSwitch, 1);
        insert_int!(P::PropWifiConnectStatus, 1);
        insert_int!(P::PropBleSwitch, 1);
        insert_int!(P::PropLyraSwitch, 1);
        insert_str!(P::PropDeviceName, &caps.device_name);
        insert_str!(P::PropUniDid, &caps.uni_did);
        insert_str!(
            P::PropMarketAndModelName,
            &format!("{}{}", caps.market_name, caps.model_name),
        );
        insert_str!(P::PropFeaturesId, &caps.features_id);
        insert_str!(P::PropUid, &caps.user_id);
        // A direct LAN link has no group topology hop.
        insert_int!(P::PropIsTopologyDirectLink, 1);
        insert_int!(P::PropSupportBleApple, i64::from(caps.support_ble_apple));
        insert_int!(P::PropSupportRemote, i64::from(caps.support_remote));
        insert_str!(P::PropOsVersion, &caps.os_version);
        insert_int!(
            P::PropSupportCloudService,
            i64::from(caps.support_cloud_service),
        );
        insert_str!(P::PropDeviceIdBase64, &caps.device_id_base64);
        // No continuous (screen-off) BLE-Apple advertisement path on Linux.
        insert_int!(P::PropSupportContinuousBleApple, 0);
        insert_str!(P::PropRealDeviceName, &caps.real_device_name);
        insert_str!(
            P::PropDeviceIdBase64NonUrlSafe,
            &caps.device_id_base64_non_url_safe,
        );
        insert_str!(P::PropOriginUserId, &caps.origin_user_id);
        insert_int!(
            P::PropSupportWifiAware,
            i64::from(caps.support_wifi_aware),
        );
        insert_int!(P::PropHasSameMaster, 0);
        insert_str!(P::PropGetMasterDeviceId, "");
        insert_int!(
            P::PropSupportDualCoreWear,
            i64::from(caps.support_dual_core_wear),
        );
        insert_int!(P::PropHotspotSwitch, i64::from(caps.hotspot_switch));
        insert_int!(
            P::PropMobileDataSwitch,
            i64::from(caps.mobile_data_switch),
        );
        insert_int!(
            P::PropAirplaneModeSwitch,
            i64::from(caps.airplane_mode_switch),
        );
        insert_str!(P::PropIotDeviceId, &caps.iot_device_id);
        insert_int!(P::PropSupportUsb, i64::from(caps.support_usb));
        insert_int!(P::PropBatteryGear, caps.battery_gear);
        insert_int!(P::PropDeviceState, caps.device_state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CountingListener(AtomicUsize);

    impl PropertyListener for CountingListener {
        fn on_property_changed(&self, _property: PropertyType, _value: &PropertyValue) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn linux_registry_covers_every_property_type() {
        let registry = PropertyRegistry::for_linux(&LocalCapabilities {
            device_name: "Linux".into(),
            os_version: "Linux 6.1".into(),
            ip_addr: "192.168.1.9".into(),
            lyra_version: 4,
            ..Default::default()
        });
        assert_eq!(registry.snapshot().len(), PropertyType::COUNT);
        assert_eq!(registry.get_int(PropertyType::PropOstype), Some(3));
        assert_eq!(registry.get_int(PropertyType::PropSupportCloudService), Some(0));
        assert_eq!(
            registry.get_string(PropertyType::PropDeviceName).as_deref(),
            Some("Linux")
        );
    }

    #[test]
    fn listener_fires_only_on_change() {
        let registry = PropertyRegistry::new();
        let listener = Arc::new(CountingListener(AtomicUsize::new(0)));
        registry.add_listener(listener.clone());
        registry.set(PropertyType::PropScreenState, PropertyValue::Int(1));
        registry.set(PropertyType::PropScreenState, PropertyValue::Int(1));
        registry.set(PropertyType::PropScreenState, PropertyValue::Int(0));
        assert_eq!(listener.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn switch_properties_reject_non_switches() {
        let registry = PropertyRegistry::new();
        assert!(registry
            .set_switch(PropertyType::PropBleSwitch, false)
            .is_ok());
        assert!(registry.set_switch(PropertyType::PropDeviceName, true).is_err());
    }
}
