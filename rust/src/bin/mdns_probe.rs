//! mDNS 发现连通性实测工具
//!
//! 用法:
//!   cargo run --bin mdns_probe -- [seconds]
//!
//! 功能:
//!   1. 注册本机为 `_mi-connect._udp` 服务 (让小米设备能看到我们)
//!   2. 同时浏览 `_mi-connect._udp`, 打印所有发现的服务及 TXT 记录
//!   3. 观察是否能收到小米手机/平板的广播
//!
//! 这是"代码正确"到"网络真能通"之间的验证步骤。

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MI_CONNECT_SERVICE: &str = "_mi-connect._udp.local.";

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn main() -> anyhow::Result<()> {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);

    println!("=== mDNS probe: browsing {MI_CONNECT_SERVICE} for {secs}s ===");

    let daemon = ServiceDaemon::new()?;

    // 0) 只在真实局域网接口上收发 mDNS。
    //    实测发现代理/TUN 虚拟接口 (如 clash 的 198.18.0.1 "Meta") 会劫持
    //    组播通告, 导致服务只绑到虚拟接口, 小米设备(在真实 WiFi 上)收不到。
    //    策略: 禁用全部, 再按需启用真实接口。可用环境变量 CS_IFACE 指定接口名。
    use mdns_sd::IfKind;
    use std::net::{IpAddr, Ipv4Addr};
    daemon.disable_interface(IfKind::Name("Meta".into()))?;
    daemon.disable_interface(IfKind::Addr(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))))?;
    if let Ok(iface) = std::env::var("CS_IFACE") {
        daemon.disable_interface(IfKind::All)?;
        daemon.enable_interface(IfKind::Name(iface.clone()))?;
        println!("[iface] enabled only: {iface}");
    } else {
        println!("[iface] disabled proxy iface 'Meta'/198.18.0.1");
    }

    // 1) 注册本机服务
    let device_id = "probe-linux-0001";
    let device_name = "linux-probe";
    let digest = Sha256::digest(device_id.as_bytes());
    let id_hash = [digest[0], digest[1], digest[2]];
    let suffix = hex::encode(id_hash);
    let instance = format!("{device_name}({suffix})");
    let hostname = format!("{device_name}-{suffix}.local.");

    let version = ((1u32 << 16) | 5u32).to_string();
    let props: Vec<(&str, String)> = vec![
        ("version", version),
        ("apps", "[1]".to_string()),
        ("flags", b64(&[0u8])),
        ("name", device_name.to_string()),
        ("idHash", b64(&id_hash)),
        ("commonData", "0".to_string()),
        ("dev", "3".to_string()),
        ("sec", "0".to_string()),
        ("appsData", b64(&[0u8])),
        ("cs_device_id", device_id.to_string()),
        ("cs_port", "14929".to_string()),
    ];
    let props_ref: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let info = ServiceInfo::new(
        MI_CONNECT_SERVICE,
        &instance,
        &hostname,
        "",
        56666,
        &props_ref[..],
    )?
    .enable_addr_auto();

    daemon.register(info)?;
    println!(
        "[register] advertised '{instance}' ({MI_CONNECT_SERVICE}) port 56666 idHash={}",
        hex::encode(id_hash)
    );

    // 2) 浏览
    let receiver = daemon.browse(MI_CONNECT_SERVICE)?;
    println!("[browse] started. Waiting for services...\n");

    let start = Instant::now();
    let mut found: HashMap<String, ()> = HashMap::new();

    while start.elapsed() < Duration::from_secs(secs) {
        let remaining = Duration::from_secs(secs).saturating_sub(start.elapsed());
        match receiver.recv_timeout(remaining.min(Duration::from_secs(2))) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let full = info.get_fullname().to_string();
                if found.insert(full.clone(), ()).is_some() {
                    continue;
                }
                println!("─── RESOLVED: {full}");
                println!("    host: {}", info.get_hostname());
                println!("    addrs: {:?}", info.get_addresses());
                println!("    port: {}", info.get_port());
                let props = info.get_properties();
                println!("    TXT ({} keys):", props.iter().count());
                for p in props.iter() {
                    let key = p.key();
                    let val = p.val_str();
                    println!("      {key} = {val}");
                }
                println!();
            }
            Ok(ServiceEvent::ServiceFound(_ty, name)) => {
                println!("[found]   {name}");
            }
            Ok(ServiceEvent::SearchStarted(ty)) => {
                println!("[search]  {ty}");
            }
            Ok(ServiceEvent::ServiceRemoved(_ty, name)) => {
                println!("[removed] {name}");
            }
            Ok(_) => {}
            Err(_) => {} // timeout tick, keep looping
        }
    }

    println!("\n=== done. resolved {} unique service(s) ===", found.len());
    let _ = daemon.shutdown();
    Ok(())
}
