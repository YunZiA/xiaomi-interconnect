//! Lyra 原生设备类型到发现、业务来源、规范分类与能力矩阵的统一映射。

/// 互联对端设备的规范分类，由 Lyra 原生 `device_type` 编码或标准标签唯一解析。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    XiaomiPhone,
    XiaomiPad,
    XiaomiPc,
    OtherPc,
    AppleMac,
    AppleIphone,
    AppleIpad,
    Tv,
    Speaker,
    Wearable,
    Watch,
    Car,
    Router,
    Camera,
    Glasses,
    Nas,
    Unknown,
}

/// 桌面端面向不同设备类型开放的能力集合（单一事实源，供运行时命令校验与界面投影共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceCapabilities {
    /// 支持建立后台自动 WLAN 互联会话（小米手机、小米平板与电脑/Mac）。
    pub automatic_session: bool,
    /// 支持建立 BLE GATT 主动业务会话与轮询（仅小米手机与小米平板）。
    pub automatic_ble_session: bool,
    /// 支持妙享投屏与手机最近应用流转。
    pub screen_mirror: bool,
    /// 支持跨端远程文件管理（`DistributedFile` / `MiDFS`）。
    pub remote_files: bool,
    /// 支持一键手机个人热点（`LyraAccountApService`）。
    pub hotspot: bool,
    /// 支持响铃查找（`shared_channel` / `ringfind`）。
    pub ringfind: bool,
    /// 支持跨端通知流转。
    pub notification_relay: bool,
    /// 支持小米互传文件投送。
    pub file_transfer: bool,
    /// 支持跨端剪贴板同步。
    pub clipboard_sync: bool,
}

impl DeviceKind {
    /// 从 Lyra 协议数字 `device_type` 解析规范设备分类。
    pub const fn from_lyra_type(kind: u32) -> Self {
        match kind {
            1 => Self::XiaomiPhone,
            2 => Self::XiaomiPad,
            3 => Self::Tv,
            4 => Self::XiaomiPc,
            5 | 7 => Self::Speaker,
            6 => Self::Wearable,
            8 => Self::Car,
            9 => Self::Router,
            10 => Self::Camera,
            11 => Self::AppleIphone,
            12 => Self::AppleIpad,
            13..=17 => Self::AppleMac,
            18 => Self::Glasses,
            19 => Self::Watch,
            20 => Self::Nas,
            21 => Self::OtherPc,
            _ => Self::Unknown,
        }
    }

    /// 从发现层或快照中的设备类型标签解析规范分类，避免调用方各自做字符串匹配。
    pub fn from_label(label: &str) -> Self {
        let lower = label.trim().to_ascii_lowercase();
        match lower.as_str() {
            "xiaomi_phone" | "phone" => return Self::XiaomiPhone,
            "xiaomi_pad" | "pad" | "tablet" => return Self::XiaomiPad,
            "xiaomi_pc" => return Self::XiaomiPc,
            "other_pc" | "pc" => return Self::OtherPc,
            "apple_mac" | "mac" => return Self::AppleMac,
            "apple_iphone" | "iphone" => return Self::AppleIphone,
            "apple_ipad" | "ipad" => return Self::AppleIpad,
            "xiaomi_tv" | "tv" => return Self::Tv,
            "xiaomi_sound" | "xiaomi_vela_sound" | "sound" | "speaker" => return Self::Speaker,
            "xiaomi_vela_wear" | "wear" | "wearable" => return Self::Wearable,
            "xiaomi_watch" | "watch" => return Self::Watch,
            "xiaomi_car" | "car" => return Self::Car,
            "xiaomi_router" | "router" => return Self::Router,
            "xiaomi_camera" | "camera" => return Self::Camera,
            "xiaomi_glasses" | "glasses" => return Self::Glasses,
            "xiaomi_nas" | "nas" => return Self::Nas,
            "xiaomi_unknown" | "unknown" | "" => return Self::Unknown,
            _ => {}
        }
        if let Some(raw_num) = lower.strip_prefix("xiaomi_type_") {
            if let Ok(kind) = raw_num.parse::<u32>() {
                return Self::from_lyra_type(kind);
            }
        }
        // 非规范旧标签兜底：先匹配更具体的苹果/电脑关键字，防止将 `iphone`/`ipad` 误判为小米移动设备。
        if lower.contains("iphone") {
            Self::AppleIphone
        } else if lower.contains("ipad") {
            Self::AppleIpad
        } else if lower.contains("mac") || lower.contains("book") {
            Self::AppleMac
        } else if lower.contains("pad") || lower.contains("tablet") {
            Self::XiaomiPad
        } else if lower.contains("phone") {
            Self::XiaomiPhone
        } else if lower.contains("pc") {
            Self::OtherPc
        } else {
            Self::Unknown
        }
    }

