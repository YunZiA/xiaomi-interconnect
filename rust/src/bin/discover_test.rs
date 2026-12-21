//! Passive Xiaomi Lyra discovery diagnostic.
//!
//! Usage:
//!   cargo run --bin discover_test -- [seconds]
//!   cargo run --bin discover_test -- --json [seconds]
//!
//! This tool never advertises a fabricated Xiaomi identity.  The SRV port it
//! reports is UDP discovery metadata, not a clipboard TCP endpoint.

use clipboard_sync_native::continuity::discovery::mdns as discovery;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|arg| arg == "--json");
    let seconds = args
        .iter()
        .filter(|arg| !arg.starts_with("--"))
        .find_map(|arg| arg.parse::<u64>().ok())
        .unwrap_or(10);

    let devices = discovery::scan_once(Duration::from_secs(seconds))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&devices)?);
        return Ok(());
    }

    println!("Xiaomi Lyra passive scan: {} device(s)", devices.len());
    for (index, device) in devices.iter().enumerate() {
        println!(
            "{}. {} [{} address(es)] — UDP discovery port {}, KCP candidate {:?}, trust={}, connected={}, sync_capable={}",
            index + 1,
            device.device_name,
            device.ip_addresses.len(),
            device.discovery_port,
            device.kcp_port,
            serde_json::to_value(device.trust_state)?,
            serde_json::to_value(device.connection_state)?,
            device.sync_capable,
        );
    }
    if !devices.is_empty() {
        println!(
            "Visible devices are not yet authenticated. The discovery port must not be used as TCP."
        );
    }
    Ok(())
}
