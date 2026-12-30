//! Linux 以临时 NetworkManager profile 加入手机 GO，并在失败或会话结束后恢复原连接。
//!
//! 每份手机配置只激活一次，避免旧 SSID 的重复关联占用无线网卡。
//! 已知 SSID 直接交给 NetworkManager 定向探测，不在激活前等待全频段扫描。

use super::{client_request::valid_bssid, nl80211::frequency_to_band_and_channel};
use super::{P2pSessionToken, DEFAULT_P2P_CLIENT_IP};
use anyhow::{bail, Context, Result};
use interconnect_core::driver_api::wifi_p2p::{
    P2pJoinConfig, ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP,
};
use interconnect_core::driver_api::StopToken;
use std::net::Ipv4Addr;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
// 首次发现可能消耗约 8 秒，需为随后的认证留出余量；仍只执行一次激活。
const JOIN_TIMEOUT: Duration = Duration::from_secs(20);

trait Nmcli: Send + Sync {
    fn run(&self, args: &[&str], timeout: Duration) -> Result<Output>;

    fn run_cancellable(
        &self,
        args: &[&str],
        timeout: Duration,
        stop: &StopToken,
    ) -> Result<Output> {
        stop.check()?;
        let result = self.run(args, timeout)?;
        stop.check()?;
        Ok(result)
    }
}

struct SystemNmcli;

impl Nmcli for SystemNmcli {
    fn run(&self, args: &[&str], timeout: Duration) -> Result<Output> {
        let mut command = Command::new("nmcli");
        command.args(args).env("LC_ALL", "C");
        run_bounded(command, timeout, None)
    }

    fn run_cancellable(
        &self,
        args: &[&str],
        timeout: Duration,
        stop: &StopToken,
    ) -> Result<Output> {
        let mut command = Command::new("nmcli");
        command.args(args).env("LC_ALL", "C");
        run_bounded(command, timeout, Some(stop))
    }
}

