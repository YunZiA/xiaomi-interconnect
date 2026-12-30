//! MacBook 与电脑共用已实现的投屏、热点和通知业务，互传及剪贴板独立声明。

use super::{BusinessServiceInfo, DeviceMode};

pub(super) fn services(
    mut shared: Vec<BusinessServiceInfo>,
    clipboard_enabled: bool,
) -> Vec<BusinessServiceInfo> {
    shared.retain(|service| {
        !matches!(service.package_name.as_str(), "pcmanager" | "com.miui.mishare.connectivity")
            && service.service_name != "UniversalClipboard"
    });
    let service = |package: &str, name: &str, data: Vec<u8>| BusinessServiceInfo {
        service_name: name.to_owned(),
        package_name: package.to_owned(),
        service_data: data,
        flag: 0,
        customized_app_name: String::new(),
    };
    let app = DeviceMode::MacBook.mishare().app_id;
    // 小米互联服务 Mac 4.0.5 的静态样本仅确认发现载荷，数据通道不附加电脑兼容载荷。
    shared.push(service(app, "miLyraShare", 1u64.to_be_bytes().to_vec()));
    shared.push(service(app, "miLyraShareTransfer", Vec::new()));
    shared.push(service(app, "miShareBasic", Vec::new()));
    if clipboard_enabled {
        shared.push(service("com.milink.service", "universalClipboard", vec![1]));
    }
    shared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macbook_advertises_only_native_share_and_preserves_shared_switches() {
        let pc = super::super::linux_pc_business_services_for(false, true, true);
        let native = services(pc.clone(), true);
        let app = DeviceMode::MacBook.mishare().app_id;
        for name in ["miLyraShare", "miLyraShareTransfer", "miShareBasic"] {
            assert_eq!(native.iter().filter(|s| s.service_name == name && s.package_name == app).count(), 1);
        }
        assert!(!native.iter().any(|s| s.package_name == "pcmanager" || s.service_name == "NotificationTrans"));
        assert_eq!(native.iter().find(|s| s.service_name == "miLyraShare").unwrap().service_data, [0,0,0,0,0,0,0,1]);
        assert!(native.iter().any(|s| s.service_name == "universalClipboard" && s.package_name == "com.milink.service"));
        for name in ["cast", "miplayService", "LyraAccountApService", "shared_channel", "mitrustservice"] {
            assert!(native.iter().any(|s| s.service_name == name));
        }
        assert!(!services(pc, false).iter().any(|s| s.service_name.eq_ignore_ascii_case("universalClipboard")));
        let notify = services(super::super::linux_pc_business_services_for(true, false, false), false);
        for name in ["notifi_trans", "NotificationTrans"] {
            assert!(notify.iter().any(|s| s.service_name == name));
        }
        for name in ["cast", "miplayService", "RecentApps"] {
            assert!(!notify.iter().any(|s| s.service_name == name));
        }
    }
}
