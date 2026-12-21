//! Legacy command retained as a safe Lyra discovery diagnostic.
//!
//! Previous revisions advertised a guessed Xiaomi identity and opened a TCP
//! listener on the mDNS SRV port.  Runtime inspection proved that behavior was
//! incorrect: the port is a UDP discovery endpoint, while trusted data routing
//! is established by Xiaomi Networking/MessageCenter after identity sync.

use clipboard_sync_native::continuity::discovery::mdns as discovery;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    let seconds = std::env::args()
        .skip(1)
        .find_map(|arg| arg.parse::<u64>().ok())
        .unwrap_or(10);
    let devices = discovery::scan_once(Duration::from_secs(seconds))?;
    println!("Observed {} Xiaomi Lyra device(s).", devices.len());
    println!("No TCP listener was started and no Xiaomi identity was advertised.");
    println!(
        "Next required layer: authenticated miconnect identity + trust/AdvKey sync + MessageCenter."
    );
    Ok(())
}
