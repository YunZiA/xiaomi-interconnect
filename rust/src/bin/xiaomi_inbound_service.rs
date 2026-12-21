fn main() -> anyhow::Result<()> {
    clipboard_sync_native::continuity::session::inbound::run()
}
