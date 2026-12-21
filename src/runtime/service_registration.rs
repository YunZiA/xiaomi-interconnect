//! 应用对外公布的业务线路标识与能力配置，SDK 不解释这些业务载荷。

use crate::continuity::wire::sync_frame::BusinessServiceInfoFrame;

/// 保留现有桌面业务的 Lyra 扩展线路值；空记录与载荷记录成对出现。
pub(super) fn legacy_mdns_extensions() -> Vec<(u8, Vec<u8>)> {
    vec![(0x26, Vec::new()), (0x26, vec![0x04, 0xd4, 0x20, 0x56, 0x5b])]
}

/// 按当前流转分项开关生成本机对外宣告的 `business_services` 列表：
/// - `universalClipboard` / `UniversalClipboard`、`CrossFileShare` 与 `shared_channel` 始终保留，供基础互联业务协商；
/// - `notification_relay_enabled == false` 时隐藏 `notifi_trans` / `NotificationTrans`；
/// - `mirror_relay_enabled == false` 时隐藏 `cast`、`miplayService` 与 `miHandoff`。
pub fn linux_pc_business_services_for(
    notification_relay_enabled: bool,
    mirror_relay_enabled: bool,
) -> Vec<BusinessServiceInfoFrame> {
    let mut services = vec![
        BusinessServiceInfoFrame {
            service_name: "universalClipboard".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "UniversalClipboard".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "milyraShare".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "00270525".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "00270525".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShare".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShare".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShareTransfer".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miLyraShareTransfer".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miShareBasic".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miShareBasic".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1, 1, 0, 1, 0x12, 0, 0, 1, 3],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "com.miui.mishare.connectivity.ExpressChannel".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "com.miui.mishare.connectivity.ExpressChannel".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miOneHopShareBasic".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miOneHopShareAdvance".to_owned(),
            package_name: "com.miui.mishare.connectivity".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "CrossFileShare".to_owned(),
            package_name: "com.xiaomi.mirror".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "synergy".to_owned(),
            package_name: "com.xiaomi.mirror".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "synergy".to_owned(),
            package_name: "pcmanager".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "shared_channel".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "miMessenger".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "DistDatabaseService".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "aiAction".to_owned(),
            package_name: "com.milink.service".to_owned(),
            service_data: vec![1],
            flag: 0,
            customized_app_name: String::new(),
        },
        BusinessServiceInfoFrame {
            service_name: "UpgradeContinuityService".into(),
            package_name: "com.milink.service".into(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        },
    ];
    if mirror_relay_enabled {
        services.extend([
            BusinessServiceInfoFrame {
                service_name: "cast".to_owned(),
                package_name: "com.xiaomi.mirror".to_owned(),
                service_data: vec![0x0C, 0xDD, 0xBD, 0xFC],
                flag: 0,
                customized_app_name: String::new(),
            },
            BusinessServiceInfoFrame {
                service_name: "miHandoff".to_owned(),
                package_name: "com.milink.service".to_owned(),
                service_data: vec![1],
                flag: 0,
                customized_app_name: String::new(),
            },
            BusinessServiceInfoFrame {
                service_name: "miplayService".to_owned(),
                package_name: "com.milink.service".to_owned(),
                service_data: vec![1],
                flag: 0,
                customized_app_name: String::new(),
            },
        ]);
    }
    if notification_relay_enabled {
        services.extend([
            BusinessServiceInfoFrame {
                service_name: "notifi_trans".into(),
                package_name: "com.milink.service".into(),
                service_data: vec![0x35, 0x01, 0x01, 0x03],
                flag: 1,
                customized_app_name: String::new(),
            },
            BusinessServiceInfoFrame {
                service_name: "NotificationTrans".into(),
                package_name: "com.milink.service".into(),
                service_data: vec![0x35, 0x01, 0x01, 0x03],
                flag: 1,
                customized_app_name: String::new(),
            },
            BusinessServiceInfoFrame {
                service_name: "NotificationTrans".into(),
                package_name: "pcmanager".into(),
                service_data: vec![0x35, 0x01, 0x01, 0x03],
                flag: 1,
                customized_app_name: String::new(),
            },
        ]);
    }
    services
}

#[cfg(test)]
mod switch_filter_tests {
    use super::linux_pc_business_services_for;

    #[test]
    fn business_services_respect_notification_and_mirror_switches() {
        let all = linux_pc_business_services_for(true, true);
        assert!(all.iter().any(|s| s.service_name == "cast"));
        assert!(all.iter().any(|s| s.service_name == "miplayService"));
        assert!(all.iter().any(|s| s.service_name == "notifi_trans"));

        let no_mirror = linux_pc_business_services_for(true, false);
        assert!(!no_mirror.iter().any(|s| s.service_name == "cast"));
        assert!(!no_mirror.iter().any(|s| s.service_name == "miplayService"));
        assert!(!no_mirror.iter().any(|s| s.service_name == "miHandoff"));
        assert!(no_mirror.iter().any(|s| s.service_name == "CrossFileShare"));
        assert!(no_mirror.iter().any(|s| s.service_name == "notifi_trans"));

        let no_notify = linux_pc_business_services_for(false, true);
        assert!(!no_notify.iter().any(|s| s.service_name == "notifi_trans"));
        assert!(!no_notify.iter().any(|s| s.service_name == "NotificationTrans"));
        assert!(no_notify.iter().any(|s| s.service_name == "cast"));
        assert!(no_notify.iter().any(|s| s.service_name == "shared_channel"));
    }
}
