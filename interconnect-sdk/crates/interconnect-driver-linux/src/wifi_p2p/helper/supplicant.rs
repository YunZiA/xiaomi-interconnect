//! 使用 wpa_supplicant 控制接口在独立管理设备上恢复客户端组。
//! 依据上游 wpa_supplicant 2.11 的 p2p_ctrl_group_add_persistent 和 wpas_start_p2p_client，
//! mode=0、disabled=2 的凭据模板会复制到新组。这里从不保存配置、选择主网或发起 WPS。

use super::{Failure, Request};
use std::fmt::Write;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::time::Duration;

pub(super) trait Control {
    fn query(&self, command: &str) -> Result<String, Failure>;

    fn apply(&self, command: &str) -> Result<(), Failure> {
        if self.query(command)? == "OK" { Ok(()) } else { Err(Failure::Control) }
    }
}

pub(super) struct Socket(UnixDatagram);

impl Socket {
    pub fn open(interface: &str) -> Result<Self, Failure> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let path = format!("/run/wpa_supplicant/{interface}");
        let metadata = std::fs::symlink_metadata(&path).map_err(|_| Failure::Control)?;
        if metadata.uid() != 0 || !metadata.file_type().is_socket() { return Err(Failure::Unsafe) }
        let name = uuid::Uuid::new_v4();
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).map_err(|_| Failure::Control)?;
        let socket = UnixDatagram::bind_addr(&addr).map_err(|_| Failure::Control)?;
        let deadline = Some(Duration::from_millis(800));
        socket.set_write_timeout(deadline).map_err(|_| Failure::Control)?;
        socket.set_read_timeout(deadline).map_err(|_| Failure::Control)?;
        socket.connect(path).map_err(|_| Failure::Control)?;
        Ok(Self(socket))
    }
}

impl Control for Socket {
    fn query(&self, command: &str) -> Result<String, Failure> {
        self.0.send(command.as_bytes()).map_err(|_| Failure::Control)?;
        let mut reply = [0u8; 4096];
        let size = self.0.recv(&mut reply).map_err(|_| Failure::Control)?;
        let text = std::str::from_utf8(&reply[..size]).map_err(|_| Failure::Control)?.trim_end_matches('\n');
        if text == "FAIL" || text == "UNKNOWN COMMAND" || size == reply.len() {
            return Err(Failure::Control);
        }
        Ok(text.to_owned())
    }
}

fn ssid_hex(ssid: &str) -> String {
    let mut encoded = String::with_capacity(ssid.len() * 2);
    for byte in ssid.bytes() {
        write!(encoded, "{byte:02x}").unwrap();
    }
    encoded
}

/// 只删除本次 ADD_NETWORK 返回的临时模板。控制套接字始终绑定到原服务实例。
struct Template<'a, C: Control> {
    management: &'a C,
    id: u32,
}

impl<C: Control> Drop for Template<'_, C> {
    fn drop(&mut self) {
        let _ = self.management.apply(&format!("REMOVE_NETWORK {}", self.id));
    }
}

pub(super) fn start<C: Control>(control: &C, request: &Request<'_>, active: impl Fn() -> bool) -> Result<(), Failure> {
    // 无独立组接口时 wpas_p2p_get_group_iface 可能复用主网，必须在下发凭据前拒绝。
    if control.query("GET p2p_no_group_iface")? != "0" || !active() {
        return Err(Failure::Unsafe);
    }
    // wpas_p2p_create_iface 仅凭 P2P_CONCURRENT 仍可能选用主接口。要求驱动强制分离。
    let flags = control.query("DRIVER_FLAGS")?;
    if !flags.lines().any(|flag| matches!(flag, "P2P_MGMT_AND_NON_P2P" | "P2P_DEDICATED_INTERFACE")) {
        return Err(Failure::Unsafe);
    }
    let id = control.query("ADD_NETWORK")?.parse::<u32>().map_err(|_| Failure::Control)?;
    let _template = Template { management: control, id };
    let set = |key: &str, value: &str| control.apply(&format!("SET_NETWORK {id} {key} {value}"));
    set("disabled", "2")?;
    set("mode", "0")?;
    set("ssid", &ssid_hex(request.ssid))?;
    set("key_mgmt", "WPA-PSK")?;
    if !request.bssid.is_empty() {
        set("bssid", request.bssid)?;
    }
    if request.password.len() == 64 {
        set("psk", request.password)?;
    } else {
        set("psk", &format!("\"{}\"", request.password))?;
    }
    let mut command = format!("P2P_GROUP_ADD persistent={id}");
    if request.frequency != 0 {
        write!(command, " freq={}", request.frequency).unwrap();
    }
    // 2.11 起可在创建客户端组时约束实际关联目标，旧版本在 COMPLETED 后核对。
    if !request.bssid.is_empty() {
        let version = control.query("GET version")?;
        if version.strip_prefix("2.").and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|v| v.parse::<u32>().ok()).is_some_and(|minor| minor >= 11)
        {
            write!(command, " go_bssid={}", request.bssid).unwrap();
        }
    }
    if !active() || control.query("GET p2p_no_group_iface")? != "0" {
        return Err(Failure::Unsafe);
    }
    control.apply(&command).map_err(|_| Failure::Join)
}

