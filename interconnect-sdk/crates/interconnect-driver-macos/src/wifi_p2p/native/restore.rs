//! 只回收当前租约确实关联过的临时热点，保留既有首选项和用户主动选择的其他网络。

use super::{
    corewlan_default_interface, has_non_p2p_ipv4, interface_ipv4s, is_p2p_client_ipv4,
    nsstring_to_string, run_command_bounded, P2pMacosGuard, COMMAND_TIMEOUT, RESTORE_GRACE_BUDGET,
};
use crate::network::preferred_lan_ssid;
use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyObject, Bool};
use std::process::Command;
use std::time::{Duration, Instant};

// 仅信任可识别的完整输出。权限拒绝、格式变化及非 UTF-8 名称均保留原设置。
fn absent_from_preferences(output: &str, iface: &str, ssid: &str) -> bool {
    let mut lines = output.lines();
    lines.next() == Some(format!("Preferred networks on {iface}:").as_str())
        && lines.all(|line| line.strip_prefix('\t').is_some_and(|name| name.trim() != ssid))
}

pub(super) fn is_unsaved(iface: &str, ssid: &str, active: &dyn Fn() -> bool) -> bool {
    let mut command = Command::new("/usr/sbin/networksetup");
    command.args(["-listpreferredwirelessnetworks", iface]);
    run_command_bounded(command, COMMAND_TIMEOUT, active).is_ok_and(|output| {
        output.status.success()
            && output.stderr.is_empty()
            && std::str::from_utf8(&output.stdout)
                .is_ok_and(|list| absent_from_preferences(list, iface, ssid))
    })
}

fn should_disconnect(
    previous: Option<&str>,
    current: Option<&str>,
    target: &str,
    new_lease: bool,
) -> bool {
    previous != Some(target) && current.map_or(new_lease, |ssid| ssid == target)
}

/// 只允许操作原来的接口。用户关闭 Wi-Fi 或系统换了接口时，放弃后续恢复动作。
fn with_active_interface(iface_name: &str, action: impl FnOnce(*mut AnyObject)) -> bool {
    autoreleasepool(|_| {
        let Some(iface) = corewlan_default_interface() else {
            return false;
        };
        let name: *mut AnyObject = unsafe { msg_send![iface, interfaceName] };
        let power: Bool = unsafe { msg_send![iface, powerOn] };
        if !power.as_bool() || nsstring_to_string(name).as_deref() != Some(iface_name) {
            return false;
        }
        action(iface);
        true
    })
}

impl P2pMacosGuard {
    pub(super) fn restore(&self) {
        if !self.association_attempted || self.previous_ssid.as_ref() == Some(&self.joined_ssid) {
            return;
        }
        let iface = &self.iface_name;
        if self.temporary_preference {
            let mut remove = Command::new("/usr/sbin/networksetup");
            remove.args(["-removepreferredwirelessnetwork", iface, &self.joined_ssid]);
            let _ = run_command_bounded(remove, COMMAND_TIMEOUT, &|| true);
        }
        if !with_active_interface(iface, |interface| {
            // 无定位权限时可能读不到 SSID，必须同时具备关联成功和新增 GO 租约的证据。
            let new_lease = self.associated
                && !self.had_p2p_address
                && !has_non_p2p_ipv4(iface, self.peer_ipv4)
                && interface_ipv4s(iface)
                    .into_iter()
                    .any(|ip| is_p2p_client_ipv4(ip, self.peer_ipv4));
            if should_disconnect(
                self.previous_ssid.as_deref(),
                preferred_lan_ssid().as_deref(),
                &self.joined_ssid,
                new_lease,
            ) {
                let _: () = unsafe { msg_send![interface, disassociate] };
            }
        }) || !self.was_connected
        {
            return;
        }

        let Some(previous) = self.previous_ssid.as_deref() else {
            return;
        };
        let idle = || {
            with_active_interface(iface, |_| {})
                && preferred_lan_ssid().is_none()
                && !has_non_p2p_ipv4(iface, self.peer_ipv4)
        };
        let deadline = Instant::now() + RESTORE_GRACE_BUDGET;
        while Instant::now() < deadline {
            if !idle() {
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if idle() {
            // 仅尝试原网络的系统已存凭据，绝不切换射频或为恢复另行索取口令。
            let mut reconnect = Command::new("/usr/sbin/networksetup");
            reconnect.args(["-setairportnetwork", iface, previous]);
            let _ = run_command_bounded(reconnect, COMMAND_TIMEOUT, &|| true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_manual_and_unidentified_networks_are_preserved() {
        for current in [Some("original"), Some("manual"), None] {
            assert!(!should_disconnect(Some("original"), current, "temp", false));
        }
        assert!(!should_disconnect(Some("temp"), Some("temp"), "temp", true));
        assert!(!should_disconnect(None, Some("manual"), "temp", true));
        assert!(should_disconnect(Some("original"), Some("temp"), "temp", false));
        assert!(should_disconnect(None, None, "temp", true));
    }

    #[test]
    fn never_remove_saved_networks_or_unknown_preference_lists() {
        let list = "Preferred networks on test0:\n\toriginal\n\tmanual\n";
        assert!(absent_from_preferences(list, "test0", "temp"));
        assert!(!absent_from_preferences(list, "test0", "manual"));
        assert!(!absent_from_preferences(list, "other", "temp"));
        assert!(!absent_from_preferences("denied", "test0", "temp"));
        assert!(!absent_from_preferences("", "test0", "temp"));
    }
}
