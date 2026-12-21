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

pub fn run() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();
    server::run()
}

#[cfg(test)]
mod tests;
