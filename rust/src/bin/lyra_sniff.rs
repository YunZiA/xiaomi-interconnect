//! Lyra mDNS 抓包 — 解析小米设备对 _lyra-mdns._udp 的完整响应
//!
//! 用法: cargo run --bin lyra_sniff -- [seconds]
//!
//! 目的: 网络上的真实报文即规范。抓取小米设备 (_lyra-mdns._udp) 响应的
//!       SRV(端口/主机) + TXT(键值) + A(IP), 得到我们要模仿的广播格式
//!       和要连接的目标端口。

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;

fn build_query(service: &str) -> Vec<u8> {
    let mut buf = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in service.split('.') {
        if label.is_empty() {
            continue;
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
    buf.extend_from_slice(&[0, 12, 0, 1]); // PTR, IN
    buf
}

/// 解析 DNS 名 (处理压缩指针), 返回 (name, next_offset)
fn read_name(data: &[u8], mut pos: usize) -> (String, usize) {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut next = pos;
    let mut guard = 0;
    while pos < data.len() && guard < 128 {
        guard += 1;
        let len = data[pos];
        if len == 0 {
            pos += 1;
            if !jumped {
                next = pos;
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= data.len() {
                break;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | data[pos + 1] as usize;
            if !jumped {
                next = pos + 2;
            }
            jumped = true;
            pos = ptr;
            continue;
        }
        let l = len as usize;
        if pos + 1 + l > data.len() {
            break;
        }
        labels.push(String::from_utf8_lossy(&data[pos + 1..pos + 1 + l]).to_string());
        pos += 1 + l;
    }
    (labels.join("."), next)
}

fn main() -> anyhow::Result<()> {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let local_ip: Ipv4Addr = std::env::var("CS_IP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(Ipv4Addr::new(192, 168, 0, 106));

    println!("=== Lyra sniff on {local_ip} for {secs}s ===");

    let socket = {
        use socket2::{Domain, Protocol, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_reuse_address(true)?;
        s.set_reuse_port(true)?;
        s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
        s.set_multicast_if_v4(&local_ip)?;
        s.join_multicast_v4(&MDNS_ADDR, &local_ip)?;
        s.set_read_timeout(Some(Duration::from_millis(500)))?;
        let u: UdpSocket = s.into();
        u
    };

    let dest = SocketAddrV4::new(MDNS_ADDR, MDNS_PORT);
    // 主动查询 lyra 服务类型, 促使设备应答
    for q in ["_lyra-mdns._udp.local", "_mi-connect._udp.local"] {
        let _ = socket.send_to(&build_query(q), dest);
    }

    let start = Instant::now();
    let mut buf = [0u8; 8192];
    while start.elapsed() < Duration::from_secs(secs) {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let data = &buf[..n];
        if n < 12 {
            continue;
        }
        let is_response = (data[2] & 0x80) != 0;
        if !is_response {
            continue;
        }

        let qd = ((data[4] as usize) << 8) | data[5] as usize;
        let an = ((data[6] as usize) << 8) | data[7] as usize;
        let ns = ((data[8] as usize) << 8) | data[9] as usize;
        let ar = ((data[10] as usize) << 8) | data[11] as usize;
        let total = an + ns + ar;

        // 只关心含 lyra / mi-connect 的响应
        let whole = String::from_utf8_lossy(data);
        let is_lyra = whole.contains("lyra") || whole.contains("mi-connect");
        if !is_lyra {
            continue;
        }

        println!("\n╔═══ RESPONSE {n}B from {from}  (an={an} ns={ns} ar={ar})");

        let mut pos = 12;
        for _ in 0..qd {
            let (_, p) = read_name(data, pos);
            pos = p + 4;
        }
        for _ in 0..total {
            if pos + 10 > data.len() {
                break;
            }
            let (name, p) = read_name(data, pos);
            pos = p;
            let rtype = ((data[pos] as usize) << 8) | data[pos + 1] as usize;
            pos += 8; // type(2)+class(2)+ttl(4)
            let rdlen = ((data[pos] as usize) << 8) | data[pos + 1] as usize;
            pos += 2;
            let rdend = (pos + rdlen).min(data.len());
            match rtype {
                12 => {
                    let (t, _) = read_name(data, pos);
                    println!("  PTR   {name} → {t}");
                }
                33 => {
                    if pos + 6 <= data.len() {
                        let port = ((data[pos + 4] as u16) << 8) | data[pos + 5] as u16;
                        let (target, _) = read_name(data, pos + 6);
                        println!("  SRV   {name} → {target}:{port}");
                    }
                }
                16 => {
                    print!("  TXT   {name}:");
                    let mut tp = pos;
                    while tp < rdend {
                        let l = data[tp] as usize;
                        tp += 1;
                        if l == 0 || tp + l > rdend {
                            break;
                        }
                        print!(" [{}]", String::from_utf8_lossy(&data[tp..tp + l]));
                        tp += l;
                    }
                    println!();
                }
                1 => {
                    if pos + 4 <= data.len() {
                        println!(
                            "  A     {name} → {}.{}.{}.{}",
                            data[pos],
                            data[pos + 1],
                            data[pos + 2],
                            data[pos + 3]
                        );
                    }
                }
                28 => {
                    println!("  AAAA  {name} (ipv6)");
                }
                _ => {
                    println!("  T{rtype:<4} {name} ({rdlen}B)");
                }
            }
            pos = rdend;
        }
    }
    println!("\n=== done ===");
    Ok(())
}
