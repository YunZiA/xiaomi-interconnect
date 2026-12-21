//! Lyra 原生设备类型到发现、业务来源与后台会话能力的统一映射。

struct DeviceTypeInfo {
    discovery: &'static str,
    source: &'static str,
    automatic: bool,
}

fn info(kind: u32) -> Option<DeviceTypeInfo> {
    let (discovery, source, automatic) = match kind {
        0 => ("xiaomi_unknown", "unknown", false),
        1 => ("xiaomi_phone", "phone", true),
        2 => ("xiaomi_pad", "pad", true),
        3 => ("xiaomi_tv", "tv", false),
        4 => ("xiaomi_pc", "pc", false),
        5 => ("xiaomi_sound", "sound", false),
        6 => ("xiaomi_vela_wear", "wear", false),
        7 => ("xiaomi_vela_sound", "sound", false),
        8 => ("xiaomi_car", "car", false),
        9 => ("xiaomi_router", "router", false),
        10 => ("xiaomi_camera", "camera", false),
        11 => ("apple_iphone", "phone", false),
        12 => ("apple_ipad", "pad", false),
        13..=17 => ("apple_mac", "pc", false),
        18 => ("xiaomi_glasses", "glasses", false),
        19 => ("xiaomi_watch", "watch", false),
        20 => ("xiaomi_nas", "nas", false),
        21 => ("other_pc", "pc", false),
        _ => return None,
    };
    Some(DeviceTypeInfo {
        discovery,
        source,
        automatic,
    })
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
    info(kind).is_some_and(|entry| entry.automatic)
}

pub fn supports_automatic_session_label(label: &str) -> bool {
    (0..=21)
        .filter_map(info)
        .any(|entry| entry.automatic && entry.discovery == label)
}

/// 仅表示平台的默认名称，不能覆盖对端已有设备描述。
pub fn is_generic_pc_name(name: &str) -> bool {
    matches!(name.trim(), "Linux PC" | "Windows PC")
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
            assert_eq!(
                supports_automatic_session_label(&discovery_label(kind)),
                supports_automatic_session_type(kind)
            );
            assert_eq!(supports_automatic_session_type(kind), matches!(kind, 1 | 2));
        }
    }
}
