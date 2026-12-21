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
    unsafe {
        GetSystemPowerStatus(&mut power).ok()?;
    }
    if power.BatteryLifePercent > 100 || power.BatteryFlag == 255 || power.BatteryFlag & 128 != 0 {
        return None;
    }
    Some((power.BatteryLifePercent, power.BatteryFlag & 8 != 0))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(crate) fn local_battery() -> Option<(u8, bool)> {
    None
}
