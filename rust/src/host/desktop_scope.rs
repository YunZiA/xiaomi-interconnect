//! Associate the background daemon with its desktop application, even when it
//! was started by an installer, a terminal, or an XDG autostart entry.
//!
//! setsid() only detaches the terminal session; it does not change the cgroup.
//! Register before spawning the tray/runtime so all children inherit the same
//! application scope. This is optional integration, not a startup dependency.

use anyhow::{bail, Context};
use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SCOPE_PREFIX: &str = "app-com.xiaomi.interconnect-";
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(crate) fn register() -> anyhow::Result<()> {
    let current_cgroup = fs::read_to_string("/proc/self/cgroup")?;
    if is_application_scope(&current_cgroup) {
        return Ok(());
    }

    let pid = std::process::id();
    let unit = format!("{SCOPE_PREFIX}{pid}.scope");
    let deadline = Instant::now() + REGISTRATION_TIMEOUT;
    let mut command = registration_command(pid, &unit);
    run_until(&mut command, deadline)?;

    // StartTransientUnit returns a job, not confirmation that the PID has
    // already moved. Wait before creating any long-lived child processes.
    loop {
        if fs::read_to_string("/proc/self/cgroup")?
            .lines()
            .any(|line| line.ends_with(&format!("/app.slice/{unit}")))
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("desktop application scope was not ready within 2 seconds");
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn is_application_scope(cgroup: &str) -> bool {
    cgroup.lines().any(|line| {
        line.rsplit_once("/app.slice/")
            .and_then(|(_, unit)| unit.strip_prefix(SCOPE_PREFIX))
            .and_then(|suffix| suffix.strip_suffix(".scope"))
            .is_some_and(|instance| {
                !instance.is_empty() && instance.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

fn registration_command(pid: u32, unit: &str) -> Command {
    // busctl ships with systemd; no persistent service or environment import
    // is needed. Keep the daemon's actual graphical-session environment.
    let mut command = Command::new("busctl");
    command.args([
        "--user",
        "--timeout=2s",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        unit,
        "fail",
        "4",
        "Description",
        "s",
        "小米互联",
        "Slice",
        "s",
        "app.slice",
        "PIDs",
        "au",
        "1",
        &pid.to_string(),
        "CollectMode",
        "s",
        "inactive-or-failed",
        "0",
    ]);
    command
}

fn run_until(command: &mut Command, deadline: Instant) -> anyhow::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start systemd desktop-scope registration")?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => bail!("desktop-scope registration failed: {status}"),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            result => {
                // Do not let a stuck or unavailable session bus hang startup.
                let _ = child.kill();
                let _ = child.wait();
                result.context("wait for desktop-scope registration")?;
                bail!("desktop-scope registration timed out");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_own_scope_in_v1_and_v2_cgroups() {
        assert!(is_application_scope(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.xiaomi.interconnect-123.scope\n"
        ));
        assert!(is_application_scope(
            "2:cpu:/user.slice\n1:name=systemd:/user.slice/app.slice/app-com.xiaomi.interconnect-456.scope\n"
        ));
    }

    #[test]
    fn does_not_reuse_terminal_or_unrelated_scopes() {
        for cgroup in [
            "0::/user.slice/app.slice/ptyxis-spawn-123.scope",
            "0::/user.slice/app.slice/app-com.xiaomi.other-123.scope",
            "0::/user.slice/app.slice/app-com.xiaomi.interconnect-.scope",
            "0::/user.slice/app.slice/app-com.xiaomi.interconnect-123.scope/child",
            "0::/user.slice/app.slice/app-com.xiaomi.interconnect-123.service",
        ] {
            assert!(!is_application_scope(cgroup), "{cgroup}");
        }
    }

    #[test]
    fn registers_only_the_current_pid_with_a_desktop_id_scope() {
        let command = registration_command(123, "app-com.xiaomi.interconnect-123.scope");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(command.get_program(), "busctl");
        assert!(args.contains(&"--user"));
        assert!(args.contains(&"--timeout=2s"));
        assert_eq!(args[8], "app-com.xiaomi.interconnect-123.scope");
        assert_eq!(args[9], "fail");
        assert_eq!(&args[17..21], &["PIDs", "au", "1", "123"]);
        assert_eq!(
            &args[21..],
            &["CollectMode", "s", "inactive-or-failed", "0"]
        );
    }

    #[test]
    fn successful_registration_command_returns() {
        let mut command = Command::new("true");
        assert!(run_until(&mut command, Instant::now() + REGISTRATION_TIMEOUT).is_ok());
    }

    #[test]
    fn failed_or_missing_registration_command_returns_an_error() {
        let mut command = Command::new("false");
        assert!(run_until(&mut command, Instant::now() + REGISTRATION_TIMEOUT).is_err());
        let mut command = Command::new("/nonexistent/clipboard-sync-busctl");
        assert!(run_until(&mut command, Instant::now() + REGISTRATION_TIMEOUT).is_err());
    }

    #[test]
    fn stalled_registration_is_killed_and_reaped() {
        let mut command = Command::new("sleep");
        command.arg("10");
        let started = Instant::now();
        let error = run_until(&mut command, started + Duration::from_millis(30)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
