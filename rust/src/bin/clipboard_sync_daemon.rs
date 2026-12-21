//! Long-lived Linux clipboard synchronization daemon.
//!
//! The daemon owns the native clipboard monitor, Xiaomi runtime and local
//! storage. Flutter connects through the per-user Unix socket and can exit
//! without interrupting synchronization.

use clipboard_sync_native::daemon::{
    default_data_directory, default_socket_path, run, DaemonConfig,
};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    for candidate in [
        default_data_directory().join("daemon.log"),
        std::path::PathBuf::from("/run/user/1000/clipboard-sync/daemon.log"),
    ] {
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.len() > 2 * 1024 * 1024 {
                let _ = std::fs::write(&candidate, b"");
            }
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let mut data_directory = default_data_directory();
    let mut socket_path = default_socket_path();
    let mut ui_executable = None;
    let mut args = std::env::args().skip(1);

    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--data-dir" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--data-dir requires a path"))?;
                data_directory = PathBuf::from(value);
            }
            "--socket" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--socket requires a path"))?;
                socket_path = PathBuf::from(value);
            }
            "--ui" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--ui requires an executable path"))?;
                ui_executable = Some(PathBuf::from(value));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: clipboard_sync_daemon [--data-dir PATH] [--socket PATH] [--ui PATH]"
                );
                return Ok(());
            }
            _ => anyhow::bail!("unknown argument: {argument}"),
        }
    }

    run(DaemonConfig {
        data_directory,
        socket_path,
        ui_executable,
    })
}
