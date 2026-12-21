//! 小米 Networking 属性模型。
//!
//! 对应 `com.xiaomi.continuity.networking.PropertyType`（47 个序数枚举项）及其属性载荷；
//! 小米通过 Binder/Parcelable 传递这些对象，Rust 侧则将其建模为纯值枚举。


/// 对应 `com.xiaomi.continuity.networking.PropertyType`；因小米实现 `toInteger() == ordinal()`，
/// 枚举序数即为权威编号。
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

    /// 返回对应的 Java 枚举常量名（如 `PropIpAddr`）。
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

/// 对应 `networking.INetworkingManager.getIntProperty` / `getStringProperty` 的属性载荷；
/// `Int` 覆盖 Java 的 `int`/`boolean`/`long` 属性。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyValue {
    Int(i64),
    String(String),
}


