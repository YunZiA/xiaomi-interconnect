//! 应用对外公布的业务线路标识与能力配置，SDK 不解释这些业务载荷。

use interconnect_core::sdk::BusinessServiceInfo;
use crate::host::config::AppConfig;
use crate::host::device_profile::DeviceMode;

mod macbook;

/// 主、副两种类型 21 共用同一份互传发现声明，避免设备角色切换使手机重新选择直连。
pub(super) fn other_pc_share() -> BusinessServiceInfo {
    BusinessServiceInfo {
        package_name: "com.miui.mishare.connectivity".into(),
        service_name: "miLyraShare".into(),
        flag: 1,
        ..Default::default()
    }
}

/// 仅在初始装配和主身份切换时调用。远程文件由电脑向手机打开控制和索引通道，
/// 不对外发布手机端的文件服务。切回其他身份时从配置恢复各项准入。
pub(super) fn configure_identity(host: &super::plugins::PluginHost, config: &AppConfig) -> anyhow::Result<()> {
    let other = config.device_mode == DeviceMode::OtherPc;
    let enabled = config.cross_device_flow_enabled;
    let registry = &host.registry;
    let notification = !other && enabled && config.notification_relay_enabled;
    host.notify_trans.set_relay_enabled(notification);
    host.set_mirror_relay_enabled(!other && enabled && config.mirror_relay_enabled);
    registry.set_enabled("NotificationTrans", notification)?;
    registry.set_enabled("universalClipboard", enabled && config.clipboard_sync_enabled)?;
    registry.set_enabled("miShareBasic", enabled)?;
    registry.set_enabled("CrossFileShare", !other && enabled)?;
    for name in [
        "com.milink.service:miMessenger", "com.milink.service:shared_channel",
        "com.milink.service:DistDatabaseService", "com.xiaomi.hyperConnect:LyraAccountApService",
        "com.xiaomi.mirror:RecentApps", crate::services::upgrade_continuity::SERVICE,
    ] {
        registry.set_enabled(name, !other)?;
    }
    Ok(())
}

pub(super) fn business_services(config: &AppConfig) -> Vec<BusinessServiceInfo> {
    let services = || linux_pc_business_services_for(
        config.cross_device_flow_enabled && config.notification_relay_enabled,
        config.cross_device_flow_enabled && config.mirror_relay_enabled,
        config.device_mode.supports_phone_unlock(),
    );
    match config.device_mode {
        DeviceMode::OtherPc => {
            let mut advertised = vec![other_pc_share()];
            if config.cross_device_flow_enabled && config.clipboard_sync_enabled {
                advertised.push(BusinessServiceInfo {
                    package_name: "com.milink.service".into(),
                    service_name: "universalClipboard".into(),
                    service_data: vec![1],
                    ..Default::default()
                });
            }
            advertised
        }
        DeviceMode::MacBook => macbook::services(services(), config.clipboard_sync_enabled),
        DeviceMode::XiaomiPc | DeviceMode::XiaomiPad => services(),
    }
}

/// 保留现有桌面业务的 Lyra 扩展线路值；空记录与载荷记录成对出现。
pub(super) fn legacy_mdns_extensions() -> Vec<(u8, Vec<u8>)> {
    vec![(0x26, Vec::new()), (0x26, vec![0x04, 0xd4, 0x20, 0x56, 0x5b])]
}

