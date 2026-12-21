//! 将后台进程归属到桌面应用对应的 systemd scope（即使由安装器、终端或 XDG 自启动拉起）。
//!
//! `setsid()` 仅脱离终端会话而不会切换 cgroup；应在创建运行时与子进程前注册，
//! 使后续子进程继承同一应用 scope。该集成为可选增强，不作为启动强依赖。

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

    // `StartTransientUnit` 返回的是异步任务而非 PID 已迁入的确认；创建常驻子进程前先等待迁入完成。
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
    // `busctl` 随 systemd 默认提供，无需持久化 service 单元或导入环境变量，从而保留原有图形会话环境。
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
                // 避免异常或不可用的会话总线阻塞启动流程。
                let _ = child.kill();
                let _ = child.wait();
                result.context("wait for desktop-scope registration")?;
                bail!("desktop-scope registration timed out");
            }
        }
    }
}

