//! cli responsibilities of the Xiaomi inbound service.
use anyhow::bail;
use anyhow::Context;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct InboundServiceOptions {
    pub accept_timeout: Duration,
    pub observe_duration: Duration,
    pub bind_port: u16,
    pub data_dir: PathBuf,
}

impl Default for InboundServiceOptions {
    fn default() -> Self {
        Self {
            accept_timeout: Duration::from_secs(60),
            observe_duration: Duration::from_secs(30),
            bind_port: crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT,
            data_dir: PathBuf::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub(super) accept_timeout: Duration,
    pub(super) observe_duration: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            accept_timeout: Duration::from_secs(60),
            observe_duration: Duration::from_secs(30),
        }
    }
}

pub(super) enum Invocation {
    Run(Options),
    Help,
}

pub(super) fn parse_options(args: impl IntoIterator<Item = String>) -> anyhow::Result<Invocation> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--accept-seconds" => {
                let value = args
                    .next()
                    .context("--accept-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --accept-seconds")?;
                options.accept_timeout = Duration::from_secs(value.clamp(1, 300));
            }
            "--observe-seconds" => {
                let value = args
                    .next()
                    .context("--observe-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --observe-seconds")?;
                options.observe_duration = Duration::from_secs(value.clamp(3, 300));
            }
            "--help" | "-h" => {
                return Ok(Invocation::Help);
            }
            _ => bail!("unknown argument {arg}"),
        }
    }
    Ok(Invocation::Run(options))
}

pub(super) fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(super) fn default_data_dir() -> anyhow::Result<PathBuf> {
    if let Some(directory) = std::env::var_os("CLIPBOARD_SYNC_DATA_DIR") {
        let directory = PathBuf::from(directory);
        if !directory.is_absolute() {
            bail!("CLIPBOARD_SYNC_DATA_DIR must be absolute");
        }
        return Ok(directory);
    }
    if let Some(dir) = directories::ProjectDirs::from("", "", "clipboard-sync") {
        return Ok(dir.data_local_dir().to_path_buf());
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".local/share/clipboard-sync"));
    }
    Ok(PathBuf::from(".clipboard-sync"))
}
