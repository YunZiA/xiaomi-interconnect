//! 单次授权的 Linux P2P 客户端。没有常驻服务、命令行网络参数或系统策略安装。
//! 标准输入是父进程持有的租约。关闭后只删除本次申请的组，组接口随之回收地址和路由。

#[path = "../client_request.rs"]
mod client_request;
mod supplicant;

use client_request::{valid_interface, Request};
use std::fs;
use std::io::{self, BufRead, Write};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};
use supplicant::{Control, Socket};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u8)]
enum Failure {
    Unsafe = 10,
    Control,
    Join,
    Mismatch,
    Timeout,
    Address,
}

fn parse_request(line: &str) -> Option<Request<'_>> {
    let mut fields = line.strip_suffix('\n')?.split('\t');
    let request = Request {
        primary: fields.next()?,
        ssid: fields.next()?,
        password: fields.next()?,
        bssid: fields.next()?,
        frequency: fields.next()?.parse().ok()?,
        local: fields.next()?.parse().ok()?,
        peer: fields.next()?.parse().ok()?,
    };
    (fields.next().is_none() && request.valid()).then_some(request)
}

fn parent_present() -> bool {
    let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // SAFETY: `&mut fd` 指向单个已初始化的栈上 `libc::pollfd`，`nfds = 1` 与缓冲区长度严格一致。
    unsafe { libc::poll(&mut fd, 1, 0) == 0 }
}

fn ifindex(name: &str) -> Option<u32> {
    fs::read_to_string(format!("/sys/class/net/{name}/ifindex")).ok()?.trim().parse().ok()
}

fn siblings(primary: &str) -> Result<Vec<String>, Failure> {
    let radio = fs::canonicalize(format!("/sys/class/net/{primary}/phy80211")).map_err(|_| Failure::Unsafe)?;
    let mut names = Vec::new();
    for entry in fs::read_dir("/sys/class/net").map_err(|_| Failure::Unsafe)? {
        let entry = entry.map_err(|_| Failure::Unsafe)?;
        if entry.file_name() != primary && fs::canonicalize(entry.path().join("phy80211")).ok().as_ref() == Some(&radio) {
            names.push(entry.file_name().into_string().map_err(|_| Failure::Unsafe)?);
        }
    }
    Ok(names)
}

fn interface_type(name: &str, expected: &str) -> bool {
    Command::new("/usr/sbin/iw").args(["dev", name, "info"]).env_clear().env("LC_ALL", "C")
        .stdin(Stdio::null()).stderr(Stdio::null()).output().is_ok_and(|result| {
            result.status.success() && String::from_utf8_lossy(&result.stdout).lines()
                .any(|line| line.trim().strip_prefix("type ") == Some(expected))
        })
}

struct Group<'a> {
    manager: &'a Socket,
    interface: String,
    index: u32,
    control: Socket,
}

impl<'a> Group<'a> {
    fn claim(manager: &'a Socket, request: &Request<'_>) -> Result<Self, Failure> {
        // P2P_GROUP_ADD 同步创建组接口，关联本身异步。禁止按名称猜测并删除旧组。
        let mut candidates = siblings(request.primary)?;
        if candidates.len() != 1 { return Err(Failure::Join) }
        let interface = candidates.pop().unwrap();
        if !valid_interface(&interface) || !interface.starts_with("p2p-") || interface == request.primary {
            return Err(Failure::Unsafe);
        }
        let index = ifindex(&interface).ok_or(Failure::Join)?;
        let control = Socket::open(&interface)?;
        if !supplicant::matches_network(&control, request.ssid)? { return Err(Failure::Mismatch) }
        let group = Self { manager, interface, index, control };
        // 只在本次新建的接口上拒绝 IPv6 路由通告，不影响系统默认值或主网。
        let sysctl = format!("/proc/sys/net/ipv6/conf/{}/accept_ra", group.interface);
        if std::path::Path::new(&sysctl).exists() {
            fs::write(sysctl, b"0").map_err(|_| Failure::Unsafe)?;
        }
        Ok(group)
    }