    /// 返回桌面端面向该设备类型开放的能力集合。
    pub const fn capabilities(self) -> DeviceCapabilities {
        match self {
            Self::XiaomiPhone => DeviceCapabilities {
                automatic_session: true,
                automatic_ble_session: true,
                screen_mirror: true,
                remote_files: true,
                hotspot: true,
                ringfind: true,
                notification_relay: true,
                file_transfer: true,
                clipboard_sync: true,
            },
            Self::XiaomiPad => DeviceCapabilities {
                automatic_session: true,
                automatic_ble_session: true,
                screen_mirror: true,
                remote_files: true,
                hotspot: false,
                ringfind: true,
                notification_relay: true,
                file_transfer: true,
                clipboard_sync: true,
            },
            Self::XiaomiPc | Self::OtherPc | Self::AppleMac => DeviceCapabilities {
                automatic_session: true,
                automatic_ble_session: false,
                screen_mirror: false,
                remote_files: false,
                hotspot: false,
                ringfind: true,
                notification_relay: false,
                file_transfer: true,
                clipboard_sync: true,
            },
            Self::AppleIphone | Self::AppleIpad => DeviceCapabilities {
                automatic_session: false,
                automatic_ble_session: false,
                screen_mirror: false,
                remote_files: false,
                hotspot: false,
                ringfind: false,
                notification_relay: false,
                file_transfer: true,
                clipboard_sync: true,
            },
            Self::Tv
            | Self::Speaker
            | Self::Wearable
            | Self::Watch
            | Self::Car
            | Self::Router
            | Self::Camera
            | Self::Glasses
            | Self::Nas => DeviceCapabilities {
                automatic_session: false,
                automatic_ble_session: false,
                screen_mirror: false,
                remote_files: false,
                hotspot: false,
                ringfind: false,
                notification_relay: false,
                file_transfer: false,
                clipboard_sync: false,
            },
            // 未知设备不开放手机专属能力，仅保留手动文件互传兜底。
            Self::Unknown => DeviceCapabilities {
                automatic_session: false,
                automatic_ble_session: false,
                screen_mirror: false,
                remote_files: false,
                hotspot: false,
                ringfind: false,
                notification_relay: false,
                file_transfer: true,
                clipboard_sync: false,
            },
        }
    }

    /// 用于详情页与列表副标题的完整中文设备类别名。
    pub const fn category_label(self) -> &'static str {
        match self {
            Self::XiaomiPhone => "小米手机",
            Self::XiaomiPad => "小米平板",
            Self::XiaomiPc => "小米电脑",
            Self::OtherPc => "个人电脑",
            Self::AppleMac => "Mac",
            Self::AppleIphone => "iPhone",
            Self::AppleIpad => "iPad",
            Self::Tv => "小米电视",
            Self::Speaker => "智能音箱",
            Self::Wearable => "穿戴设备",
            Self::Watch => "小米手表",
            Self::Car => "小米汽车",
            Self::Router => "小米路由器",
            Self::Camera => "智能摄像机",
            Self::Glasses => "智能眼镜",
            Self::Nas => "小米 NAS",
            Self::Unknown => "小米互联设备",
        }
    }

    /// 用于首页设备节点状态行的紧凑设备类别短标签。
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::XiaomiPhone => "手机",
            Self::XiaomiPad => "平板",
            Self::XiaomiPc | Self::OtherPc => "电脑",
            Self::AppleMac => "Mac",
            Self::AppleIphone => "iPhone",
            Self::AppleIpad => "iPad",
            Self::Tv => "电视",
            Self::Speaker => "音箱",
            Self::Wearable => "穿戴",
            Self::Watch => "手表",
            Self::Car => "汽车",
            Self::Router => "路由器",
            Self::Camera => "摄像机",
            Self::Glasses => "眼镜",
            Self::Nas => "NAS",
            Self::Unknown => "设备",
        }
    }

    pub const fn is_pc(self) -> bool {
        matches!(self, Self::XiaomiPc | Self::OtherPc | Self::AppleMac)
    }

    pub const fn is_tablet(self) -> bool {
        matches!(self, Self::XiaomiPad | Self::AppleIpad)
    }

    pub const fn is_phone(self) -> bool {
        matches!(self, Self::XiaomiPhone | Self::AppleIphone)
    }

    pub const fn is_xiaomi_mobile(self) -> bool {
        matches!(self, Self::XiaomiPhone | Self::XiaomiPad)
    }
}

