//! Production Xiaomi inbound service. Wire-compatible protocol machinery is
//! separated from CLI setup, identity/trust, routing, physical I/O and diagnostics.
mod authentication;
mod cli;
mod connected;
mod constants;
mod diagnostics;
mod identity;
mod physical;
mod protocol;
mod routes;
mod server;
mod session;

pub use cli::InboundServiceOptions;

/// Runs the inbound service on the calling thread. The GUI owns this thread;
/// events and commands travel through in-process channels, never a pipe.
pub fn run_service(options: InboundServiceOptions) -> anyhow::Result<()> {
    server::run(options)
}

