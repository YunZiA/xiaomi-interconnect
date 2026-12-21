//! Xiaomi Networking property model.
//!
//! Mirrors `com.xiaomi.continuity.networking.PropertyType` (47 ordinals) and
//! the local API filters (`PropertyFilter`, `ServiceFilter`, `DeviceFilter`,
//! `NetworkingFilter`). Xiaomi transports these as Binder/Parcelable objects,
//! so the Rust side models the same shape as plain values and predicates; the
//! wire form is the `PropertyProto` message in `crate::continuity::idm::proto`.

use std::collections::BTreeSet;

/// `com.xiaomi.continuity.networking.PropertyType` — ordinal order is the
/// authoritative numbering because Xiaomi ships `toInteger()` = `ordinal()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(i32)]
pub enum PropertyType {
    PropIpAddr = 0,
    PropBtAddr = 1,
    PropP2PAddr = 2,
    PropSupportP2p = 3,
    PropSupportRfcomm = 4,
    PropSupportNogroup = 5,
    PropOstype = 6,
    PropProductId = 7,
    PropLyraVersion = 8,
    PropScreenState = 9,
    PropSupportLinkData = 10,
    PropBuildRegion = 11,
    PropUserId = 12,
    PropMarketName = 13,
    PropIsBindDevice = 14,
    PropModelName = 15,
    PropSupportBleAdvMerge = 16,
    PropWifiSwitch = 17,
    PropWifiConnectStatus = 18,
    PropBleSwitch = 19,
    PropLyraSwitch = 20,
    PropDeviceName = 21,
    PropUniDid = 22,
    PropMarketAndModelName = 23,
    PropFeaturesId = 24,
    PropUid = 25,
    PropIsTopologyDirectLink = 26,
    PropSupportBleApple = 27,
    PropSupportRemote = 28,
    PropOsVersion = 29,
    PropSupportCloudService = 30,
    PropDeviceIdBase64 = 31,
    PropSupportContinuousBleApple = 32,
    PropRealDeviceName = 33,
    PropDeviceIdBase64NonUrlSafe = 34,
    PropOriginUserId = 35,
    PropSupportWifiAware = 36,
    PropHasSameMaster = 37,
    PropGetMasterDeviceId = 38,
    PropSupportDualCoreWear = 39,
    PropHotspotSwitch = 40,
    PropMobileDataSwitch = 41,
    PropAirplaneModeSwitch = 42,
    PropIotDeviceId = 43,
    PropSupportUsb = 44,
    PropBatteryGear = 45,
    PropDeviceState = 46,
}

impl PropertyType {
    pub const COUNT: usize = 47;

    /// `PropertyType.fromInteger(int)`.
    pub fn from_i32(value: i32) -> Option<Self> {
        if !(0..Self::COUNT as i32).contains(&value) {
            return None;
        }
        Some(Self::ALL[value as usize])
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Java enum constant name (`PropIpAddr`, …).
    pub fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }

    pub const ALL: [Self; Self::COUNT] = [
        Self::PropIpAddr,
        Self::PropBtAddr,
        Self::PropP2PAddr,
        Self::PropSupportP2p,
        Self::PropSupportRfcomm,
        Self::PropSupportNogroup,
        Self::PropOstype,
        Self::PropProductId,
        Self::PropLyraVersion,
        Self::PropScreenState,
        Self::PropSupportLinkData,
        Self::PropBuildRegion,
        Self::PropUserId,
        Self::PropMarketName,
        Self::PropIsBindDevice,
        Self::PropModelName,
        Self::PropSupportBleAdvMerge,
        Self::PropWifiSwitch,
        Self::PropWifiConnectStatus,
        Self::PropBleSwitch,
        Self::PropLyraSwitch,
        Self::PropDeviceName,
        Self::PropUniDid,
        Self::PropMarketAndModelName,
        Self::PropFeaturesId,
        Self::PropUid,
        Self::PropIsTopologyDirectLink,
        Self::PropSupportBleApple,
        Self::PropSupportRemote,
        Self::PropOsVersion,
        Self::PropSupportCloudService,
        Self::PropDeviceIdBase64,
        Self::PropSupportContinuousBleApple,
        Self::PropRealDeviceName,
        Self::PropDeviceIdBase64NonUrlSafe,
        Self::PropOriginUserId,
        Self::PropSupportWifiAware,
        Self::PropHasSameMaster,
        Self::PropGetMasterDeviceId,
        Self::PropSupportDualCoreWear,
        Self::PropHotspotSwitch,
        Self::PropMobileDataSwitch,
        Self::PropAirplaneModeSwitch,
        Self::PropIotDeviceId,
        Self::PropSupportUsb,
        Self::PropBatteryGear,
        Self::PropDeviceState,
    ];