struct DeviceTypeInfo {
    discovery: &'static str,
    source: &'static str,
}

fn info(kind: u32) -> Option<DeviceTypeInfo> {
    let (discovery, source) = match kind {
        0 => ("xiaomi_unknown", "unknown"),
        1 => ("xiaomi_phone", "phone"),
        2 => ("xiaomi_pad", "pad"),
        3 => ("xiaomi_tv", "tv"),
        4 => ("xiaomi_pc", "pc"),
        5 => ("xiaomi_sound", "sound"),
        6 => ("xiaomi_vela_wear", "wear"),
        7 => ("xiaomi_vela_sound", "sound"),
        8 => ("xiaomi_car", "car"),
        9 => ("xiaomi_router", "router"),
        10 => ("xiaomi_camera", "camera"),
        11 => ("apple_iphone", "phone"),
        12 => ("apple_ipad", "pad"),
        13..=17 => ("apple_mac", "pc"),
        18 => ("xiaomi_glasses", "glasses"),
        19 => ("xiaomi_watch", "watch"),
        20 => ("xiaomi_nas", "nas"),
        21 => ("other_pc", "pc"),
        _ => return None,
    };
    Some(DeviceTypeInfo { discovery, source })
}

pub fn discovery_label(kind: u32) -> String {
    info(kind)
        .map(|entry| entry.discovery.to_string())
        .unwrap_or_else(|| format!("xiaomi_type_{kind}"))
}

pub fn source_label(kind: u32) -> &'static str {
    info(kind).map(|entry| entry.source).unwrap_or("unknown")
}

pub fn supports_automatic_session_type(kind: u32) -> bool {
    DeviceKind::from_lyra_type(kind)
        .capabilities()
        .automatic_session
}

pub fn supports_ble_automatic_session_type(kind: u32) -> bool {
    DeviceKind::from_lyra_type(kind)
        .capabilities()
        .automatic_ble_session
}

pub fn supports_automatic_session_label(label: &str) -> bool {
    DeviceKind::from_label(label).capabilities().automatic_session
}