fn run_bounded(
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
        .context("启动 NetworkManager 命令失败")?;
    let deadline = Instant::now() + timeout;
    loop {
        if stop.is_some_and(StopToken::is_stopped) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("NetworkManager 命令已取消");
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .context("读取 NetworkManager 命令结果失败")
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("查询 NetworkManager 命令状态失败");
            }
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("等待 NetworkManager 命令超时");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 会话期间保留原 Wi-Fi 信息；清理临时连接后才释放独占网卡的令牌。
pub struct P2pNmConnectionGuard {
    _connection: TemporaryConnection,
    _session: P2pSessionToken,
}

impl interconnect_core::driver_api::wifi_p2p::P2pJoinGuard for P2pNmConnectionGuard {}

struct TemporaryConnection {
    runner: Arc<dyn Nmcli>,
    profile: String,
    iface: String,
    previous_uuid: Option<String>,
    activation_attempted: bool,
}

/// 判断退出临时 P2P 连接后是否应恢复原 Wi-Fi 连接。
///
/// 若用户已在会话期间手动切换到其他新 Wi-Fi 连接（当前 UUID 非空且既非原连接也非本次临时 profile），
/// 必须严格尊重用户操作，返回 `false` 绝不抢回旧连接。
fn should_restore_previous_connection(
    current_uuid: &str,
    current_name: &str,
    temp_profile: &str,
    previous_uuid: &str,
) -> bool {
    let cur_uuid = current_uuid.trim();
    let cur_name = current_name.trim();
    if cur_uuid == previous_uuid {
        return false;
    }
    if !cur_uuid.is_empty() && cur_name != temp_profile {
        return false;
    }
    true
}

impl TemporaryConnection {
    fn cleanup(&mut self) {
        let current_name = self
            .runner
            .run(
                &["-g", "GENERAL.CONNECTION", "device", "show", &self.iface],
                COMMAND_TIMEOUT,
            )
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();
        let current_uuid_before = self
            .runner
            .run(
                &["-g", "GENERAL.CON-UUID", "device", "show", &self.iface],
                COMMAND_TIMEOUT,
            )
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();

        // 若用户已手动切换到其他连接，仅删除临时 profile，绝不中断用户的新连接。
        let switched_to_other = !current_uuid_before.is_empty()
            && !current_name.is_empty()
            && current_name != self.profile
            && self.previous_uuid.as_deref() != Some(current_uuid_before.as_str());

        if self.activation_attempted && !switched_to_other {
            // --wait 超时只代表客户端停止等待，必须主动取消仍在进行的激活。
            let _ = self.runner.run(
                &["--wait", "2", "connection", "down", "id", &self.profile],
                COMMAND_TIMEOUT,
            );
        }
        let _ = self.runner.run(
            &["--wait", "2", "connection", "delete", "id", &self.profile],
            COMMAND_TIMEOUT,
        );
        if switched_to_other {
            tracing::info!("User manually switched to another Wi-Fi connection; skipping previous Wi-Fi restore");
            return;
        }
        let Some(previous) = self
            .previous_uuid
            .as_deref()
            .filter(|_| self.activation_attempted)
        else {
            return;
        };
        let current_uuid_after = self
            .runner
            .run(
                &["-g", "GENERAL.CON-UUID", "device", "show", &self.iface],
                COMMAND_TIMEOUT,
            )
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();
        let current_name_after = self
            .runner
            .run(
                &["-g", "GENERAL.CONNECTION", "device", "show", &self.iface],
                COMMAND_TIMEOUT,
            )
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();
        if !should_restore_previous_connection(
            &current_uuid_after,
            &current_name_after,
            &self.profile,
            previous,
        ) {
            return;
        }
        match self.runner.run(
            &[
                "--wait",
                "3",
                "connection",
                "up",
                "uuid",
                previous,
                "ifname",
                &self.iface,
            ],
            Duration::from_secs(4),
        ) {
            Ok(out) if out.status.success() => {
                tracing::info!("Restored previous Wi-Fi connection after P2P session")
            }
            _ => tracing::warn!("Previous Wi-Fi restoration is not confirmed after P2P session"),
        }
    }
}

impl Drop for TemporaryConnection {
    fn drop(&mut self) {
        self.cleanup();
        // 清理临时连接并尝试恢复原 Wi-Fi 后统一失效 SSID 缓存，避免后续读到切网前快照。
        crate::network::invalidate_ssid_cache();
    }
}

fn active_wifi(text: &str) -> Option<(String, String)> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let uuid = fields.next()?;
        let kind = fields.next()?;
        let iface = fields.next()?;
        (!uuid.is_empty() && kind == "802-11-wireless" && !iface.is_empty())
            .then(|| (uuid.to_owned(), iface.to_owned()))
    })
}

fn active_wifi_on_iface(text: &str, target_iface: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let uuid = fields.next()?;
        let kind = fields.next()?;
        let iface = fields.next()?;
        (!uuid.is_empty() && kind == "802-11-wireless" && iface == target_iface)
            .then(|| uuid.to_owned())
    })
}

pub(super) fn connect_staged(
    cfg: &P2pJoinConfig,
    stop: &StopToken,
    active: &dyn Fn() -> bool,
    will_associate: &dyn Fn() -> bool,
) -> Result<(Ipv4Addr, String, P2pNmConnectionGuard)> {
    stop.check()?;
    anyhow::ensure!(active(), "Wi-Fi 入组许可已撤销");
    if cfg.ssid.trim().is_empty() {
        bail!("P2P 入组参数未提供 SSID");
    }
    let session = P2pSessionToken::acquire()?;
    let runner: Arc<dyn Nmcli> = Arc::new(SystemNmcli);
    // 不读取 NAME 列，避免含冒号的 Wi-Fi 名称破坏字段解析。
    let active_cmd = runner.run_cancellable(
        &[
            "-t",
            "-f",
            "UUID,TYPE,DEVICE",
            "connection",
            "show",
            "--active",
        ],
        COMMAND_TIMEOUT,
        stop,
    )?;
    if !active_cmd.status.success() {
        bail!("无法读取 NetworkManager 的活动连接");
    }
    let previous = active_wifi(&String::from_utf8_lossy(&active_cmd.stdout));
    let iface = previous
        .as_ref()
        .map(|(_, iface)| iface.clone())
        .or_else(|| {
            std::fs::read_dir("/sys/class/net")
                .ok()?
                .flatten()
                .find_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    (entry.path().join("wireless").is_dir()).then_some(name)
                })
        })
        .context("未找到可用的 Wi-Fi 网卡")?;
    let previous_uuid = previous.map(|(uuid, _)| uuid);
    anyhow::ensure!(active(), "Wi-Fi 入组许可已撤销");
    let (ip, connection) =
        activate_staged(cfg, iface.clone(), previous_uuid, runner, stop, will_associate)?;
    Ok((
        ip,
        iface,
        P2pNmConnectionGuard {
            _connection: connection,
            _session: session,
        },
    ))
}

