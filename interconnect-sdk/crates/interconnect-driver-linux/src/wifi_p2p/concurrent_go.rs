//! Linux 独立虚拟接口并发直连后端（`STA + AP/GO` 与 `STA + 独立虚拟客户端`）。
//!
//! 仅在 `nl80211` 明确宣告支持对应并发组合时启用；所有虚拟接口均强制配置
//! `ipv4.never-default yes`、`ipv4.ignore-auto-dns yes` 与 `ipv6.method ignore`，
//! 并在 RAII `Drop` 中自动清理临时 NetworkManager profile 与虚拟无线接口。

use super::nl80211::{
    find_primary_wireless_interface, frequency_to_band_and_channel, read_interface_frequency_mhz,
    snapshot_primary_network,
};
use anyhow::{bail, Context, Result};
use interconnect_core::driver_api::wifi_p2p::{
    NetworkInterfaceId, P2pAssociation, P2pHostConfig, P2pHostedGroup, P2pJoinConfig, P2pJoinGuard,
    P2pSessionToken, PrimaryNetworkSnapshot, WifiConcurrencyCapabilities,
};
use interconnect_core::driver_api::StopToken;
use std::net::{IpAddr, Ipv4Addr};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const UP_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_READINESS_TIMEOUT: Duration = Duration::from_millis(2_500);
const DEFAULT_VIRTUAL_GO_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);

trait SystemRunner: Send + Sync {
    fn run(&self, program: &str, args: &[&str], timeout: Duration) -> Result<Output>;

    fn run_cancellable(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        stop: &StopToken,
    ) -> Result<Output> {
        stop.check()?;
        let out = self.run(program, args, timeout)?;
        stop.check()?;
        Ok(out)
    }
}

struct OsCommandRunner;

impl SystemRunner for OsCommandRunner {
    fn run(&self, program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
        let mut cmd = Command::new(program);
        cmd.args(args).env("LC_ALL", "C");
        run_bounded(cmd, timeout, None)
    }

    fn run_cancellable(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        stop: &StopToken,
    ) -> Result<Output> {
        let mut cmd = Command::new(program);
        cmd.args(args).env("LC_ALL", "C");
        run_bounded(cmd, timeout, Some(stop))
    }
}