/// 仅表示平台的默认名称，不能覆盖对端已有设备描述。
pub fn is_generic_pc_name(name: &str) -> bool {
    matches!(name.trim(), "Linux PC" | "Windows PC" | "macOS PC" | "Mac")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_and_business_use_consistent_native_types() {
        assert_eq!(source_label(2), "pad");
        assert_eq!(source_label(3), "tv");
        assert_eq!(discovery_label(3), "xiaomi_tv");
        for kind in 0..=255 {
            let label = discovery_label(kind);
            assert_eq!(
                DeviceKind::from_label(&label),
                DeviceKind::from_lyra_type(kind),
                "发现标签与原生编码解析必须一致: kind={kind}, label={label}"
            );
            assert_eq!(
                supports_automatic_session_label(&label),
                supports_automatic_session_type(kind)
            );
            assert_eq!(
                supports_automatic_session_type(kind),
                matches!(kind, 1 | 2 | 4 | 13..=17 | 21)
            );
            assert_eq!(supports_ble_automatic_session_type(kind), matches!(kind, 1 | 2));
            assert_eq!(
                DeviceKind::from_lyra_type(kind).is_xiaomi_mobile(),
                matches!(kind, 1 | 2)
            );
        }
    }

    #[test]
    fn device_kind_capabilities_distinguish_mobile_pc_apple_and_iot() {
        let phone = DeviceKind::XiaomiPhone.capabilities();
        assert!(phone.automatic_session && phone.automatic_ble_session);
        assert!(phone.screen_mirror && phone.hotspot && phone.remote_files && phone.ringfind);
        assert!(phone.notification_relay && phone.file_transfer && phone.clipboard_sync);

        let pad = DeviceKind::XiaomiPad.capabilities();
        assert!(pad.automatic_session && pad.automatic_ble_session);
        assert!(pad.screen_mirror && pad.remote_files && pad.ringfind && pad.notification_relay);
        assert!(pad.file_transfer && pad.clipboard_sync);
        assert!(!pad.hotspot);

        for pc in [DeviceKind::XiaomiPc, DeviceKind::OtherPc, DeviceKind::AppleMac] {
            let caps = pc.capabilities();
            assert!(pc.is_pc());
            assert!(caps.automatic_session);
            assert!(!caps.automatic_ble_session);
            assert!(!caps.screen_mirror);
            assert!(!caps.remote_files);
            assert!(!caps.hotspot);
            assert!(caps.ringfind);
            assert!(!caps.notification_relay);
            assert!(caps.file_transfer);
            assert!(caps.clipboard_sync);
        }

        for apple_mobile in [DeviceKind::AppleIphone, DeviceKind::AppleIpad] {
            let caps = apple_mobile.capabilities();
            assert!(!caps.automatic_session);
            assert!(!caps.automatic_ble_session);
            assert!(!caps.screen_mirror);
            assert!(!caps.hotspot);
            assert!(!caps.remote_files);
            assert!(!caps.ringfind);
            assert!(!caps.notification_relay);
            assert!(caps.file_transfer);
            assert!(caps.clipboard_sync);
        }

        for iot in [
            DeviceKind::Tv,
            DeviceKind::Speaker,
            DeviceKind::Wearable,
            DeviceKind::Watch,
            DeviceKind::Car,
            DeviceKind::Router,
            DeviceKind::Camera,
            DeviceKind::Glasses,
            DeviceKind::Nas,
        ] {
            let caps = iot.capabilities();
            assert!(!caps.screen_mirror && !caps.file_transfer && !caps.ringfind && !caps.hotspot);
        }

        let unknown = DeviceKind::Unknown.capabilities();
        assert!(!unknown.screen_mirror && !unknown.hotspot && !unknown.remote_files && !unknown.ringfind);
        assert!(unknown.file_transfer);
    }

    #[test]
    fn from_label_avoids_apple_and_pc_misclassification() {
        assert_eq!(DeviceKind::from_label("apple_iphone"), DeviceKind::AppleIphone);
        assert_eq!(DeviceKind::from_label("apple_ipad"), DeviceKind::AppleIpad);
        assert_eq!(DeviceKind::from_label("apple_mac"), DeviceKind::AppleMac);
        assert_eq!(DeviceKind::from_label("xiaomi_pc"), DeviceKind::XiaomiPc);
        assert_eq!(DeviceKind::from_label("other_pc"), DeviceKind::OtherPc);
        assert_eq!(DeviceKind::from_label("tablet"), DeviceKind::XiaomiPad);
        assert_eq!(DeviceKind::from_label("xiaomi_type_4"), DeviceKind::XiaomiPc);
        assert_eq!(DeviceKind::from_label("xiaomi_type_99"), DeviceKind::Unknown);
        assert_eq!(DeviceKind::AppleIphone.category_label(), "iPhone");
        assert_eq!(DeviceKind::AppleIpad.category_label(), "iPad");
        assert_eq!(DeviceKind::XiaomiPc.category_label(), "小米电脑");
        assert_eq!(DeviceKind::XiaomiPc.short_label(), "电脑");
    }

    #[test]
    fn generic_pc_names_include_macos_placeholders() {
        for generic in [
            "Linux PC",
            "Windows PC",
            "macOS PC",
            "Mac",
            "  macOS PC  ",
            " Mac ",
        ] {
            assert!(
                is_generic_pc_name(generic),
                "应识别为通用占位名: {generic:?}"
            );
        }
        for specific in ["", "Workstation", "Studio MacBook", "XiaoMi Book"] {
            assert!(
                !is_generic_pc_name(specific),
                "不应识别为通用占位名: {specific:?}"
            );
        }
    }
}
