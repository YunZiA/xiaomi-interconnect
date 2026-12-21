//! NetBus 连通性探测 — 连接小米设备并尝试 NetBus 握手
//!
//! 用法:
//!   cargo run --bin netbus_probe -- <device_ip> [port]
//!
//! 设备 IP 从 mDNS 发现获取 (先跑 discover_test)。
//! 默认尝试端口 5353 (Lyra mDNS port) 和常见数据端口。

use clipboard_sync_native::{
    continuity::auth::key_agree::HandshakeFrame, legacy::channel::NetBusConnection,
};
use std::net::SocketAddr;
use std::str::FromStr;

// 小米设备可能监听的 NetBus 端口
const PROBE_PORTS: &[u16] = &[
    5353,  // Lyra mDNS port (SRV 记录指向这里)
    56666, // 旧 MiConnect 端口
    14929, // 本项目端口
    5222,  // XMPP (常见 IoT)
    8080,  // HTTP (常见)
    8888,  // 备用
    1883,  // MQTT
    4433,  // QUIC / 备用
    12345, // 常见 dev 端口
    23456, // 常见 dev 端口
];

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run --bin netbus_probe -- <device_ip> [port]");
        eprintln!("  device_ip: IP address of Xiaomi device (from discover_test)");
        eprintln!("  port: optional specific port; if omitted, probes multiple ports");
        return Ok(());
    }

    let ip = &args[1];

    // 指定端口
    if args.len() >= 3 {
        if let Ok(port) = args[2].parse::<u16>() {
            let addr = SocketAddr::from_str(&format!("{ip}:{port}"))?;
            println!("=== Connecting to {addr} ===");
            probe_single(addr).await;
        }
        return Ok(());
    }

    // 扫描多个端口
    println!("=== NetBus probe: scanning {ip} ===");
    for &port in PROBE_PORTS {
        let addr = SocketAddr::from_str(&format!("{ip}:{port}"))?;
        print!("  Port {port:>5}: ");
        let _ = std::io::Write::flush(&mut std::io::stdout());

        match tokio::time::timeout(std::time::Duration::from_secs(2), probe_single(addr)).await {
            Ok(_) => {}
            Err(_) => println!("timeout"),
        }
    }

    Ok(())
}

async fn probe_single(addr: SocketAddr) {
    // 1. TCP connect
    let mut conn = match NetBusConnection::connect(addr).await {
        Ok(c) => {
            println!("TCP connected!");
            c
        }
        Err(e) => {
            println!("TCP refused: {}", e);
            return;
        }
    };

    // 2. 等待对端发送数据 (观察初始握手帧)
    println!("  Waiting for handshake data...");

    match tokio::time::timeout(std::time::Duration::from_secs(5), conn.receive_raw_frame()).await {
        Ok(Ok((data_type, payload))) => {
            println!("  Received frame: type={} len={}", data_type, payload.len());
            if let Ok(frame) = HandshakeFrame::parse(&payload) {
                println!(
                    "  Handshake envelope: implementation={} family={:?} payload_field={} payload_len={}",
                    frame.handshake_type,
                    frame.msg_type,
                    frame.payload_field,
                    frame.payload.len()
                );
            } else {
                println!("  Payload was not a recognized HandshakeFrame (contents withheld)");
            }
        }
        Ok(Err(e)) => {
            println!("  Receive error: {}", e);
        }
        Err(_) => {
            println!("  No data received (timeout)");
        }
    }
}
