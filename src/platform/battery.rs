//! 桌面宿主的电池状态探测，缺少系统电池或读取失败时返回未知。

/// 返回百分比及实际充电状态；笔记本已接通电源不等同于电池正在充电。
#[cfg(target_os = "linux")]
pub(crate) fn local_battery() -> Option<(u8, bool)> {
    read_linux_battery(std::path::Path::new("/sys/class/power_supply"))
}

#[cfg(target_os = "linux")]
fn read_linux_battery(root: &std::path::Path) -> Option<(u8, bool)> {
    let read = |path: &std::path::Path, name| std::fs::read_to_string(path.join(name)).ok();
    let mut batteries = Vec::new();
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        let scope = read(&path, "scope");
        let scope = scope.as_deref().map(str::trim);
        if read(&path, "type").as_deref().map(str::trim) != Some("Battery")
            || scope == Some("Device")
            || read(&path, "present").as_deref().map(str::trim) == Some("0")
        {
            continue;
        }
        let level = read(&path, "capacity")
            .and_then(|value| value.trim().parse::<u8>().ok())
            .filter(|level| *level <= 100);
        let charging = match read(&path, "status").as_deref().map(str::trim) {
            Some("Charging") => Some(true),
            Some("Discharging" | "Full" | "Not charging") => Some(false),
            _ => None,
        };
        let (Some(level), Some(charging)) = (level, charging) else {
            // 不完整或未知的电池条目不应影响其他可读取的候选。
            continue;
        };
        batteries.push((level, charging));
    }
    // 多电池容量不能按简单平均值估算；缺少统一总量时不虚报电量。
    if batteries.len() == 1 {
        batteries.pop()
    } else {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("battery-fixture-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn battery(&self, name: &str, properties: &[(&str, &str)]) {
            let path = self.0.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("type"), "Battery\n").unwrap();
            for (key, value) in properties {
                std::fs::write(path.join(key), value).unwrap();
            }
        }

        fn root(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn incomplete_or_unknown_peripherals_do_not_hide_system_battery() {
        let fixture = Fixture::new();
        fixture.battery(
            "system-fixture",
            &[
                ("scope", "System"),
                ("present", "1"),
                ("capacity", "72\n"),
                ("status", "Charging\n"),
            ],
        );
        fixture.battery("peripheral-missing-capacity", &[("status", "Discharging")]);
        fixture.battery("peripheral-missing-status", &[("capacity", "50")]);
        fixture.battery(
            "peripheral-unknown",
            &[("capacity", "58"), ("status", "Unknown")],
        );
        fixture.battery(
            "peripheral-invalid-level",
            &[("capacity", "101"), ("status", "Full")],
        );
        fixture.battery(
            "peripheral-marked",
            &[("scope", "Device"), ("capacity", "33"), ("status", "Full")],
        );
        fixture.battery(
            "system-absent",
            &[
                ("scope", "System"),
                ("present", "0"),
                ("capacity", "81"),
                ("status", "Full"),
            ],
        );
        assert_eq!(read_linux_battery(fixture.root()), Some((72, true)));
    }

    #[test]
    fn multiple_valid_batteries_remain_unaggregated() {
        let fixture = Fixture::new();
        fixture.battery(
            "system-a",
            &[("scope", "System"), ("capacity", "72"), ("status", "Full")],
        );
        fixture.battery(
            "system-b",
            &[
                ("scope", "System"),
                ("capacity", "83"),
                ("status", "Discharging"),
            ],
        );
        assert_eq!(read_linux_battery(fixture.root()), None);
    }

    #[test]
    fn unknown_scope_system_entry_does_not_abort_scan() {
        let fixture = Fixture::new();
        fixture.battery(
            "system-a",
            &[("scope", "System"), ("capacity", "72"), ("status", "Full")],
        );
        fixture.battery("system-b", &[("scope", "System"), ("status", "Unknown")]);
        assert_eq!(read_linux_battery(fixture.root()), Some((72, false)));
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn local_battery() -> Option<(u8, bool)> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut power = SYSTEM_POWER_STATUS::default();
    // SAFETY: `&mut power` 为有效对齐的可写栈变量指针，`GetSystemPowerStatus` 仅写入该结构体。
    unsafe {
        GetSystemPowerStatus(&mut power).ok()?;
    }
    if power.BatteryLifePercent > 100 || power.BatteryFlag == 255 || power.BatteryFlag & 128 != 0 {
        return None;
    }
    Some((power.BatteryLifePercent, power.BatteryFlag & 8 != 0))
}

/// 解析 macOS IOKit 电源描述中的内置电池电量百分比与充电状态。
#[cfg(any(target_os = "macos", test))]
fn parse_macos_battery_sample(
    source_type: Option<&str>,
    current_capacity: Option<i64>,
    max_capacity: Option<i64>,
    is_charging: Option<bool>,
) -> Option<(u8, bool)> {
    if source_type != Some("InternalBattery") {
        return None;
    }
    let current = current_capacity?;
    let max = max_capacity?;
    if current < 0 || max <= 0 {
        return None;
    }
    let charging = is_charging?;
    let pct = ((current.saturating_mul(100) + max / 2) / max).clamp(0, 100) as u8;
    Some((pct, charging))
}

#[cfg(target_os = "macos")]
pub(crate) fn local_battery() -> Option<(u8, bool)> {
    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_foundation_sys::array::CFArrayRef;
    use core_foundation_sys::base::CFTypeRef;
    use core_foundation_sys::dictionary::CFDictionaryRef;

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSCopyPowerSourcesList(blob: CFTypeRef) -> CFArrayRef;
        fn IOPSGetPowerSourceDescription(blob: CFTypeRef, ps: CFTypeRef) -> CFDictionaryRef;
    }

    // SAFETY: `IOPSCopyPowerSourcesInfo` 遵循 Create Rule，返回非空时交由 `CFType` 自动释放。
    let blob_raw = unsafe { IOPSCopyPowerSourcesInfo() };
    if blob_raw.is_null() {
        return None;
    }
    // SAFETY: 已确认 `blob_raw` 非空且由 `IOPSCopyPowerSourcesInfo` 按 Create Rule 分配，所有权安全转移给 `CFType`。
    let blob = unsafe { CFType::wrap_under_create_rule(blob_raw) };

    // SAFETY: `IOPSCopyPowerSourcesList` 遵循 Create Rule，返回非空时交由 `CFArray` 自动释放。
    let list_raw = unsafe { IOPSCopyPowerSourcesList(blob.as_CFTypeRef()) };
    if list_raw.is_null() {
        return None;
    }
    // SAFETY: 已确认 `list_raw` 非空且由 `IOPSCopyPowerSourcesList` 按 Create Rule 分配，所有权安全转移给 `CFArray`。
    let list: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(list_raw) };

    let key_type = CFString::from_static_string("Type");
    let key_current = CFString::from_static_string("Current Capacity");
    let key_max = CFString::from_static_string("Max Capacity");
    let key_charging = CFString::from_static_string("Is Charging");

    let mut batteries = Vec::new();
    for item in list.iter() {
        // SAFETY: `IOPSGetPowerSourceDescription` 遵循 Get Rule，借用 `blob` 生命周期内的字典。
        let desc_raw = unsafe { IOPSGetPowerSourceDescription(blob.as_CFTypeRef(), item.as_CFTypeRef()) };
        if desc_raw.is_null() {
            continue;
        }
        // SAFETY: 已确认 `desc_raw` 非空且由 `IOPSGetPowerSourceDescription` 按 Get Rule 返回，`blob` 仍在作用域内存活。
        let desc: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(desc_raw) };

        let source_type = desc
            .find(&key_type)
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string());
        let current = desc
            .find(&key_current)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i64());
        let max = desc
            .find(&key_max)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i64());
        let charging = desc
            .find(&key_charging)
            .and_then(|v| v.downcast::<CFBoolean>())
            .map(bool::from);

        if let Some(sample) =
            parse_macos_battery_sample(source_type.as_deref(), current, max, charging)
        {
            batteries.push(sample);
        }
    }

    if batteries.len() == 1 {
        batteries.pop()
    } else {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub(crate) fn local_battery() -> Option<(u8, bool)> {
    None
}

#[cfg(test)]
mod macos_tests {
    use super::parse_macos_battery_sample;

    #[test]
    fn parse_macos_battery_sample_handles_internal_and_non_internal_sources() {
        assert_eq!(
            parse_macos_battery_sample(Some("InternalBattery"), Some(78), Some(100), Some(true)),
            Some((78, true))
        );
        assert_eq!(
            parse_macos_battery_sample(Some("InternalBattery"), Some(4000), Some(5000), Some(false)),
            Some((80, false))
        );
        assert_eq!(
            parse_macos_battery_sample(Some("InternalBattery"), Some(120), Some(100), Some(true)),
            Some((100, true))
        );
        assert_eq!(
            parse_macos_battery_sample(Some("UPS"), Some(100), Some(100), Some(false)),
            None
        );
        assert_eq!(
            parse_macos_battery_sample(None, Some(80), Some(100), Some(false)),
            None
        );
        assert_eq!(
            parse_macos_battery_sample(Some("InternalBattery"), Some(-1), Some(100), Some(false)),
            None
        );
        assert_eq!(
            parse_macos_battery_sample(Some("InternalBattery"), Some(50), Some(0), Some(false)),
            None
        );
        assert_eq!(
            parse_macos_battery_sample(Some("InternalBattery"), Some(50), Some(100), None),
            None
        );
    }
}
