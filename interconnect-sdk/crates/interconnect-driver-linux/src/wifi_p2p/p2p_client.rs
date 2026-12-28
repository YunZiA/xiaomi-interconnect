//! 桌面进程不持有网络管理权限。仅为已获准的出站任务启动一次系统授权，
//! 授权后重新检查任务和主网，再通过管道提交一份入组请求。

use super::{client_request::{valid_bssid, valid_interface, Request}, concurrent_go::verify_primary_network_intact, nl80211};
use anyhow::{ensure, Context, Result};
use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PKEXEC: &str = "/usr/bin/pkexec";

fn helper() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.with_file_name("xiaomi-p2p-client");
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file() && meta.mode() & 0o111 != 0 && meta.mode() & 0o6022 == 0).then_some(path)
}

fn has_capability(bits: &str) -> bool {
    // CAP_NET_ADMIN 是 Linux capability.h 的第 12 位。
    u64::from_str_radix(bits.trim(), 16).is_ok_and(|set| set & (1 << 12) != 0)
}

/// 旧路径由 iw 创建接口，子进程 exec 后普通用户的有效能力不会自动继承。
/// 原生路径的探测只读，不访问受保护的控制套接字，也不唤起认证代理。
pub(super) fn probe(iface: &str) -> (bool, bool) {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |key: &str| status.lines().find_map(|line| line.strip_prefix(key)).unwrap_or("").trim();
    let iw = Path::new("/usr/sbin/iw");
    let can_elevate = has_capability(field("CapBnd:")) && field("NoNewPrivs:") == "0";
    let direct = iw.is_file() && (has_capability(field("CapAmb:"))
        || (
            // SAFETY: `libc::geteuid` 为无前置条件的只读 POSIX 系统调用，线程安全且无内存安全风险。
            unsafe { libc::geteuid() } == 0 && has_capability(field("CapEff:"))
        )
        || (can_elevate && iw_has_admin_capability()));
    let native = valid_interface(iface) && !iface.starts_with("p2p-")
        && iw.is_file() && Path::new("/usr/bin/ip").is_file() && helper().is_some()
        && can_elevate
        && Path::new(PKEXEC).metadata().is_ok_and(|m| m.uid() == 0 && m.mode() & 0o4001 == 0o4001)
        && fs::read_to_string("/proc/net/unix").is_ok_and(|table| {
            let control = format!("/run/wpa_supplicant/p2p-dev-{iface}");
            table.lines().any(|line| line.split_whitespace().nth(7) == Some(control.as_str()))
        })
        && authorization_available();
    (direct, native)
}

fn unavailable(text: &'static str) -> anyhow::Error {
    io::Error::new(io::ErrorKind::Unsupported, text).into()
}

/// 部分 GO 将自己的地址同时写入 local_ip 和 kcp_server，不能占用服务端地址。
pub(super) fn local_address(cfg: &P2pJoinConfig) -> Result<Ipv4Addr> {
    let supplied = cfg.local_ip.trim();
    let local = if supplied.is_empty() { None } else {
        Some(supplied.parse::<Ipv4Addr>().map_err(|_| unavailable("无效的并发入组地址"))?)
    };
    let Some(peer) = cfg.peer_ipv4 else { return Ok(local.unwrap_or(super::DEFAULT_P2P_CLIENT_IP)) };
    let [a, b, c, d] = peer.octets();
    let local = local.filter(|ip| *ip != peer).unwrap_or_else(|| Ipv4Addr::new(a, b, c, if d == 2 { 3 } else { 2 }));
    if local.octets()[..3] != [a, b, c] || matches!(local.octets()[3], 0 | 255) {
        return Err(unavailable("并发入组客户端地址与组主网段不符"));
    }
    Ok(local)
}

fn authorization_available() -> bool {
    let mut check = Command::new("/usr/bin/pkcheck");
    check.args(["--action-id", "org.freedesktop.policykit.exec", "--process", &std::process::id().to_string()])
        .stdin(Stdio::null());
    // pkcheck(1)：0 已允许，2 可请求用户认证；探测阶段不传 --allow-user-interaction。
    super::concurrent_go::run_bounded(check, Duration::from_secs(1), None)
        .is_ok_and(|out| matches!(out.status.code(), Some(0 | 2)))
}

fn iw_has_admin_capability() -> bool {
    // linux/capability.h 的 VFS_CAP_DATA：首字为标志，其后是低 32 位 permitted 掩码。
    let mut data = [0u8; 24];
    // SAFETY: 路径与属性名均为静态以 NUL 结尾的 C 字符串字面量，`data` 为长度 24 字节的有效可写栈缓冲区。
    let size = unsafe { libc::getxattr(c"/usr/sbin/iw".as_ptr(), c"security.capability".as_ptr(),
        data.as_mut_ptr().cast(), data.len()) };
    size >= 12 && data[0] & 1 != 0 && data[5] & 0x10 != 0
}

