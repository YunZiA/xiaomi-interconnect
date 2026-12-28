//! 逻辑通道服务分类。WLAN 入站与出站使用同一份兼容规则。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportedLogicalService {
    MessageCenter,
    UniversalClipboard,
    DistDatabase,
    MiShare,
    CrossFileShare,
    Plugin,
}

pub fn supported_logical_service(service_name: &str) -> Option<SupportedLogicalService> {
    use SupportedLogicalService::*;
    let bare = service_name.rsplit(':').next().unwrap_or(service_name);
    if matches!(
        bare,
        "shared_channel"
            | "deviceprofile"
            | "ringfind"
            | "miMessenger"
            | "miHandoff"
            | "notifi_trans"
            | "NotificationTrans"
            | "aiAction"
            | "miplayService"
            | "cast"
            | "car-cast"
            | "RecentApps"
            | "LyraAccountApService"
            | "UpgradeContinuityService"
            | "mitrustservice"
            | "DistributedFile"
            | "DistributedFileServer"
    ) {
        return Some(Plugin);
    }
    if service_name == "00150323" {
        return Some(MessageCenter);
    }
    if matches!(bare, "universalClipboard" | "UniversalClipboard") {
        return Some(UniversalClipboard);
    }
    if bare == "DistDatabaseService" {
        return Some(DistDatabase);
    }
    if bare == "CrossFileShare" {
        return Some(CrossFileShare);
    }
    // 保留已实现的互传服务名称及历史别名；包名前缀 pcmanager 本身并不代表互传。
    if matches!(bare, "miLyraShare" | "milyraShare" | "miLyraShareTransfer"
        | "miShare" | "miShareBasic" | "mishare" | "ExpressChannel" | "com.miui.mishare.connectivity.ExpressChannel"
        | "miOneHopShare" | "miOneHopShareBasic" | "miOneHopShareAdvance" | "miNfcShare"
        | "00270525" | "00370E2E")
        || (bare == service_name && matches!(bare, "Transfer" | "Share")) {
        return Some(MiShare);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcmanager_prefix_does_not_classify_unrelated_business_as_file_transfer() {
        assert_eq!(supported_logical_service("pcmanager:synergy"), None);
        assert_eq!(supported_logical_service("pcmanager:OtherShareTransfer"), None);
        assert_eq!(supported_logical_service("fixture.application:Transfer"), None);
        assert_eq!(supported_logical_service("fixture.application:CrossFileShareExtra"), None);
        assert_eq!(
            supported_logical_service("pcmanager:miLyraShareTransfer"),
            Some(SupportedLogicalService::MiShare)
        );
        assert_eq!(
            supported_logical_service("pcmanager:universalClipboard"),
            Some(SupportedLogicalService::UniversalClipboard)
        );
        assert_eq!(
            supported_logical_service("com.xiaomi.hyperConnect:LyraAccountApService"),
            Some(SupportedLogicalService::Plugin)
        );
        assert_eq!(
            supported_logical_service("com.xiaomi.mirror:RecentApps"),
            Some(SupportedLogicalService::Plugin)
        );
        assert_eq!(
            supported_logical_service("com.milink.service:UpgradeContinuityService"),
            Some(SupportedLogicalService::Plugin)
        );
        assert_eq!(
            supported_logical_service("com.xiaomi.trustservice:mitrustservice"),
            Some(SupportedLogicalService::Plugin)
        );
    }
}