    const NAMES: [&'static str; Self::COUNT] = [
        "PropIpAddr",
        "PropBtAddr",
        "PropP2PAddr",
        "PropSupportP2P",
        "PropSupportRfcomm",
        "PropSupportNogroup",
        "PropOSType",
        "PropProductID",
        "PropLyraVersion",
        "PropScreenState",
        "PropSupportLinkData",
        "PropBuildRegion",
        "PropUserId",
        "PropMarketName",
        "PropIsBindDevice",
        "PropModelName",
        "PropSupportBleAdvMerge",
        "PropWifiSwitch",
        "PropWifiConnectStatus",
        "PropBleSwitch",
        "PropLyraSwitch",
        "PropDeviceName",
        "PropUniDid",
        "PropMarketAndModelName",
        "PropFeaturesId",
        "PropUid",
        "PropIsTopologyDirectLink",
        "PropSupportBleApple",
        "PropSupportRemote",
        "PropOSVersion",
        "PropSupportCloudService",
        "PropDeviceIdBase64",
        "PropSupportContinuousBleApple",
        "PropRealDeviceName",
        "PropDeviceIdBase64NonUrlSafe",
        "PropOriginUserId",
        "PropSupportWifiAware",
        "PropHasSameMaster",
        "PropGetMasterDeviceId",
        "PropSupportDualCoreWear",
        "PropHotspotSwitch",
        "PropMobileDataSwitch",
        "PropAirplaneModeSwitch",
        "PropIotDeviceId",
        "PropSupportUsb",
        "PropBatteryGear",
        "PropDeviceState",
    ];
}

/// `networking.INetworkingManager.getIntProperty` / `getStringProperty`
/// payloads. `Int` covers Java `int`/`boolean`/`long` properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyValue {
    Int(i64),
    String(String),
    Bytes(Vec<u8>),
}

impl PropertyValue {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Int(value) => Some(*value != 0),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }
}

/// `networking.PropertyFilter`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PropertyFilter {
    properties: BTreeSet<i32>,
}

impl PropertyFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn builder() -> PropertyFilterBuilder {
        PropertyFilterBuilder::default()
    }

    pub fn properties(&self) -> impl Iterator<Item = PropertyType> + '_ {
        self.properties
            .iter()
            .filter_map(|value| PropertyType::from_i32(*value))
    }

    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }

    pub fn contains(&self, property: PropertyType) -> bool {
        self.properties.contains(&property.as_i32())
    }
}

#[derive(Debug, Default)]
pub struct PropertyFilterBuilder {
    filter: PropertyFilter,
}

impl PropertyFilterBuilder {
    pub fn add_property(mut self, property: PropertyType) -> Self {
        self.filter.properties.insert(property.as_i32());
        self
    }

    pub fn remove_property(mut self, property: PropertyType) -> Self {
        self.filter.properties.remove(&property.as_i32());
        self
    }

    pub fn build(self) -> PropertyFilter {
        self.filter
    }
}

/// `networking.DeviceFilter`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceFilter {
    device_ids: Vec<String>,
}

impl DeviceFilter {
    pub fn new(device_ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            device_ids: device_ids.into_iter().map(Into::into).collect(),
        }
    }

    pub fn device_ids(&self) -> &[String] {
        &self.device_ids
    }

    /// `NetworkingManager.getTrustedDeviceInfoList(filter)` predicate.
    pub fn matches(&self, device_id: &str) -> bool {
        self.device_ids.is_empty() || self.device_ids.iter().any(|id| id.eq_ignore_ascii_case(device_id))
    }
}

/// `networking.ServiceFilter` — matches on (service name, package name).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceFilter {
    service_name: Option<String>,
    package_name: Option<String>,
}

impl ServiceFilter {
    /// `SharedChannelImpl` calls this with its own `ServiceName`.
    pub fn for_service(service_name: impl Into<String>, package_name: impl Into<String>) -> Self {
        Self {
            service_name: Some(service_name.into()),
            package_name: Some(package_name.into()),
        }
    }

    pub fn service_name(&self) -> Option<&str> {
        self.service_name.as_deref()
    }

    pub fn package_name(&self) -> Option<&str> {
        self.package_name.as_deref()
    }

    pub fn matches(&self, service_name: &str, package_name: &str) -> bool {
        self.service_name
            .as_deref()
            .map(|expected| expected == service_name)
            .unwrap_or(true)
            && self
                .package_name
                .as_deref()
                .map(|expected| expected == package_name)
                .unwrap_or(true)
    }
}

/// `networking.NetworkingFilter` — composite of the three filters plus
/// `NetworkingType` medium selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkingFilter {
    pub device: Option<DeviceFilter>,
    pub service: Option<ServiceFilter>,
    pub property: Option<PropertyFilter>,
    pub networking_type: u32,
}