    fn configure(&self, request: &Request<'_>) -> Result<(), Failure> {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if !parent_present() || ifindex(&self.interface) != Some(self.index) { return Err(Failure::Unsafe) }
            if supplicant::completed(&self.control.query("STATUS")?, request)? { break }
            if Instant::now() >= deadline { return Err(Failure::Timeout) }
            std::thread::sleep(Duration::from_millis(100));
        }
        // nl80211 可在关联阶段才设置最终类型，配置地址前必须已是独立 P2P 客户端。
        if !interface_type(&self.interface, "P2P-client") { return Err(Failure::Unsafe) }
        let ip = |args: &[&str]| {
            if !parent_present() || ifindex(&self.interface) != Some(self.index) { return Err(Failure::Unsafe) }
            if Command::new("/usr/bin/ip").env_clear().arg("-4").args(args)
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
                Ok(())
            } else { Err(Failure::Address) }
        };
        // 只添加对端主机路由，不覆盖网段、默认路由、DNS 或已有的同目的路由。
        ip(&["address", "add", &format!("{}/32", request.local), "dev", &self.interface])?;
        ip(&["route", "add", &format!("{}/32", request.peer), "dev", &self.interface,
            "scope", "link", "src", &request.local.to_string()])
    }
}

fn release(manager: &impl Control, name: &str, index: u32, current: Option<u32>) {
    if current == Some(index) {
        let _ = manager.apply(&format!("P2P_GROUP_REMOVE {name}"));
    }
}

impl Drop for Group<'_> {
    fn drop(&mut self) {
        release(self.manager, &self.interface, self.index, ifindex(&self.interface));
    }
}

fn run() -> Result<(), Failure> {
    use std::io::Read;
    // 仅允许经系统授权单独执行，无需 setuid 安装。
    // SAFETY: `libc::geteuid` 为无前置条件的只读 POSIX 系统调用，线程安全且无内存安全风险。
    if unsafe { libc::geteuid() } != 0 || std::env::args_os().len() != 1 { return Err(Failure::Unsafe) }
    let mut out = io::stdout().lock();
    let mut input = io::stdin().lock();
    writeln!(out, "READY").map_err(|_| Failure::Unsafe)?;
    let mut line = String::new();
    input.by_ref().take(192).read_line(&mut line).map_err(|_| Failure::Unsafe)?;
    let request = parse_request(&line).ok_or(Failure::Unsafe)?;
    let primary = request.primary;
    if !interface_type(primary, "managed") || !siblings(primary)?.is_empty() { return Err(Failure::Unsafe) }
    let manager = Socket::open(&format!("p2p-dev-{primary}"))?;
    supplicant::start(&manager, &request, parent_present)?;
    let group = Group::claim(&manager, &request)?;
    group.configure(&request)?;
    writeln!(out, "{}", group.interface).map_err(|_| Failure::Unsafe)?;
    drop(line);
    let _ = input.read(&mut [0]);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => ExitCode::from(reason as u8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_truncated_or_injected_pipe_request_cannot_start_a_group() {
        let line = "wifi-test\tDIRECT-sample\tfixture key\t\t2412\t10.99.10.2\t10.99.10.1\n";
        assert_eq!(parse_request(line).unwrap().frequency, 2412);
        assert!(parse_request(line.trim()).is_none());
        assert!(parse_request(&line.replace(" key", "\tmore")).is_none());
        assert!(parse_request(&line.replace("wifi-test", "../wifi-test")).is_none());
    }

    #[test]
    fn removing_the_group_never_touches_a_replacement_or_an_unrelated_group() {
        #[derive(Default)]
        struct Log(std::cell::RefCell<Vec<String>>);
        impl Control for Log {
            fn query(&self, command: &str) -> Result<String, Failure> {
                self.0.borrow_mut().push(command.into());
                Ok("OK".into())
            }
        }
        let log = Log::default();
        for index in [None, Some(9), Some(7)] { release(&log, "p2p-fixture", 7, index); }
        assert_eq!(*log.0.borrow(), ["P2P_GROUP_REMOVE p2p-fixture"]);
    }
}
