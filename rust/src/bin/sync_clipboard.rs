//! Xiaomi clipboard protocol readiness diagnostic.
//!
//! This command validates the locally implemented `universalClipboard`
//! payload format and scans for Xiaomi Lyra advertisements.  It intentionally
//! does not accept account passwords on the command line and does not report a
//! send before an authenticated MessageCenter transport exists.

use clipboard_sync_native::continuity::{
    clipboard::topic_payload::TopicMessage, discovery::mdns as discovery,
};
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    let seconds = std::env::args()
        .skip(1)
        .find_map(|arg| arg.parse::<u64>().ok())
        .unwrap_or(10);

    // A generic in-memory value checks encoding without reading or printing the
    // user's clipboard contents.
    let payload = TopicMessage::new_text(0, "protocol-self-check").to_message_data()?;
    println!(
        "universalClipboard payload encoder ready (base={}B, extend={}B)",
        payload.base_data.len(),
        payload.extend_data.len()
    );

    let devices = discovery::scan_once(Duration::from_secs(seconds))?;
    println!("Lyra discovery observed {} device(s).", devices.len());
    println!("Clipboard transport status: awaiting trusted Xiaomi MessageCenter identity.");
    anyhow::bail!("clipboard was not sent: authenticated Xiaomi transport is not implemented")
}
