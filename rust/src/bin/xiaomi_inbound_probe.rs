//! Compatibility executable name for the production inbound service.
fn main() -> anyhow::Result<()> {
    clipboard_sync_native::continuity::session::inbound::run()
}
