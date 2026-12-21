//! 广谱 mDNS 扫描 — 用 DNS-SD 元查询列出局域网上所有服务类型。
//!
//! 用途: 确认组播在本网络上是否真的能工作 (排除 AP 隔离 / 代理劫持),
//! 并观察小米设备暴露了哪些真实服务类型。
//!
//! 用法: cargo run --bin mdns_scan_all -- [seconds]

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

// DNS-SD 服务类型枚举元查询: 返回网络上所有 _xxx._tcp / _udp 类型
const META_QUERY: &str = "_services._dns-sd._udp.local.";

fn main() -> anyhow::Result<()> {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);

    let daemon = ServiceDaemon::new()?;
    daemon.disable_interface(IfKind::Name("Meta".into()))?;
    daemon.disable_interface(IfKind::Addr(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))))?;

    println!("=== enumerating ALL mDNS service types for {secs}s ===");
    let receiver = daemon.browse(META_QUERY)?;

    let start = Instant::now();
    let mut types: BTreeSet<String> = BTreeSet::new();

    while start.elapsed() < Duration::from_secs(secs) {
        let remaining = Duration::from_secs(secs).saturating_sub(start.elapsed());
        match receiver.recv_timeout(remaining.min(Duration::from_secs(2))) {
            Ok(ServiceEvent::ServiceFound(_ty, name)) => {
                if types.insert(name.clone()) {
                    println!("[type] {name}");
                }
            }
            Ok(ServiceEvent::ServiceResolved(info)) => {
                println!(
                    "[resolved] {} @ {:?}",
                    info.get_fullname(),
                    info.get_addresses()
                );
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }

    println!("\n=== found {} service type(s) ===", types.len());
    for t in &types {
        println!("  {t}");
    }
    let _ = daemon.shutdown();
    Ok(())
}
