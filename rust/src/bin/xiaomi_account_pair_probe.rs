//! Privacy-safe Xiaomi AccountPair/MessageCenter probe CLI.

fn main() -> anyhow::Result<()> {
    clipboard_sync_native::continuity::session::outbound_manager::probe_main()
}