/// 按当前流转分项开关生成本机对外宣告的 `business_services` 列表：
/// - `universalClipboard` / `UniversalClipboard`、`CrossFileShare`、`shared_channel` 与 `LyraAccountApService` 始终保留，供基础互联与个人热点协商；
/// - `notification_relay_enabled == false` 时隐藏 `notifi_trans` / `NotificationTrans`；
/// - `mirror_relay_enabled == false` 时隐藏 `cast` 与 `miplayService`。
/// - 接续、AIoT 全量动作和键鼠协同尚未完整实现，不向对端宣告能力。
pub fn linux_pc_business_services_for(
    notification_relay_enabled: bool,
    mirror_relay_enabled: bool,
    phone_unlock_enabled: bool,
) -> Vec<BusinessServiceInfo> {
    let mut services = vec![
        BusinessServiceInfo {
            service_name: "universalClipboard".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "UniversalClipboard".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "milyraShare".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "00270525".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "00270525".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miLyraShare".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miLyraShare".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miLyraShareTransfer".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miLyraShareTransfer".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miShareBasic".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miShareBasic".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "com.miui.mishare.connectivity.ExpressChannel".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "com.miui.mishare.connectivity.ExpressChannel".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miOneHopShareBasic".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miOneHopShareAdvance".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "CrossFileShare".to_owned(),
            package_name: "com.xiaomi.mirror".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "shared_channel".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "miMessenger".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "DistDatabaseService".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "UpgradeContinuityService".into(),
            package_name: "com.milink.service".into(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfo {
            service_name: "LyraAccountApService".to_owned(),
            package_name: "com.xiaomi.hyperConnect".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
    ];
    if mirror_relay_enabled {
        services.extend([
            BusinessServiceInfo {
                service_name: "cast".to_owned(),
                package_name: "com.xiaomi.mirror".to_owned(),
                service_data: vec![0x0C, 0xDD, 0xBD, 0xFC],
                flag: 0,
                customized_app_name: String::new(),
            },
            BusinessServiceInfo {
                service_name: "miplayService".to_owned(),
                package_name: "com.milink.service".to_owned(),
                service_data: vec![1],
                flag: 0,
                customized_app_name: String::new(),
            },
            BusinessServiceInfo {
                service_name: "RecentApps".to_owned(),
                package_name: "com.xiaomi.mirror".to_owned(),
                service_data: vec![1],
                flag: 0,
                customized_app_name: String::new(),
            },
        ]);
    }
    if notification_relay_enabled {
        services.extend([
            BusinessServiceInfo {
                service_name: "notifi_trans".into(),
                package_name: "com.milink.service".into(),
                service_data: vec![0x35, 0x01, 0x01, 0x03],
                flag: 1,
                customized_app_name: String::new(),
            },
            BusinessServiceInfo {
                service_name: "NotificationTrans".into(),
                package_name: "com.milink.service".into(),
                service_data: vec![0x35, 0x01, 0x01, 0x03],
                flag: 1,
                customized_app_name: String::new(),
            },
            BusinessServiceInfo {
                service_name: "NotificationTrans".into(),
                package_name: "pcmanager".into(),
                service_data: vec![0x35, 0x01, 0x01, 0x03],
                flag: 1,
                customized_app_name: String::new(),
            },
        ]);
    }
    if phone_unlock_enabled {
        services.push(BusinessServiceInfo {
            service_name: "mitrustservice".to_owned(),
            package_name: "com.xiaomi.trustservice".to_owned(),
            service_data: vec![0xfe, 0x02, 0xfe, 0x0b],
            flag: 0,
            customized_app_name: String::new(),
        });
    }
    services
}

#[cfg(test)]
mod switch_filter_tests {
    use super::linux_pc_business_services_for;

    #[test]
    fn business_services_respect_notification_and_mirror_switches() {
        let all = linux_pc_business_services_for(true, true, true);
        assert!(!all.iter().any(|service| service.service_name == "synergy"));
        assert!(!all.iter().any(|service| service.service_name == "miHandoff"));
        assert!(!all.iter().any(|service| service.service_name == "aiAction"));
        assert!(all.iter().any(|s| s.service_name == "cast"));
        assert!(all.iter().any(|s| s.service_name == "miplayService"));
        assert!(all.iter().any(|s| {
            s.service_name == "RecentApps" && s.package_name == "com.xiaomi.mirror"
        }));
        assert!(all.iter().any(|s| s.service_name == "notifi_trans"));
        assert!(all.iter().any(|s| {
            s.service_name == "LyraAccountApService"
                && s.package_name == "com.xiaomi.hyperConnect"
        }));
        assert!(all.iter().any(|s| {
            s.service_name == "mitrustservice"
                && s.package_name == "com.xiaomi.trustservice"
                && s.service_data == [0xfe, 0x02, 0xfe, 0x0b]
        }));

        let no_mirror = linux_pc_business_services_for(true, false, true);
        assert!(!no_mirror.iter().any(|s| s.service_name == "cast"));
        assert!(!no_mirror.iter().any(|s| s.service_name == "miplayService"));
        assert!(!no_mirror.iter().any(|s| s.service_name == "miHandoff"));
        assert!(no_mirror.iter().any(|s| s.service_name == "CrossFileShare"));
        assert!(no_mirror.iter().any(|s| s.service_name == "notifi_trans"));

        let no_notify = linux_pc_business_services_for(false, true, true);
        assert!(!no_notify.iter().any(|s| s.service_name == "notifi_trans"));
        assert!(!no_notify.iter().any(|s| s.service_name == "NotificationTrans"));
        assert!(no_notify.iter().any(|s| s.service_name == "cast"));
        assert!(no_notify.iter().any(|s| s.service_name == "shared_channel"));

        let without_trust = linux_pc_business_services_for(true, true, false);
        assert!(!without_trust.iter().any(|s| s.service_name == "mitrustservice"));
    }
}
