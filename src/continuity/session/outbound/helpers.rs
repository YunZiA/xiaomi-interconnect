use super::*;

pub(super) use interconnect_core::sdk::protocol::session::physical::unique_kcp_endpoints;
pub(super) use interconnect_core::sdk::protocol::session::client_auth::{classify_handshake_error, handshake_alert, decode_first_field_varint};

pub(super) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(super) fn write_ready_signal(path: &Path) -> anyhow::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .context("create Xiaomi probe ready file")?;
    file.write_all(b"ready\n")
        .context("write Xiaomi probe ready file")?;
    file.sync_all().context("sync Xiaomi probe ready file")?;
    Ok(())
}

pub(super) use crate::continuity::session::shared_routes::random_nonzero_u32;
pub(super) use crate::host::clock::{linux_monotonic_ms, protocol_unix_ms as unix_timestamp_ms};

pub(super) fn random_nonzero_u8() -> u8 {
    loop {
        let value = (rand::rng().next_u32() & 0xff) as u8;
        if value != 0 {
            return value;
        }
    }
}

pub(super) fn yes_no(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}
