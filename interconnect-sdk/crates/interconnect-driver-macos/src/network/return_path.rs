//! 用户主动连接临时 Wi-Fi 时，仅在内存中保留原接口和名称。关闭时按需使用系统已存凭据回连。

use super::{corewlan_wifi_interface_name, ipv4_interfaces, preferred_lan_ssid, run_command_bounded};
use anyhow::{ensure, Result};
use objc2::{msg_send, rc::autoreleasepool, runtime::{AnyClass, AnyObject, Bool}};
use std::{process::Command, time::Duration};

/// 一次性恢复线索。没有原 SSID 或用户后续更换了网络时，不可猜测应该连接哪个网络。
pub struct WifiReturnPath {
    iface: String,
    previous: String,
    temporary: String,
}

impl WifiReturnPath {
    /// 在用户发起关联前调用。定位权限不足、未连网或已在目标网络时返回 `None`。
    pub fn capture(temporary: &str) -> Option<Self> {
        let previous = preferred_lan_ssid()?;
        let temporary = temporary.trim();
        if temporary.is_empty() || previous == temporary {
            return None;
        }
        Some(Self {
            iface: corewlan_wifi_interface_name()?,
            previous,
            temporary: temporary.to_owned(),
        })
    }

    fn eligible(&self, iface: Option<&str>, current: Option<&str>, idle: bool) -> bool {
        iface == Some(self.iface.as_str())
            && current.map_or(idle, |name| name == self.temporary)
    }

    /// 仅对仍在临时网络或空闲的原接口发起一次回连。执行期间继续响应会话撤销。
    pub fn restore(self, cancelled: &(dyn Fn() -> bool + Send + Sync)) -> Result<()> {
        if cancelled() {
            return Ok(());
        }
        let idle = autoreleasepool(|_| {
            let cls = AnyClass::get(c"CWWiFiClient")?;
            let client: *mut AnyObject = unsafe { msg_send![cls, sharedWiFiClient] };
            if client.is_null() { return None; }
            let iface: *mut AnyObject = unsafe { msg_send![client, interface] };
            if iface.is_null() { return None; }
            let power: Bool = unsafe { msg_send![iface, powerOn] };
            if !power.as_bool() { return None; }
            let channel: *mut AnyObject = unsafe { msg_send![iface, wlanChannel] };
            Some(channel.is_null())
        });
        let Some(no_channel) = idle else { return Ok(()) };
        let idle = no_channel && ipv4_interfaces().is_ok_and(|interfaces| {
            !interfaces.iter().any(|iface| iface.name == self.iface)
        });
        if !self.eligible(
            corewlan_wifi_interface_name().as_deref(),
            preferred_lan_ssid().as_deref(),
            idle,
        ) {
            return Ok(());
        }
        let mut command = Command::new("/usr/sbin/networksetup");
        command.args(["-setairportnetwork", &self.iface, &self.previous]);
        let result = run_command_bounded(command, Duration::from_secs(5), cancelled)?;
        ensure!(result.status.success() && super::macos_networksetup_output_error(
            &String::from_utf8_lossy(&result.stdout), &String::from_utf8_lossy(&result.stderr), true,
        ).is_none(), "系统未能恢复原 Wi-Fi");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_path_only_applies_to_unchanged_temporary_or_idle_interface() {
        let path = WifiReturnPath {
            iface: "test0".into(), previous: "original".into(), temporary: "temp".into(),
        };
        assert!(path.eligible(Some("test0"), Some("temp"), false));
        assert!(path.eligible(Some("test0"), None, true));
        assert!(!path.eligible(Some("test0"), None, false));
        assert!(!path.eligible(Some("test0"), Some("manual"), true));
        assert!(!path.eligible(Some("test1"), Some("temp"), false));
        assert!(!path.eligible(None, None, true));
        path.restore(&|| true).unwrap();
    }
}