fn parse_nmcli_ipv4(text: &str) -> Vec<(Ipv4Addr, u8)> {
    text.lines()
        .flat_map(|line| line.split('|'))
        .filter_map(|entry| {
            let (address, prefix) = entry.trim().split_once('/')?;
            let address = address.trim().parse::<Ipv4Addr>().ok()?;
            let prefix = prefix.trim().parse::<u8>().ok()?;
            (prefix <= 32).then_some((address, prefix))
        })
        .collect()
}

fn same_subnet(address: Ipv4Addr, peer: Ipv4Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    (u32::from(address) & mask) == (u32::from(peer) & mask)
}

fn select_nmcli_ipv4(text: &str, peer: Ipv4Addr) -> Option<Ipv4Addr> {
    parse_nmcli_ipv4(text)
        .into_iter()
        .find(|(address, prefix)| *address != peer && same_subnet(*address, peer, *prefix))
        .map(|(address, _)| address)
}

fn read_interface_ipv4(
    runner: &dyn Nmcli,
    iface: &str,
    peer: Ipv4Addr,
    stop: &StopToken,
) -> Result<Ipv4Addr> {
    let out = runner.run_cancellable(
        &["-g", "IP4.ADDRESS", "device", "show", iface],
        COMMAND_TIMEOUT,
        stop,
    )?;
    if !out.status.success() {
        bail!("读取接口 {iface} 的 DHCP IPv4 地址失败");
    }
    select_nmcli_ipv4(&String::from_utf8_lossy(&out.stdout), peer)
        .with_context(|| format!("接口 {iface} 未获取到与手机 KCP 地址同网段的 IPv4 地址"))
}