fn frequency(channel: u32) -> u32 {
    match nl80211::frequency_to_band_and_channel(channel) {
        Some(("bg", 14)) => 2484,
        Some(("bg", ch)) => 2407 + 5 * ch,
        Some(("a", ch)) => 5000 + 5 * ch,
        _ => 0,
    }
}

fn verify_primary(before: &PrimaryNetworkSnapshot, after: Option<&PrimaryNetworkSnapshot>, group: &str) -> Result<()> {
    verify_primary_network_intact(Some(before), after, group)?;
    let after = after.context("无法复核主网")?;
    ensure!(before.interface == after.interface && before.network_fingerprint == after.network_fingerprint,
        "主网已切换，撤销并发入组");
    if !before.local_addresses.iter().all(|ip| after.local_addresses.contains(ip)) {
        return Err(P2pPrimaryNetworkError::new(NetworkAnomaly::PrimaryIpv4Lost, "并发入组时主网地址丢失").into());
    }
    Ok(())
}

struct Lease {
    child: Option<Child>,
    _session: P2pSessionToken,
}

impl P2pJoinGuard for Lease {}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        drop(child.stdin.take());
        // 先关闭租约，让已提交的辅助进程自行清理。未完成的系统认证不能阻塞代次退出。
        let until = Instant::now() + Duration::from_secs(2);
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= until {
                // 系统认证代理可能仍在等待。不给特权进程发强制终止信号，避免打断回收。
                std::thread::spawn(move || { let _ = child.wait(); });
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn helper_failure(code: Option<i32>) -> anyhow::Error {
    match code {
        Some(126 | 127) => {
            tracing::debug!("Linux 原生 P2P 客户端未获得系统授权");
            unavailable("本次直连未获得系统授权")
        }
        Some(10) => {
            tracing::debug!("Linux 原生 P2P 客户端无法保证独立组接口");
            unavailable("无法保证独立的直连组接口")
        }
        Some(11) => {
            tracing::debug!("Linux 原生 P2P 管理设备拒绝控制请求");
            unavailable("原生直连管理设备不可用")
        }
        Some(13) => {
            tracing::debug!("Linux 原生 P2P 实际关联与手机入组参数不符");
            unavailable("实际关联与目标直连组不符")
        }
        Some(14) => P2pJoinError::new(P2pJoinResult::ConnectTimeout, "原生直连组关联超时").into(),
        Some(15) => {
            tracing::debug!("Linux 原生 P2P 客户端地址或对端路由不可用");
            unavailable("无法配置独立直连地址或路由")
        }
        _ => {
            tracing::debug!("Linux 原生 P2P 客户端入组失败");
            unavailable("原生直连组创建或关联失败")
        }
    }
}

impl Lease {
    fn reply(&mut self, budget: Duration, active: &dyn Fn() -> bool) -> Result<String> {
        let deadline = Instant::now() + budget;
        let child = self.child.as_mut().unwrap();
        let output = child.stdout.as_mut().unwrap();
        let mut line = String::new();
        loop {
            ensure!(active(), "并发入组许可已撤销");
            if Instant::now() >= deadline { return Err(helper_failure(Some(14))) }
            let mut fd = libc::pollfd { fd: output.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // 管道只有单一读者，限时等待以便响应取消；回复只有就绪标志或新接口名。
            // SAFETY: `output` 在当前借用期内有效，`&mut fd` 指向单个已初始化的栈上 `libc::pollfd` 且 `nfds = 1`。
            match unsafe { libc::poll(&mut fd, 1, 100) } {
                0 => continue,
                -1 => return Err(io::Error::last_os_error().into()),
                _ => {}
            }
            let mut bytes = [0; libc::IFNAMSIZ + 1];
            let n = output.read(&mut bytes)?;
            if n == 0 { return Err(helper_failure(child.wait()?.code())) }
            line.push_str(std::str::from_utf8(&bytes[..n]).map_err(|_| unavailable("入组程序应答不可读"))?);
            ensure!(line.len() <= libc::IFNAMSIZ, "入组程序应答过长");
            if line.ends_with('\n') {
                line.pop();
                return Ok(line);
            }
        }
    }
}

pub(super) fn join(cfg: &P2pJoinConfig, primary: &str, multi_channel: bool, stop: &StopToken, active: &dyn Fn() -> bool) -> Result<P2pAssociation> {
    let active = || !stop.is_stopped() && active();
    ensure!(active(), "并发入组许可已撤销");
    let snapshot = || nl80211::snapshot_primary_network(Some(primary));
    let before = snapshot().filter(|s| s.connected && !s.local_addresses.is_empty())
        .ok_or_else(|| unavailable("无法监测主 Wi-Fi"))?;
    let bssid = cfg.mac_addr.trim();
    let request = Request {
        primary, ssid: &cfg.ssid, password: &cfg.pwd,
        bssid: if valid_bssid(bssid) { bssid } else { "" },
        frequency: frequency(cfg.channel), local: local_address(cfg)?,
        peer: cfg.peer_ipv4.ok_or_else(|| unavailable("缺少组主 IPv4 地址"))?,
    };
    if !request.valid() || (!multi_channel && (request.frequency == 0 || before.frequency_mhz != Some(request.frequency))) {
        tracing::debug!("Linux 原生 P2P 入组参数或并发信道不可用");
        return Err(unavailable("直连参数或信道不可用"));
    }
    let program = helper().ok_or_else(|| unavailable("未安装原生直连辅助程序"))?;
    let session = P2pSessionToken::acquire()?;
    ensure!(active(), "并发入组许可已撤销");
    tracing::debug!("Linux 原生 P2P 客户端正在请求本次入组的系统授权");
    let child = Command::new(PKEXEC).arg("--disable-internal-agent").arg(program)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
        .map_err(|_| unavailable("无法启动系统授权"))?;
    let mut lease = Lease { child: Some(child), _session: session };
    ensure!(lease.reply(Duration::from_secs(15), &active)? == "READY", "入组程序未就绪");
    verify_primary(&before, snapshot().as_ref(), "")?;
    for addr in crate::network::ipv4_interfaces()? {
        if addr.address == request.local || addr.address == request.peer || (!addr.point_to_point && !addr.netmask.is_unspecified()
            && (addr.address & addr.netmask) == (request.peer & addr.netmask)) {
            return Err(unavailable("直连地址与现有网络冲突"));
        }
    }
    ensure!(active(), "并发入组许可已撤销");
    writeln!(lease.child.as_mut().unwrap().stdin.as_mut().unwrap(), "{}\t{}\t{}\t{}\t{}\t{}\t{}", primary, request.ssid,
        request.password, request.bssid, request.frequency, request.local, request.peer)?;
    let group = lease.reply(Duration::from_secs(15), &active)?;
    ensure!(valid_interface(&group) && group.starts_with("p2p-") && group != primary, "缺少独立直连组接口");
    verify_primary(&before, snapshot().as_ref(), &group)?;
    let observed = crate::network::ipv4_interfaces()?.into_iter()
        .find(|addr| addr.name == group && addr.address == request.local && addr.running)
        .ok_or_else(|| unavailable("未观测到直连组 IPv4 地址"))?;
    ensure!(active(), "并发入组许可已撤销");
    Ok(P2pAssociation { local_addr: IpAddr::V4(observed.address), interface: NetworkInterfaceId(group), guard: Box::new(lease) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_client_without_borrowing_go_address_and_preserves_supplied_host() {
        let mut cfg = P2pJoinConfig { peer_ipv4: Some([10, 99, 10, 1].into()), ..Default::default() };
        for (value, last) in [("", 2), ("10.99.10.1", 2), ("10.99.10.9", 9)] {
            cfg.local_ip = value.into();
            assert_eq!(local_address(&cfg).unwrap(), Ipv4Addr::new(10, 99, 10, last));
        }
        cfg.local_ip = "10.99.11.2".into();
        assert!(local_address(&cfg).is_err());
        assert_eq!((frequency(36), frequency(2412), frequency(14), frequency(0)), (5180, 2412, 2484, 0));
    }

    #[test]
    fn revoked_permission_and_time_limit_close_the_helper_pipe_and_release_radio() {
        let _lock = super::super::TEST_SESSION_TOKEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (budget, active) in [(Duration::ZERO, true), (Duration::from_secs(1), false)] {
            let child = Command::new("/bin/cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let mut lease = Lease { child: Some(child), _session: P2pSessionToken::acquire().unwrap() };
            let err = lease.reply(budget, &|| active).unwrap_err();
            assert_eq!(err.is::<P2pJoinError>(), active);
            drop(lease);
            assert!(P2pSessionToken::acquire().is_ok());
        }
    }

    #[test]
    fn system_refusal_is_medium_unavailability_not_peer_authentication_failure() {
        for code in [10, 11, 12, 13, 15, 126, 127] {
            let failure = helper_failure(Some(code));
            assert_eq!(failure.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::Unsupported);
        }
        let timeout = helper_failure(Some(14));
        assert_eq!(timeout.downcast_ref::<P2pJoinError>().unwrap().result, P2pJoinResult::ConnectTimeout);
    }

    #[test]
    fn primary_loss_and_manual_switch_abort_without_reclaiming_the_network() {
        let before = PrimaryNetworkSnapshot { connected: true, interface: NetworkInterfaceId("wifi-test".into()),
            network_fingerprint: [1; 32], local_addresses: vec![IpAddr::V4([192, 0, 2, 9].into())],
            default_route: None, frequency_mhz: Some(2412), connectivity: ConnectivityState::LocalOnly };
        let mut after = before.clone();
        after.local_addresses.clear();
        let err = verify_primary(&before, Some(&after), "p2p-test").unwrap_err();
        assert_eq!(err.downcast_ref::<P2pPrimaryNetworkError>().unwrap().anomaly, NetworkAnomaly::PrimaryIpv4Lost);
        after.network_fingerprint = [2; 32];
        assert!(!verify_primary(&before, Some(&after), "p2p-test").unwrap_err().is::<P2pPrimaryNetworkError>());
    }
}