pub(super) fn run_bounded(
    mut command: Command,
    timeout: Duration,
    stop: Option<&StopToken>,
) -> Result<Output> {
    if let Some(stop) = stop {
        stop.check()?;
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动并发直连系统命令失败")?;
    let deadline = Instant::now() + timeout;
    loop {
        if stop.is_some_and(StopToken::is_stopped) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("并发直连系统命令已取消");
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .context("读取并发直连系统命令输出失败");
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).context("查询并发直连系统命令状态失败");
            }
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("等待并发直连系统命令超时");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 并发虚拟接口与临时 NetworkManager profile 的 RAII 生命周期守卫。
/// 释放时严格按 `connection down` -> `connection delete` -> `iw dev del` 清理，最后归还物理租约。
struct ConcurrentVirtualInterfaceGuard {
    runner: Arc<dyn SystemRunner>,
    profile: String,
    virt_iface: String,
    profile_created: bool,
    activation_attempted: bool,
    virt_iface_created: bool,
    _session: P2pSessionToken,
}

impl P2pJoinGuard for ConcurrentVirtualInterfaceGuard {}

impl Drop for ConcurrentVirtualInterfaceGuard {
    fn drop(&mut self) {
        if self.activation_attempted {
            let _ = self.runner.run(
                "nmcli",
                &["--wait", "2", "connection", "down", "id", &self.profile],
                COMMAND_TIMEOUT,
            );
        }
        if self.profile_created {
            let _ = self.runner.run(
                "nmcli",
                &["--wait", "2", "connection", "delete", "id", &self.profile],
                COMMAND_TIMEOUT,
            );
        }
        if self.virt_iface_created {
            let _ = self.runner.run(
                "iw",
                &["dev", &self.virt_iface, "del"],
                COMMAND_TIMEOUT,
            );
        }
    }
}

/// Linux 独立虚拟接口并发后端（支持 `STA + GO/AP` 与 `STA + 独立 GC`）。
#[derive(Default)]
pub(super) struct ConcurrentP2pBackend;

impl ConcurrentP2pBackend {
    /// 在独立虚拟 AP/GO 接口上建立并发直连组，锁定主 STA 同信道以优先达成 SCC。
    pub(super) fn host_group(
        &self,
        cfg: &P2pHostConfig,
        caps: &WifiConcurrencyCapabilities,
        stop: StopToken,
    ) -> Result<P2pHostedGroup> {
        stop.check()?;
        if !caps.sta_go.is_usable_for_concurrent() {
            bail!("当前 Linux 无线网卡不支持 STA + AP/GO 并发建组");
        }
        let primary_iface =
            find_primary_wireless_interface().context("未找到用于创建并发虚拟接口的主无线网卡")?;
        let runner: Arc<dyn SystemRunner> = Arc::new(OsCommandRunner);
        let before_snapshot = snapshot_primary_network(Some(&primary_iface));
        let (group, _after) = host_group_with_runner(
            cfg,
            &primary_iface,
            before_snapshot.as_ref(),
            runner,
            &stop,
            || snapshot_primary_network(Some(&primary_iface)),
            |virt| wait_virtual_ipv4(virt, cfg.readiness_timeout.unwrap_or(DEFAULT_READINESS_TIMEOUT), &stop),
            read_interface_frequency_mhz,
            read_interface_mac,
        )?;
        Ok(group)
    }

    /// 仅双 managed 组合使用 NetworkManager 的独立普通客户端。
    pub(super) fn join_concurrent_group(
        &self,
        cfg: &P2pJoinConfig,
        primary_iface: &str,
        stop: &StopToken,
        active: &dyn Fn() -> bool,
    ) -> Result<P2pAssociation> {
        stop.check()?;
        if cfg.ssid.trim().is_empty() {
            bail!("并发入组参数未提供 SSID");
        }
        let runner: Arc<dyn SystemRunner> = Arc::new(OsCommandRunner);
        let before_snapshot = snapshot_primary_network(Some(primary_iface));
        join_concurrent_with_runner(
            cfg,
            primary_iface,
            before_snapshot.as_ref(),
            runner,
            stop,
            active,
            || snapshot_primary_network(Some(primary_iface)),
            |virt| wait_virtual_ipv4(virt, DEFAULT_READINESS_TIMEOUT, stop),
        )
    }
}

fn generate_virtual_iface_name(prefix: &str) -> String {
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..4];
    format!("{prefix}{suffix}")
}

fn generate_go_credentials(cfg: &P2pHostConfig) -> (String, String) {
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..4].to_ascii_uppercase();
    let ssid = if !cfg.preferred_ssid.trim().is_empty() {
        cfg.preferred_ssid.trim().to_owned()
    } else {
        format!("DIRECT-{tag}-XM")
    };
    let passphrase = if cfg.preferred_passphrase.len() >= 8 {
        cfg.preferred_passphrase.clone()
    } else {
        uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
    };
    (ssid, passphrase)
}