fn activate_staged(
    cfg: &P2pJoinConfig,
    iface: String,
    previous_uuid: Option<String>,
    runner: Arc<dyn Nmcli>,
    stop: &StopToken,
    will_associate: &dyn Fn() -> bool,
) -> Result<(Ipv4Addr, TemporaryConnection)> {
    stop.check()?;
    let role_pair_type = (cfg.role_pair_type != 0)
        .then_some(cfg.role_pair_type)
        .unwrap_or(ROLE_PAIR_GC_GO);
    anyhow::ensure!(
        matches!(role_pair_type, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP),
        "Linux Wi-Fi 入组收到未知角色 {role_pair_type}"
    );
    let peer_ipv4 = cfg
        .peer_ipv4
        .context("Linux Wi-Fi 入组缺少手机 KCP IPv4 地址")?;
    let use_dhcp = role_pair_type == ROLE_PAIR_STA_SOFT_AP;
    let static_ip = DEFAULT_P2P_CLIENT_IP;
    anyhow::ensure!(
        use_dhcp || same_subnet(static_ip, peer_ipv4, 24),
        "角色 1 要求手机 KCP 地址处于传统 P2P 网段"
    );
    // 角色 1 的本机地址由驱动使用固定客户端地址生成，ServerAvailable.local_ip 是手机 GO 地址，
    // 不能直接写入本机接口。角色 4 则完全交给 DHCP，并在激活后按 KCP 对端网段选地址。
    let address = format!("{static_ip}/24");
    let mut connection = TemporaryConnection {
        runner,
        profile: format!("xiaomi-p2p-gc-{}", uuid::Uuid::new_v4()),
        iface,
        previous_uuid,
        activation_attempted: false,
    };
    // NetworkManager 的 hidden 选项允许对已知 SSID 定向探测；不等待扫描缓存更新。
    // 仅本次临时 profile 保持协商时的 MAC，不修改用户已有的连接配置。
    let band_channel = frequency_to_band_and_channel(cfg.channel);
    let channel = band_channel
        .map(|(_, channel)| channel.to_string())
        .unwrap_or_default();
    let mut add = vec![
        "--wait",
        "2",
        "connection",
        "add",
        "type",
        "wifi",
        "con-name",
        &connection.profile,
        "ifname",
        &connection.iface,
        "autoconnect",
        "no",
        "ssid",
        cfg.ssid.trim(),
        "wifi.hidden",
        "yes",
        "wifi.cloned-mac-address",
        "preserve",
        "wifi-sec.key-mgmt",
        "wpa-psk",
        "wifi-sec.psk",
        cfg.pwd.trim(),
        "ipv4.never-default",
        "yes",
        "ipv4.ignore-auto-dns",
        "yes",
        "ipv4.route-metric",
        "50",
        "ipv6.method",
        "ignore",
    ];
    if valid_bssid(cfg.mac_addr.trim()) {
        add.extend(["wifi.bssid", cfg.mac_addr.trim()]);
    }
    if use_dhcp {
        add.extend([
            "ipv4.method",
            "auto",
            "ipv4.may-fail",
            "no",
            "ipv4.dhcp-timeout",
            "10",
        ]);
    } else {
        add.extend(["ipv4.method", "manual", "ipv4.addresses", &address]);
    }
    if let Some((band, _)) = band_channel {
        // 手机已给出 GO 频道，避免首次激活仍遍历所有频段。
        add.extend(["wifi.band", band, "wifi.channel", &channel]);
    }
    let added = connection
        .runner
        .run_cancellable(&add, COMMAND_TIMEOUT, stop)?;
    if !added.status.success() {
        bail!(
            "创建 Wi-Fi Direct 临时连接失败：{}",
            String::from_utf8_lossy(&added.stderr).trim()
        );
    }
    drop(add);
    // 真正执行 `nmcli connection up` 切网前再次实时查询 NetworkManager 活动连接并复核切网许可，
    // 封死 `nmcli connection add` 创建临时配置期间用户刚连上自身 Wi-Fi 的检查空窗。
    let pre_up = connection.runner.run_cancellable(
        &[
            "-t",
            "-f",
            "UUID,TYPE,DEVICE",
            "connection",
            "show",
            "--active",
        ],
        COMMAND_TIMEOUT,
        stop,
    )?;
    if !pre_up.status.success() {
        bail!("激活前无法复核 NetworkManager 的活动连接");
    }
    let latest_uuid = active_wifi_on_iface(
        &String::from_utf8_lossy(&pre_up.stdout),
        &connection.iface,
    );
    if latest_uuid.is_some() && latest_uuid != connection.previous_uuid {
        bail!("创建临时连接期间检测到用户已连接新的 Wi-Fi 网络，已中止切网");
    }
    anyhow::ensure!(
        will_associate(),
        "激活临时连接前检测到网络状态变更或直连许可已撤销"
    );
    connection.activation_attempted = true;
    let started = Instant::now();
    let activated = connection.runner.run_cancellable(
        &[
            "--wait",
            "18",
            "connection",
            "up",
            "id",
            &connection.profile,
            "ifname",
            &connection.iface,
        ],
        JOIN_TIMEOUT,
        stop,
    )?;
    if !activated.status.success() {
        tracing::warn!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            exit_code = activated.status.code(),
            "Phone P2P association failed; cancelling this temporary connection"
        );
        bail!(
            "手机 Wi-Fi Direct 关联未完成：{}",
            String::from_utf8_lossy(&activated.stderr).trim()
        );
    }
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Associated with phone's Wi-Fi Direct P2P Group Owner"
    );
    stop.check()?;
    let local_ip = if use_dhcp {
        read_interface_ipv4(connection.runner.as_ref(), &connection.iface, peer_ipv4, stop)?
    } else {
        static_ip
    };
    Ok((local_ip, connection))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::Mutex;

    struct FakeNmcli {
        calls: Mutex<Vec<Vec<String>>>,
        activation_succeeds: bool,
        profile_creation_succeeds: bool,
        already_restored: bool,
        stop_on_activate: Option<StopToken>,
    }

    impl Nmcli for FakeNmcli {
        fn run(&self, args: &[&str], _timeout: Duration) -> Result<Output> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            let success = if args.contains(&"add") {
                self.profile_creation_succeeds
            } else if args.contains(&"up") && args.contains(&"id") {
                if let Some(stop) = &self.stop_on_activate {
                    stop.request_stop();
                }
                self.activation_succeeds
            } else {
                true
            };
            Ok(Output {
                status: std::process::ExitStatus::from_raw(if success { 0 } else { 3 << 8 }),
                stdout: if self.already_restored {
                    b"previous-wifi\n".to_vec()
                } else {
                    Vec::new()
                },
                stderr: Vec::new(),
            })
        }
    }

    fn fake(
        activation_succeeds: bool,
        profile_creation_succeeds: bool,
        already_restored: bool,
    ) -> Arc<FakeNmcli> {
        Arc::new(FakeNmcli {
            calls: Mutex::new(Vec::new()),
            activation_succeeds,
            profile_creation_succeeds,
            already_restored,
            stop_on_activate: None,
        })
    }

    fn cfg() -> P2pJoinConfig {
        P2pJoinConfig {
            ssid: "DIRECT-example-phone".into(),
            pwd: "example-passphrase".into(),
            peer_ipv4: Some("192.168.49.1".parse().unwrap()),
            role_pair_type: ROLE_PAIR_GC_GO,
            ..Default::default()
        }
    }

    #[test]
    fn dhcp_address_selection_uses_the_cidr_containing_the_phone_kcp_endpoint() {
        let addresses = "10.0.0.8/24\n192.168.49.2/24\n172.16.4.9/16\n";
        assert_eq!(
            select_nmcli_ipv4(addresses, "192.168.49.1".parse().unwrap()),
            Some("192.168.49.2".parse().unwrap())
        );
        assert_eq!(
            select_nmcli_ipv4(addresses, "172.16.99.1".parse().unwrap()),
            Some("172.16.4.9".parse().unwrap())
        );
        assert_eq!(
            select_nmcli_ipv4(addresses, "192.168.50.1".parse().unwrap()),
            None
        );
    }

    #[test]
    fn dhcp_address_selection_ignores_malformed_and_invalid_prefixes() {
        let addresses = "not-an-address\n192.168.49.2/33\n192.168.49.3/x\n192.168.49.4/24\n";
        assert_eq!(
            select_nmcli_ipv4(addresses, "192.168.49.1".parse().unwrap()),
            Some("192.168.49.4".parse().unwrap())
        );
        // 兼容部分 NetworkManager 版本在单行用 `|` 分隔多个 IPv4，并排除与对端相同的地址。
        let piped = "192.168.49.1/24 | 10.0.0.8/24 | 192.168.49.9/24";
        assert_eq!(
            select_nmcli_ipv4(piped, "192.168.49.1".parse().unwrap()),
            Some("192.168.49.9".parse().unwrap())
        );
    }

    #[test]
    fn stalled_command_is_terminated_within_its_deadline() {
        let mut command = Command::new("/bin/sleep");
        command.arg("5");
        let started = Instant::now();
        assert!(run_bounded(command, Duration::from_millis(40), None).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn running_command_is_terminated_when_generation_stops() {
        let mut command = Command::new("/bin/sleep");
        command.arg("5");
        let stop = StopToken::default();
        let cloned = stop.clone();
        let cancel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cloned.request_stop();
        });
        let started = Instant::now();
        assert!(run_bounded(command, Duration::from_secs(10), Some(&stop)).is_err());
        cancel.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn cancellation_during_activation_aborts_and_restores_previous_connection() {
        let stop = StopToken::default();
        let runner = Arc::new(FakeNmcli {
            calls: Mutex::new(Vec::new()),
            activation_succeeds: true,
            profile_creation_succeeds: true,
            already_restored: false,
            stop_on_activate: Some(stop.clone()),
        });
        assert!(activate_staged(
            &cfg(),
            "wlan-test".into(),
            Some("previous-wifi".into()),
            runner.clone(),
            &stop,
            &|| true,
        )
        .is_err());
        let calls = runner.calls.lock().unwrap();
        let down = calls
            .iter()
            .position(|args| args.iter().any(|v| v == "down"))
            .unwrap();
        let delete = calls
            .iter()
            .position(|args| args.iter().any(|v| v == "delete"))
            .unwrap();
        let restore = calls
            .iter()
            .position(|args| args.iter().any(|v| v == "uuid"))
            .unwrap();
        assert!(down < delete && delete < restore);
    }

    #[test]
    fn stopped_generation_does_not_create_a_temporary_connection() {
        let stop = StopToken::default();
        stop.request_stop();
        let runner = fake(true, true, false);
        assert!(activate_staged(&cfg(), "wlan-test".into(), None, runner.clone(), &stop, &|| true).is_err());
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn failed_activation_is_not_retried_and_is_cancelled_before_wifi_restore() {
        let runner = fake(false, true, false);
        assert!(activate_staged(
            &cfg(),
            "wlan-test".into(),
            Some("previous-wifi".into()),
            runner.clone(),
            &StopToken::default(),
            &|| true,
        )
        .is_err());
        let calls = runner.calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|args| args.iter().any(|v| v == "up") && args.iter().any(|v| v == "id"))
                .count(),
            1
        );
        let down = calls
            .iter()
            .position(|args| args.iter().any(|v| v == "down"))
            .unwrap();
        let delete = calls
            .iter()
            .position(|args| args.iter().any(|v| v == "delete"))
            .unwrap();
        let restore = calls
            .iter()
            .position(|args| args.iter().any(|v| v == "uuid"))
            .unwrap();
        assert!(down < delete && delete < restore);
    }

    #[test]
    fn successful_join_keeps_network_until_guard_is_dropped_and_preserves_auto_restore() {
        let runner = fake(true, true, true);
        let (_, connection) = activate_staged(
            &cfg(),
            "wlan-test".into(),
            Some("previous-wifi".into()),
            runner.clone(),
            &StopToken::default(),
            &|| true,
        )
        .unwrap();
        assert!(!runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|args| args.iter().any(|v| v == "down")));
        drop(connection);
        let calls = runner.calls.lock().unwrap();
        assert!(calls.iter().any(|args| args.iter().any(|v| v == "delete")));
        assert!(!calls.iter().any(|args| args.iter().any(|v| v == "uuid")));
    }

    #[test]
    fn profile_failure_does_not_disconnect_or_reactivate_users_wifi() {
        let runner = fake(false, false, false);
        assert!(activate_staged(
            &cfg(),
            "wlan-test".into(),
            Some("previous-wifi".into()),
            runner.clone(),
            &StopToken::default(),
            &|| true,
        )
        .is_err());
        let calls = runner.calls.lock().unwrap();
        assert!(!calls
            .iter()
            .any(|args| args.iter().any(|v| v == "down" || v == "up")));
        assert!(calls.iter().any(|args| args.iter().any(|v| v == "delete")));
    }

    #[test]
    fn concurrent_profiles_do_not_delete_each_others_connection() {
        let runner = fake(true, true, true);
        let stop = StopToken::default();
        let (_, first) = activate_staged(&cfg(), "wlan-test".into(), None, runner.clone(), &stop, &|| true).unwrap();
        let (_, second) =
            activate_staged(&cfg(), "wlan-test".into(), None, runner.clone(), &stop, &|| true).unwrap();
        assert_ne!(first.profile, second.profile);
        let first_profile = first.profile.clone();
        drop(first);
        let calls = runner.calls.lock().unwrap();
        let deleted = calls
            .iter()
            .find(|args| args.iter().any(|v| v == "delete"))
            .unwrap();
        assert_eq!(deleted.last(), Some(&first_profile));
        assert!(!deleted.contains(&second.profile));
    }

    #[test]
    fn active_wifi_selection_ignores_wired_and_p2p_devices() {
        assert_eq!(active_wifi("wired:802-3-ethernet:eth-test\np2p:wifi-p2p:p2p-test\nwifi:802-11-wireless:wlan-test\n"),
            Some(("wifi".into(), "wlan-test".into())));
        assert!(active_wifi("::\n").is_none());
    }

    #[test]
    fn bssid_accepts_only_nonzero_unicast_addresses() {
        assert!(valid_bssid("02:00:00:00:00:01"));
        for value in [
            "",
            "00:00:00:00:00:00",
            "FF:FF:FF:FF:FF:FF",
            "01:00:00:00:00:01",
            "02:00:00:00:00",
            "02:00:00:00:00:GG",
        ] {
            assert!(!valid_bssid(value));
        }
    }

    #[test]
    fn advertised_channel_and_mhz_frequency_choose_the_same_band() {
        for (channel, frequency, band) in [
            (1, 2412, "bg"),
            (6, 2437, "bg"),
            (14, 2484, "bg"),
            (36, 5180, "a"),
            (149, 5745, "a"),
            (161, 5805, "a"),
        ] {
            assert_eq!(frequency_to_band_and_channel(channel), Some((band, channel)));
            assert_eq!(frequency_to_band_and_channel(frequency), Some((band, channel)));
        }
        for value in [0, 18, 200, 2413, 6000] {
            assert!(frequency_to_band_and_channel(value).is_none());
        }
    }

    #[test]
    fn restore_decision_respects_user_manual_wifi_switch() {
        // 已断开：允许恢复原连接
        assert!(should_restore_previous_connection("", "", "xiaomi-p2p-gc-1", "previous-wifi"));
        // 仍停留在临时连接：允许恢复原连接
        assert!(should_restore_previous_connection(
            "temp-uuid",
            "xiaomi-p2p-gc-1",
            "xiaomi-p2p-gc-1",
            "previous-wifi"
        ));
        // 已经自动回到原连接：无需重复拉起
        assert!(!should_restore_previous_connection(
            "previous-wifi",
            "HomeWiFi",
            "xiaomi-p2p-gc-1",
            "previous-wifi"
        ));
        // 用户手动切换到其他新 Wi-Fi：绝不抢回旧连接
        assert!(!should_restore_previous_connection(
            "user-new-wifi-uuid",
            "UserNewWiFi",
            "xiaomi-p2p-gc-1",
            "previous-wifi"
        ));
    }

    #[test]
    fn user_connecting_wifi_during_profile_add_aborts_before_connection_up_and_cleans_profile() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RaceNmcli {
            calls: Mutex<Vec<Vec<String>>>,
            user_connected: AtomicBool,
        }

        impl Nmcli for RaceNmcli {
            fn run(&self, args: &[&str], _timeout: Duration) -> Result<Output> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|s| (*s).to_owned()).collect());
                if args.contains(&"add") {
                    // 模拟在 `nmcli connection add` 期间用户连接了自己的 Wi-Fi。
                    self.user_connected.store(true, Ordering::Release);
                }
                let stdout = if args.contains(&"--active")
                    && self.user_connected.load(Ordering::Acquire)
                {
                    b"fixture-user-wifi:802-11-wireless:wlan-test\n".to_vec()
                } else {
                    Vec::new()
                };
                Ok(Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout,
                    stderr: Vec::new(),
                })
            }
        }

        let runner = Arc::new(RaceNmcli {
            calls: Mutex::new(Vec::new()),
            user_connected: AtomicBool::new(false),
        });
        assert!(activate_staged(
            &cfg(),
            "wlan-test".into(),
            None,
            runner.clone(),
            &StopToken::default(),
            &|| true,
        )
        .is_err());
        let calls = runner.calls.lock().unwrap();
        assert!(calls.iter().any(|args| args.iter().any(|v| v == "add")));
        assert!(calls.iter().any(|args| args.iter().any(|v| v == "--active")));
        assert!(
            !calls.iter().any(|args| args.iter().any(|v| v == "up")),
            "创建临时配置期间用户已连上 Wi-Fi 时绝不能再执行 connection up"
        );
        assert!(!calls.iter().any(|args| args.iter().any(|v| v == "down")));
        assert!(calls.iter().any(|args| args.iter().any(|v| v == "delete")));
    }

    #[test]
    fn revoked_permission_after_profile_add_aborts_before_connection_up() {
        // 保持活动网络不变，否则切网保护会在复核直连许可前中止。
        let runner = fake(true, true, false);
        let checked_after_add = std::cell::Cell::new(false);
        let will_associate = || {
            let added = runner
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|args| args.iter().any(|v| v == "add"));
            checked_after_add.set(added);
            false
        };
        assert!(activate_staged(
            &cfg(),
            "wlan-test".into(),
            None,
            runner.clone(),
            &StopToken::default(),
            &will_associate,
        )
        .is_err());
        assert!(
            checked_after_add.get(),
            "will_associate() 必须在 connection add 之后、connection up 之前执行"
        );
        let calls = runner.calls.lock().unwrap();
        assert!(!calls.iter().any(|args| args.iter().any(|v| v == "up")));
        assert!(!calls.iter().any(|args| args.iter().any(|v| v == "down")));
        assert!(calls.iter().any(|args| args.iter().any(|v| v == "delete")));
    }
}
