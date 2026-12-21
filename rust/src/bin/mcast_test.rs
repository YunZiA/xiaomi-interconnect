//! 原始组播连通性测试 — 绕过 mDNS 库, 直接验证 wlo1 能否收发 224.0.0.251:5353
//!
//! 用法: cargo run --bin mcast_test -- [seconds]
//!
//! 目的: 判断"发现不到设备"是 (a) mDNS 库/协议问题, 还是 (b) 底层组播被
//!       TUN 代理阻断。直接发一个标准 mDNS PTR 查询, 看能否收到任何应答。

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;

/// 构造一个标准 mDNS 查询包 (QNAME=service_type, QTYPE=PTR, QCLASS=IN)
fn build_query(service: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    // header: id=0, flags=0 (standard query), qd=1, an/ns/ar=0
    buf.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in service.split('.') {
        if label.is_empty() {
            continue;
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0); // end of name
    buf.extend_from_slice(&[0, 12]); // QTYPE = PTR (12)
    buf.extend_from_slice(&[0, 1]); // QCLASS = IN
    buf
}

/// 解析 mDNS 包中出现的所有 QNAME/记录名 (含压缩指针), 用于观察对端在查询什么服务。
fn parse_names(data: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    if data.len() < 12 {
        return names;
    }
    let qd = ((data[4] as usize) << 8) | data[5] as usize;
    let an = ((data[6] as usize) << 8) | data[7] as usize;
    let ns = ((data[8] as usize) << 8) | data[9] as usize;
    let ar = ((data[10] as usize) << 8) | data[11] as usize;
    let mut pos = 12;

    // 只解析 question section 的名字 (足以看出对端在找什么服务)
    for _ in 0..qd {
        if let Some((name, next)) = read_name(data, pos) {
            names.push(name);
            pos = next + 4; // 跳过 qtype(2)+qclass(2)
        } else {
            break;
        }
    }
    // answer 段的记录名也一并收集 (RESPONSE 包里有价值)
    for _ in 0..(an + ns + ar) {
        if let Some((name, next)) = read_name(data, pos) {
            if next + 10 > data.len() {
                names.push(name);
                break;
            }
            let rdlen = ((data[next + 8] as usize) << 8) | data[next + 9] as usize;
            names.push(name);
            pos = next + 10 + rdlen;
        } else {
            break;
        }
    }
    names
}

/// 读取一个 DNS 名称, 返回 (名称, 名称结束后的偏移)。处理压缩指针。
fn read_name(data: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut end_after = pos;
    let mut guard = 0;
    loop {
        if pos >= data.len() || guard > 128 {
            break;
        }
        guard += 1;
        let len = data[pos];
        if len == 0 {
            if !jumped {
                end_after = pos + 1;
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= data.len() {
                return None;
            }
            if !jumped {
                end_after = pos + 2;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | data[pos + 1] as usize;
            pos = ptr;
            jumped = true;
            continue;
        }
        let start = pos + 1;
        let stop = start + len as usize;
        if stop > data.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&data[start..stop]).to_string());
        pos = stop;
    }
    Some((labels.join("."), end_after))
}

fn main() -> anyhow::Result<()> {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let local_ip: Ipv4Addr = std::env::var("CS_IP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(Ipv4Addr::new(192, 168, 0, 106));

    println!("=== raw multicast test on {local_ip}:{MDNS_PORT} for {secs}s ===");

    // 绑定到 5353, 允许复用 (avahi 也在监听)
    let socket = {
        use socket2::{Domain, Protocol, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_reuse_address(true)?;
        s.set_reuse_port(true)?;
        let bind_addr: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT);
        s.bind(&bind_addr.into())?;
        // 显式指定组播出口接口为真实 WiFi, 绕过 TUN 默认路由
        s.set_multicast_if_v4(&local_ip)?;
        s.join_multicast_v4(&MDNS_ADDR, &local_ip)?;
        s.set_read_timeout(Some(Duration::from_millis(500)))?;
        let u: UdpSocket = s.into();
        u
    };

    // 发送多个服务类型的查询
    let queries = [
        "_mi-connect._udp.local",
        "_services._dns-sd._udp.local", // 元查询: 列出所有服务类型
        "_googlecast._tcp.local",
    ];
    let dest = SocketAddrV4::new(MDNS_ADDR, MDNS_PORT);
    for q in queries {
        let pkt = build_query(q);
        match socket.send_to(&pkt, dest) {
            Ok(n) => println!("[send] {q} query: {n} bytes → {dest}"),
            Err(e) => println!("[send] {q} FAILED: {e}"),
        }
    }

    println!("[recv] listening for any mDNS traffic...\n");
    let start = Instant::now();
    let mut buf = [0u8; 4096];
    let mut count = 0;
    while start.elapsed() < Duration::from_secs(secs) {
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                count += 1;
                let is_response = n >= 3 && (buf[2] & 0x80) != 0;
                let names = parse_names(&buf[..n]);
                println!(
                    "[recv] {n} bytes from {from} ({}) names={names:?}",
                    if is_response { "RESPONSE" } else { "query" }
                );
            }
            Err(_) => {} // timeout tick
        }
    }

    println!("\n=== received {count} packet(s) in {secs}s ===");
    if count == 0 {
        println!("→ 组播完全静默: 底层被阻断 (TUN 代理 / 防火墙 / AP 隔离)");
    } else {
        println!("→ 组播可收到流量: mDNS 层可用");
    }
    Ok(())
}
