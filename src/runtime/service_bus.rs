//! Runtime 装配层持有当前运行代次的会话端口。
pub use crate::continuity::session::service_events::*;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(crate) struct RuntimeServiceBus {
    current: Mutex<Option<(ServiceEventSink, Arc<XiaomiServiceCommandBus>)>>,
    pub(crate) wlan_count: Arc<std::sync::atomic::AtomicU64>,
}
impl RuntimeServiceBus {
    pub(crate) fn install(&self, events: ServiceEventSink, commands: Arc<XiaomiServiceCommandBus>) {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((old, _)) = current.replace((events, commands)) {
            old.close();
        }
    }
    pub(crate) fn clear(&self) {
        if let Some((events, _)) = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            events.close();
        }
    }
    pub(crate) fn events(&self) -> ServiceEventSink {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(events, _)| events.clone())
            .unwrap_or_default()
    }
    /// 原生回调只能向已装配且尚未停止的业务端口交付，不允许以空事件汇返回成功。
    pub(crate) fn active_events(&self) -> Option<ServiceEventSink> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .filter(|(_, bus)| !bus.is_stopped()).map(|(events, _)| events.clone())
    }
    pub(crate) fn send(&self, command: XiaomiServiceCommand) -> bool {
        let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, bus)) = current.as_ref() else {
            return false;
        };
        if bus.is_stopped() {
            return false;
        }
        bus.publish_command(command);
        true
    }
}

/// 从对端设备上报的 `business_services` 列表中提取可读中文能力标签。
/// 展示用能力标签的固定顺序（跨端剪贴板 → 小米互传 → 通知流转 → 响铃查找）。
///
/// 手机 `business_services` 的排列顺序因机型/系统版本而异，界面与持久化都必须按这个
/// 顺序输出，否则两台设备的徽章顺序会不一致（同一台设备重连后也可能变）。
pub const HUMAN_CAPABILITY_ORDER: [&str; 4] = ["跨端剪贴板", "小米互传", "通知流转", "响铃查找"];

pub fn extract_human_capabilities(
    services: &[crate::continuity::wire::sync_frame::BusinessServiceInfoFrame],
) -> Vec<String> {
    let mut present = [false; HUMAN_CAPABILITY_ORDER.len()];
    for s in services {
        let name = s.service_name.as_str();
        if name.eq_ignore_ascii_case("universalClipboard") {
            present[0] = true;
        } else if matches!(
            name,
            "miShareBasic" | "miLyraShare" | "miLyraShareTransfer" | "miOneHopShareBasic"
        ) {
            present[1] = true;
        } else if name == "NotificationTrans" || name == "notifi_trans" {
            present[2] = true;
        } else if name == "shared_channel" || name == "ringfind" {
            present[3] = true;
        }
    }
    HUMAN_CAPABILITY_ORDER
        .iter()
        .zip(present)
        .filter(|(_, present)| *present)
        .map(|(label, _)| (*label).to_string())
        .collect()
}

#[cfg(test)]
mod capability_order_tests {
    use super::extract_human_capabilities;
    use crate::continuity::wire::sync_frame::BusinessServiceInfoFrame;

    #[test]
    fn stop_token_is_scoped_to_service_generation() {
        let previous = super::ServiceStopToken::default();
        let worker = previous.clone();
        previous.request_stop();
        let next = super::ServiceStopToken::default();
        assert!(worker.is_stopped());
        assert!(!next.is_stopped());
    }

    fn service(name: &str) -> BusinessServiceInfoFrame {
        BusinessServiceInfoFrame {
            service_name: name.to_owned(),
            package_name: String::new(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        }
    }

    #[test]
    fn human_capabilities_follow_fixed_order() {
        let services = vec![
            service("ringfind"),
            service("universalClipboard"),
            service("notifi_trans"),
            service("miShareBasic"),
        ];
        assert_eq!(
            extract_human_capabilities(&services),
            vec!["跨端剪贴板", "小米互传", "通知流转", "响铃查找"]
        );
    }

    #[test]
    fn human_capabilities_ignore_unknown_and_duplicates() {
        let services = vec![
            service("miShareBasic"),
            service("miShareBasic"),
            service("someUnknownService"),
            service("UniversalClipboard"),
        ];
        assert_eq!(
            extract_human_capabilities(&services),
            vec!["跨端剪贴板", "小米互传"]
        );
    }

    #[test]
    fn claim_command_delivery_deduplicates_across_inbound_and_outbound_same_peer() {
        let tracker = super::XiaomiServiceConnectionTracker::default();
        assert!(tracker.claim_command_delivery("A1B2C3D4", Some("did-peer-1"), 42));
        // 同一设备经入站/出站或仅凭短 ID / DID 再次认领同一序号时必须被去重。
        assert!(!tracker.claim_command_delivery("a1b2c3d4", None, 42));
        assert!(!tracker.claim_command_delivery("", Some("did-peer-1"), 42));
        // 不同设备或不同序号不受影响。
        assert!(tracker.claim_command_delivery("B2C3D4E5", Some("did-peer-2"), 42));
        assert!(tracker.claim_command_delivery("A1B2C3D4", Some("did-peer-1"), 43));
    }
}