/// 校核并发虚拟接口建立后主网络与默认路由未被破坏或劫持，失败时返回结构化 `P2pPrimaryNetworkError`。
pub(super) fn verify_primary_network_intact(
    before: Option<&PrimaryNetworkSnapshot>,
    after: Option<&PrimaryNetworkSnapshot>,
    virt_iface: &str,
) -> Result<()> {
    use interconnect_core::driver_api::wifi_p2p::{NetworkAnomaly, P2pPrimaryNetworkError};

    let Some(after) = after else {
        if before.is_some_and(|b| b.connected) {
            return Err(P2pPrimaryNetworkError::new(
                NetworkAnomaly::AdapterResetOrRemoved,
                "建立并发虚拟接口后无法观测主无线网卡状态，主网络可能已中断",
            )
            .into());
        }
        return Ok(());
    };
    if after
        .default_route
        .as_ref()
        .is_some_and(|route| route.interface.0 == virt_iface)
    {
        return Err(P2pPrimaryNetworkError::new(
            NetworkAnomaly::DefaultRouteHijacked,
            format!("并发虚拟接口 {virt_iface} 接管了系统默认路由，已中止并发直连"),
        )
        .into());
    }
    if let Some(before) = before {
        let user_switched_wifi = after.connected
            && before.network_fingerprint != [0u8; 32]
            && after.network_fingerprint != [0u8; 32]
            && after.network_fingerprint != before.network_fingerprint;
        if user_switched_wifi {
            return Ok(());
        }
        if before.connected && !after.connected {
            return Err(P2pPrimaryNetworkError::new(
                NetworkAnomaly::PrimaryWifiDisconnected,
                "建立并发虚拟接口后主 Wi-Fi 意外断开，已中止并清理并发直连",
            )
            .into());
        }
        if let Some(before_route) = before.default_route.as_ref() {
            match after.default_route.as_ref() {
                None => {
                    return Err(P2pPrimaryNetworkError::new(
                        NetworkAnomaly::DefaultRouteHijacked,
                        "建立并发虚拟接口后原默认路由消失，已中止并清理并发直连",
                    )
                    .into());
                }
                Some(after_route) if after_route.interface != before_route.interface => {
                    return Err(P2pPrimaryNetworkError::new(
                        NetworkAnomaly::DefaultRouteHijacked,
                        format!(
                            "建立并发虚拟接口后默认路由出口从 {} 变更为 {}，已中止并发直连",
                            before_route.interface.0, after_route.interface.0
                        ),
                    )
                    .into());
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn wait_virtual_ipv4(virt_iface: &str, budget: Duration, stop: &StopToken) -> Option<Ipv4Addr> {
    let deadline = Instant::now() + budget;
    loop {
        if stop.is_stopped() {
            return None;
        }
        if let Ok(ifaces) = crate::network::ipv4_interfaces() {
            if let Some(found) = ifaces
                .into_iter()
                .find(|entry| entry.name == virt_iface && !entry.address.is_link_local())
            {
                return Some(found.address);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn read_interface_mac(iface: &str) -> String {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/address"))
        .ok()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|mac| !mac.is_empty() && mac != "00:00:00:00:00:00")
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn host_group_with_runner(
    cfg: &P2pHostConfig,
    primary_iface: &str,
    before_snapshot: Option<&PrimaryNetworkSnapshot>,
    runner: Arc<dyn SystemRunner>,
    stop: &StopToken,
    snapshot_after: impl FnOnce() -> Option<PrimaryNetworkSnapshot>,
    observe_ip: impl FnOnce(&str) -> Option<Ipv4Addr>,
    observe_freq: impl FnOnce(&str) -> Option<u32>,
    observe_mac: impl FnOnce(&str) -> String,
) -> Result<(P2pHostedGroup, Option<PrimaryNetworkSnapshot>)> {
    stop.check()?;
    let session = P2pSessionToken::acquire()?;
    let virt_iface = generate_virtual_iface_name("p2pgo");
    let profile = format!("xiaomi-p2p-go-{}", uuid::Uuid::new_v4());
    let (ssid, passphrase) = generate_go_credentials(cfg);

    let mut guard = ConcurrentVirtualInterfaceGuard {
        runner: runner.clone(),
        profile: profile.clone(),
        virt_iface: virt_iface.clone(),
        profile_created: false,
        activation_attempted: false,
        virt_iface_created: false,
        _session: session,
    };

    let added_iface = runner.run_cancellable(
        "iw",
        &["dev", primary_iface, "interface", "add", &virt_iface, "type", "__ap"],
        COMMAND_TIMEOUT,
        stop,
    )?;
    if !added_iface.status.success() {
        bail!(
            "创建独立虚拟 AP 接口 {virt_iface} 失败：{}",
            String::from_utf8_lossy(&added_iface.stderr).trim()
        );
    }
    guard.virt_iface_created = true;

    // 优先锁定主 STA 当前工作信道以达成同信道并发（SCC）。
    let target_freq = before_snapshot
        .and_then(|snap| snap.frequency_mhz)
        .or_else(|| (cfg.preferred_frequency_mhz >= 2400).then_some(cfg.preferred_frequency_mhz));
    let band_channel = target_freq.and_then(frequency_to_band_and_channel);
    let channel_str = band_channel
        .map(|(_, ch)| ch.to_string())
        .unwrap_or_default();
    let go_cidr = format!("{DEFAULT_VIRTUAL_GO_IP}/24");

    let mut add_args = vec![
        "--wait",
        "3",
        "connection",
        "add",
        "type",
        "wifi",
        "ifname",
        &virt_iface,
        "con-name",
        &profile,
        "autoconnect",
        "no",
        "ssid",
        &ssid,
        "802-11-wireless.mode",
        "ap",
        "802-11-wireless-security.key-mgmt",
        "wpa-psk",
        "802-11-wireless-security.psk",
        &passphrase,
        "ipv4.method",
        "shared",
        "ipv4.addresses",
        &go_cidr,
        "ipv4.never-default",
        "yes",
        "ipv4.ignore-auto-dns",
        "yes",
        "ipv6.method",
        "ignore",
    ];
    if let Some((band, _)) = band_channel {
        add_args.extend(["802-11-wireless.band", band, "802-11-wireless.channel", &channel_str]);
    }
    let add_out = runner.run_cancellable("nmcli", &add_args, COMMAND_TIMEOUT, stop)?;
    if !add_out.status.success() {
        bail!(
            "创建并发 AP profile 失败：{}",
            String::from_utf8_lossy(&add_out.stderr).trim()
        );
    }
    guard.profile_created = true;
    guard.activation_attempted = true;

    let up_out = runner.run_cancellable(
        "nmcli",
        &["--wait", "10", "connection", "up", "id", &profile, "ifname", &virt_iface],
        UP_TIMEOUT,
        stop,
    )?;
    if !up_out.status.success() {
        bail!(
            "启动并发虚拟 AP 接口失败：{}",
            String::from_utf8_lossy(&up_out.stderr).trim()
        );
    }

    let local_addr = observe_ip(&virt_iface).unwrap_or(DEFAULT_VIRTUAL_GO_IP);
    let after = snapshot_after();
    verify_primary_network_intact(before_snapshot, after.as_ref(), &virt_iface)?;

    // 仅写入系统实际观测到的频率；未读到时写 0，严禁把期望频率伪填为实测值。
    let observed_freq = observe_freq(&virt_iface).unwrap_or(0);
    let mac_addr = observe_mac(&virt_iface);

    Ok((
        P2pHostedGroup {
            ssid,
            passphrase,
            local_addr,
            interface: NetworkInterfaceId(virt_iface),
            channel_or_freq: observed_freq,
            mac_addr,
            guard: Box::new(guard),
        },
        after,
    ))
}

fn join_concurrent_with_runner(
    cfg: &P2pJoinConfig,
    primary_iface: &str,
    before_snapshot: Option<&PrimaryNetworkSnapshot>,
    runner: Arc<dyn SystemRunner>,
    stop: &StopToken,
    active: &dyn Fn() -> bool,
    snapshot_after: impl FnOnce() -> Option<PrimaryNetworkSnapshot>,
    observed_ipv4: impl FnOnce(&str) -> Option<Ipv4Addr>,
) -> Result<P2pAssociation> {
    stop.check()?;
    let local_ip = super::p2p_client::local_address(cfg)?;
    let session = P2pSessionToken::acquire()?;
    let virt_iface = generate_virtual_iface_name("p2pgc");
    let profile = format!("xiaomi-p2p-cgc-{}", uuid::Uuid::new_v4());

    let mut guard = ConcurrentVirtualInterfaceGuard {
        runner: runner.clone(),
        profile: profile.clone(),
        virt_iface: virt_iface.clone(),
        profile_created: false,
        activation_attempted: false,
        virt_iface_created: false,
        _session: session,
    };

    anyhow::ensure!(active(), "并发入组许可已撤销");
    let added_iface = runner.run_cancellable(
        "iw",
        &["dev", primary_iface, "interface", "add", &virt_iface, "type", "managed"],
        COMMAND_TIMEOUT,
        stop,
    )?;
    if !added_iface.status.success() {
        bail!("创建独立虚拟客户端接口失败");
    }
    guard.virt_iface_created = true;

    let address = format!("{local_ip}/24");
    let band_channel = frequency_to_band_and_channel(cfg.channel);
    let channel_str = band_channel
        .map(|(_, ch)| ch.to_string())
        .unwrap_or_default();

    let mut add_args = vec![
        "--wait",
        "3",
        "connection",
        "add",
        "type",
        "wifi",
        "con-name",
        &profile,
        "ifname",
        &virt_iface,
        "autoconnect",
        "no",
        "ssid",
        cfg.ssid.trim(),
        "wifi.hidden",
        "yes",
        "wifi-sec.key-mgmt",
        "wpa-psk",
        "wifi-sec.psk",
        cfg.pwd.trim(),
        "ipv4.method",
        "manual",
        "ipv4.addresses",
        &address,
        "ipv4.never-default",
        "yes",
        "ipv4.ignore-auto-dns",
        "yes",
        "ipv4.route-metric",
        "600",
        "ipv6.method",
        "ignore",
    ];
    if let Some((band, _)) = band_channel {
        add_args.extend(["wifi.band", band, "wifi.channel", &channel_str]);
    }
    anyhow::ensure!(active(), "并发入组许可已撤销");
    let add_out = runner.run_cancellable("nmcli", &add_args, COMMAND_TIMEOUT, stop)?;
    if !add_out.status.success() {
        bail!("创建并发客户端临时连接失败");
    }
    guard.profile_created = true;
    anyhow::ensure!(active(), "并发入组许可已撤销");
    guard.activation_attempted = true;

    let up_out = runner.run_cancellable(
        "nmcli",
        &["--wait", "12", "connection", "up", "id", &profile, "ifname", &virt_iface],
        UP_TIMEOUT,
        stop,
    )?;
    if !up_out.status.success() {
        bail!("独立虚拟客户端加入手机 GO 失败");
    }

    let observed = observed_ipv4(&virt_iface).filter(|ip| *ip == local_ip)
        .context("未在独立客户端接口观测到预期 IPv4 地址")?;
    anyhow::ensure!(active(), "并发入组许可已撤销");
    let after = snapshot_after();
    verify_primary_network_intact(before_snapshot, after.as_ref(), &virt_iface)?;

    Ok(P2pAssociation {
        local_addr: IpAddr::V4(observed),
        interface: NetworkInterfaceId(virt_iface),
        guard: Box::new(guard),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::wifi_p2p::{ConnectivityState, RouteInfo};
    use std::os::unix::process::ExitStatusExt;
    use std::sync::Mutex;

    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl FakeRunner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl SystemRunner for FakeRunner {
        fn run(&self, program: &str, args: &[&str], _timeout: Duration) -> Result<Output> {
            self.calls.lock().unwrap().push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            Ok(Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    fn sample_snapshot(iface: &str, route_iface: &str, freq: Option<u32>) -> PrimaryNetworkSnapshot {
        PrimaryNetworkSnapshot {
            connected: true,
            interface: NetworkInterfaceId(iface.into()),
            network_fingerprint: [0x11; 32],
            local_addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))],
            default_route: Some(RouteInfo {
                interface: NetworkInterfaceId(route_iface.into()),
                gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
                metric: 100,
            }),
            frequency_mhz: freq,
            connectivity: ConnectivityState::Online,
        }
    }

    #[test]
    fn host_group_locks_scc_channel_sets_never_default_and_cleans_up_on_drop() {
        let _lock = super::super::TEST_SESSION_TOKEN_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let runner = FakeRunner::new();
        let before = sample_snapshot("wlan-test", "wlan-test", Some(5745));
        let after = sample_snapshot("wlan-test", "wlan-test", Some(5745));
        let cfg = P2pHostConfig {
            preferred_ssid: "DIRECT-TEST-GO".into(),
            preferred_passphrase: "example-passphrase".into(),
            ..Default::default()
        };
        let (group, _) = host_group_with_runner(
            &cfg,
            "wlan-test",
            Some(&before),
            runner.clone(),
            &StopToken::default(),
            || Some(after),
            |_| Some(DEFAULT_VIRTUAL_GO_IP),
            |_| None,
            |_| "02:00:00:00:00:02".into(),
        )
        .expect("并发 GO 建组应成功");

        // 未观测到实际信道时必须写 0，不可伪填主网频率 5745。
        assert_eq!(group.channel_or_freq, 0);
        {
            let calls = runner.calls.lock().unwrap();
            let add_call = calls
                .iter()
                .find(|(prog, args)| prog == "nmcli" && args.iter().any(|a| a == "add"))
                .expect("应创建 nmcli AP profile");
            assert!(add_call.1.windows(2).any(|w| w == ["ipv4.never-default", "yes"]));
            assert!(add_call.1.windows(2).any(|w| w == ["ipv4.ignore-auto-dns", "yes"]));
            assert!(add_call.1.windows(2).any(|w| w == ["ipv6.method", "ignore"]));
            assert!(add_call.1.windows(2).any(|w| w == ["802-11-wireless.band", "a"]));
            assert!(add_call.1.windows(2).any(|w| w == ["802-11-wireless.channel", "149"]));
        }

        drop(group);
        let calls = runner.calls.lock().unwrap();
        let down = calls
            .iter()
            .position(|(p, a)| p == "nmcli" && a.iter().any(|v| v == "down"))
            .unwrap();
        let delete = calls
            .iter()
            .position(|(p, a)| p == "nmcli" && a.iter().any(|v| v == "delete"))
            .unwrap();
        let iw_del = calls
            .iter()
            .position(|(p, a)| p == "iw" && a.iter().any(|v| v == "del"))
            .unwrap();
        assert!(down < delete && delete < iw_del);
    }

    #[test]
    fn managed_client_requires_observed_address_and_cleans_up_on_revocation() {
        let _lock = super::super::TEST_SESSION_TOKEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = sample_snapshot("wifi-test", "wifi-test", Some(2412));
        let cfg = P2pJoinConfig { ssid: "DIRECT-sample".into(), pwd: "example-key".into(),
            peer_ipv4: Some([10, 90, 5, 1].into()), local_ip: "10.90.5.2".into(), ..Default::default() };
        for (revoke, actual, success) in [(true, None, false), (false, None, false),
            (false, Some([10, 90, 5, 3].into()), false), (false, Some([10, 90, 5, 2].into()), true)] {
            let runner = FakeRunner::new();
            let result = join_concurrent_with_runner(&cfg, "wifi-test", Some(&before), runner.clone(),
                &StopToken::default(), &|| !revoke || runner.calls.lock().unwrap().len() < 2,
                || Some(before.clone()), |_| actual);
            assert_eq!(result.is_ok(), success);
            drop(result);
            let calls = runner.calls.lock().unwrap();
            assert_eq!(calls.iter().any(|(_, args)| args.iter().any(|arg| arg == "up")), !revoke);
            assert!(calls.iter().any(|(_, args)| args.iter().any(|arg| arg == "delete")));
            assert_eq!(calls.last().unwrap().1.last().unwrap(), "del");
        }
    }

    #[test]
    fn verify_primary_network_intact_rejects_default_route_hijack() {
        let before = sample_snapshot("wlan-test", "wlan-test", Some(5745));
        let hijacked = sample_snapshot("wlan-test", "p2pgo1234", Some(5745));
        assert!(verify_primary_network_intact(Some(&before), Some(&hijacked), "p2pgo1234").is_err());

        let mut disconnected = before.clone();
        disconnected.connected = false;
        assert!(
            verify_primary_network_intact(Some(&before), Some(&disconnected), "p2pgo1234").is_err()
        );
    }
}