/// 新组应只有由模板复制的一个网络。拒绝接管其他会话的接口。
pub(super) fn matches_network(control: &impl Control, ssid: &str) -> Result<bool, Failure> {
    let list = control.query("LIST_NETWORKS")?;
    let mut networks = list.lines().skip(1);
    let id = networks.next().and_then(|row| row.split('\t').next()).and_then(|s| s.parse::<u32>().ok());
    let Some(id) = id.filter(|_| networks.next().is_none()) else { return Ok(false) };
    let name = control.query(&format!("GET_NETWORK {id} ssid"))?;
    Ok(name.strip_prefix('"').and_then(|s| s.strip_suffix('"')) == Some(ssid) || name == ssid_hex(ssid))
}

pub(super) fn completed(status: &str, request: &Request<'_>) -> Result<bool, Failure> {
    let field = |key: &str| status.lines().find_map(|line| line.strip_prefix(key));
    if field("wpa_state=") != Some("COMPLETED") { return Ok(false) }
    if !field("key_mgmt=").is_some_and(|key| key == "WPA2-PSK" || key == "WPA2-PSK-SHA256")
        || (!request.bssid.is_empty() && !field("bssid=").is_some_and(|b| b.eq_ignore_ascii_case(request.bssid)))
        || (request.frequency != 0 && field("freq=").and_then(|n| n.parse().ok()) != Some(request.frequency))
    {
        return Err(Failure::Mismatch);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fixture {
        calls: RefCell<Vec<String>>,
        unsafe_primary: bool,
        shared_only: bool,
        reject: bool,
    }

    impl Control for Fixture {
        fn query(&self, cmd: &str) -> Result<String, Failure> {
            self.calls.borrow_mut().push(cmd.into());
            Ok(match cmd {
                "GET p2p_no_group_iface" if self.unsafe_primary => "1",
                "GET p2p_no_group_iface" => "0",
                "GET version" => "2.11",
                "DRIVER_FLAGS" if self.shared_only => "P2P_CONCURRENT\nDEDICATED_P2P_DEVICE",
                "DRIVER_FLAGS" => "P2P_CONCURRENT\nP2P_MGMT_AND_NON_P2P\nDEDICATED_P2P_DEVICE",
                "ADD_NETWORK" => "27",
                "LIST_NETWORKS" => "network id / ssid / bssid / flags\n3\tDIRECT-sample\tany\t[CURRENT]",
                "GET_NETWORK 3 ssid" => "\"DIRECT-sample\"",
                _ if self.reject && cmd.starts_with("P2P_GROUP_ADD") => return Err(Failure::Control),
                _ => "OK",
            }.into())
        }
    }

    fn request() -> Request<'static> {
        Request { primary: "wifi-test", ssid: "DIRECT-sample", password: "sample fixture", bssid: "02:00:00:00:00:01",
            frequency: 2412, local: [10, 99, 10, 2].into(), peer: [10, 99, 10, 1].into() }
    }

    #[test]
    fn preprovisioned_client_joins_once_and_releases_template_on_refusal_too() {
        for reject in [false, true] {
            let fixture = Fixture { reject, ..Default::default() };
            assert_eq!(start(&fixture, &request(), || true).is_err(), reject);
            let calls = fixture.calls.borrow();
            assert_eq!(calls.iter().filter(|c| c.starts_with("P2P_GROUP_ADD")).count(), 1);
            assert!(calls.iter().any(|c| c == "P2P_GROUP_ADD persistent=27 freq=2412 go_bssid=02:00:00:00:00:01"));
            assert!(calls.iter().any(|c| c == "SET_NETWORK 27 mode 0"));
            assert!(calls.iter().any(|c| c == "SET_NETWORK 27 psk \"sample fixture\""));
            assert_eq!(calls.last().unwrap(), "REMOVE_NETWORK 27");
            assert!(!calls.iter().any(|c| c.starts_with("SELECT_NETWORK") || c.starts_with("SAVE_CONFIG")));
        }
    }

    #[test]
    fn refuses_primary_reuse_and_revocation_before_group_add() {
        let unsafe_device = Fixture { unsafe_primary: true, ..Default::default() };
        assert_eq!(start(&unsafe_device, &request(), || true), Err(Failure::Unsafe));
        assert_eq!(unsafe_device.calls.borrow().len(), 1);
        let shared = Fixture { shared_only: true, ..Default::default() };
        assert_eq!(start(&shared, &request(), || true), Err(Failure::Unsafe));
        assert!(!shared.calls.borrow().iter().any(|c| c == "ADD_NETWORK"));
        let fixture = Fixture::default();
        assert_eq!(start(&fixture, &request(), || !fixture.calls.borrow().iter().any(|c| c == "ADD_NETWORK")), Err(Failure::Unsafe));
        assert_eq!(fixture.calls.borrow().last().unwrap(), "REMOVE_NETWORK 27");
        assert!(!fixture.calls.borrow().iter().any(|c| c.starts_with("P2P_GROUP_ADD")));
    }

    #[test]
    fn rejects_another_group_wrong_bssid_channel_and_incomplete_association() {
        let fixture = Fixture::default();
        assert!(matches_network(&fixture, request().ssid).unwrap());
        assert!(!matches_network(&fixture, "DIRECT-other").unwrap());
        assert_eq!(completed("wpa_state=ASSOCIATING", &request()), Ok(false));
        let status = "wpa_state=COMPLETED\nbssid=02:00:00:00:00:01\nfreq=2412\nkey_mgmt=WPA2-PSK";
        assert_eq!(completed(status, &request()), Ok(true));
        assert_eq!(completed(status, &Request { frequency: 5180, ..request() }), Err(Failure::Mismatch));
        assert_eq!(completed(status, &Request { bssid: "02:00:00:00:00:02", ..request() }), Err(Failure::Mismatch));
    }
}
