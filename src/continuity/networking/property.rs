//! Xiaomi Networking property model.
//!
//! Mirrors `com.xiaomi.continuity.networking.PropertyType` (47 ordinals) and
//! the local API filters (`PropertyFilter`, `ServiceFilter`, `DeviceFilter`,
//! `NetworkingFilter`). Xiaomi transports these as Binder/Parcelable objects,
//! so the Rust side models the same shape as plain values and predicates; the
//! wire form is the `PropertyProto` message in `crate::continuity::idm::proto`.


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

    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// Java enum constant name (`PropIpAddr`, …).
    pub fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }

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
}


