//! Directional D2D encryption used after Xiaomi logical authentication.
//!
//! Native `D2DKeyContext` stores two AES-256 keys: one for outgoing data and
//! one for incoming data.  Its exact envelope is:
//!
//! ```text
//! nonce (12 bytes) || ciphertext (N bytes) || GCM tag (16 bytes)
//! ```
//!
//! AES-GCM uses no additional authenticated data.  Keys are intentionally not
//! printable and are never exposed through accessors.

use anyhow::bail;

use super::key_agree::{aes_gcm_decrypt, aes_gcm_encrypt};

pub const D2D_KEY_LEN: usize = 32;
pub const D2D_NONCE_LEN: usize = 12;
pub const D2D_TAG_LEN: usize = 16;
pub const D2D_ENVELOPE_OVERHEAD: usize = D2D_NONCE_LEN + D2D_TAG_LEN;
pub const MAX_D2D_PLAINTEXT_LEN: usize = 1024 * 1024;

/// Two keys with direction defined from the local peer's point of view.
///
/// Deliberately does not implement `Debug`: connection keys must not appear in
/// logs, panic diagnostics or assertion output.
#[derive(Clone)]
pub struct DirectionalD2dKeys {
    pub outbound: Vec<u8>,
    pub inbound: Vec<u8>,
}

impl DirectionalD2dKeys {
#[cfg(target_os = "linux")]
    pub fn new(outbound: impl AsRef<[u8]>, inbound: impl AsRef<[u8]>) -> Self {
        Self {
            outbound: outbound.as_ref().to_vec(),
            inbound: inbound.as_ref().to_vec(),
        }
    }

    pub fn from_shared_session_key(session_key: impl AsRef<[u8]>) -> Self {
        Self {
            outbound: session_key.as_ref().to_vec(),
            inbound: session_key.as_ref().to_vec(),
        }
    }

    /// Encrypt non-empty application/protocol data with the outgoing key.
    pub fn seal_outbound(&self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        validate_plaintext(plaintext)?;
        aes_gcm_encrypt(&self.outbound, plaintext)
    }

    /// Authenticate and decrypt an incoming native D2D envelope.
    pub fn open_inbound(&self, envelope: &[u8]) -> anyhow::Result<Vec<u8>> {
        if envelope.len() <= D2D_ENVELOPE_OVERHEAD {
            bail!("Xiaomi D2D AES-GCM envelope is too short");
        }
        if envelope.len() > MAX_D2D_PLAINTEXT_LEN + D2D_ENVELOPE_OVERHEAD {
            bail!("Xiaomi D2D AES-GCM envelope is too large");
        }
        aes_gcm_decrypt(&self.inbound, envelope)
    }

}

fn validate_plaintext(plaintext: &[u8]) -> anyhow::Result<()> {
    if plaintext.is_empty() {
        bail!("Xiaomi D2D plaintext is empty");
    }
    if plaintext.len() > MAX_D2D_PLAINTEXT_LEN {
        bail!("Xiaomi D2D plaintext is too large");
    }
    Ok(())
}

