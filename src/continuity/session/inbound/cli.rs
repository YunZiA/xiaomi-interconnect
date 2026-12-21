//! cli responsibilities of the Xiaomi inbound service.
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct InboundServiceOptions {
    pub accept_timeout: Duration,
    pub bind_port: u16,
    pub data_dir: PathBuf,
}

impl Default for InboundServiceOptions {
    fn default() -> Self {
        Self {
            accept_timeout: Duration::from_secs(60),
            bind_port: crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT,
            data_dir: PathBuf::new(),
        }
    }
}

pub(super) fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}
