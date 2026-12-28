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

/// 判断退出临时热点后是否允许拉回原 Wi-Fi。
///
/// 严格红线：只要检测到用户已手动切入其他 Wi-Fi（可见新 SSID、存在非 P2P IPv4 或
/// `CoreWLAN serviceActive` 仍为激活态），必须返回 `false`，绝不把电脑强行抢回旧 Wi-Fi。
fn should_reconnect_previous(
    was_connected: bool,
    previous: Option<&str>,
    current: Option<&str>,
    joined: &str,
    has_other_ipv4: bool,
    service_active: bool,
) -> bool {
    if !was_connected || has_other_ipv4 || service_active {
        return false;
    }
    let Some(prev) = previous else {
        return false;
    };
    if prev == joined {
        return false;
    }
    // 当前仍有明确 SSID（无论是原网还是用户新切的网络）时绝不强行重连。
    current.is_none()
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

/// 查询原接口当前是否仍关联在任一 Wi-Fi 服务上（即使缺少定位权限遮蔽了 SSID）。
fn interface_service_active(iface_name: &str) -> Option<bool> {
    let mut active = None;
    let ok = with_active_interface(iface_name, |iface| {
        let flag: Bool = unsafe { msg_send![iface, serviceActive] };
        active = Some(flag.as_bool());
    });
    ok.then_some(active).flatten()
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
        let can_reconnect = || {
            let Some(service_active) = interface_service_active(iface) else {
                return false;
            };
            should_reconnect_previous(
                self.was_connected,
                Some(previous),
                preferred_lan_ssid().as_deref(),
                &self.joined_ssid,
                has_non_p2p_ipv4(iface, self.peer_ipv4),
                service_active,
            )
        };
        let deadline = Instant::now() + RESTORE_GRACE_BUDGET;
        while Instant::now() < deadline {
            if !can_reconnect() {
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if can_reconnect() {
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
    fn never_hijack_user_manually_switched_wifi_when_reconnecting() {
        // 用户已切到新 Wi-Fi（SSID 可见）：绝不抢回旧网
        assert!(!should_reconnect_previous(
            true,
            Some("original"),
            Some("user-new-wifi"),
            "temp",
            false,
            false,
        ));
        // 无定位权限隐藏了 SSID，但网卡已关联到其他网络（service_active = true）：绝不抢回旧网
        assert!(!should_reconnect_previous(
            true,
            Some("original"),
            None,
            "temp",
            false,
            true,
        ));
        // 已持有非 P2P 网段 IPv4：说明已连上其他网络，绝不抢回旧网
        assert!(!should_reconnect_previous(
            true,
            Some("original"),
            None,
            "temp",
            true,
            false,
        ));
        // 会话前本就未连网：不主动连网
        assert!(!should_reconnect_previous(
            false,
            Some("original"),
            None,
            "temp",
            false,
            false,
        ));
        // 拆除临时热点后确实处于空闲断开态：允许恢复原 Wi-Fi
        assert!(should_reconnect_previous(
            true,
            Some("original"),
            None,
            "temp",
            false,
            false,
        ));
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
