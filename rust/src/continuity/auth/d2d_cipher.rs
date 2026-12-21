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

#[cfg(test)]
use super::key_agree::aes_gcm_encrypt_with_nonce;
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

    #[cfg(test)]
    fn seal_outbound_with_nonce(
        &self,
        nonce: &[u8; D2D_NONCE_LEN],
        plaintext: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        validate_plaintext(plaintext)?;
        aes_gcm_encrypt_with_nonce(&self.outbound, nonce, plaintext)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_native_envelope_layout_and_peer_direction_roundtrip() {
        let client_to_server = [0x11; D2D_KEY_LEN];
        let server_to_client = [0x22; D2D_KEY_LEN];
        let client = DirectionalD2dKeys::new(client_to_server, server_to_client);
        let server = DirectionalD2dKeys::new(server_to_client, client_to_server);
        let nonce = [0x33; D2D_NONCE_LEN];

        let envelope = client
            .seal_outbound_with_nonce(&nonce, b"message-center")
            .unwrap();
        assert_eq!(&envelope[..D2D_NONCE_LEN], &nonce);
        assert_eq!(
            envelope.len(),
            D2D_NONCE_LEN + b"message-center".len() + D2D_TAG_LEN
        );
        assert_eq!(server.open_inbound(&envelope).unwrap(), b"message-center");
    }

    #[test]
    fn local_inbound_key_is_not_mistaken_for_local_outbound_key() {
        let keys = DirectionalD2dKeys::new([1; D2D_KEY_LEN], [2; D2D_KEY_LEN]);
        let envelope = keys
            .seal_outbound_with_nonce(&[3; D2D_NONCE_LEN], b"secret")
            .unwrap();
        assert!(keys.open_inbound(&envelope).is_err());
    }

    #[test]
    fn confirmed_device_auth_shared_key_path_roundtrips_locally() {
        let keys = DirectionalD2dKeys::from_shared_session_key([0x44; D2D_KEY_LEN]);
        let envelope = keys
            .seal_outbound_with_nonce(&[0x55; D2D_NONCE_LEN], b"device-auth-session")
            .unwrap();
        assert_eq!(
            keys.open_inbound(&envelope).unwrap(),
            b"device-auth-session"
        );
    }

    #[test]
    fn tamper_is_rejected() {
        let key = [7; D2D_KEY_LEN];
        let keys = DirectionalD2dKeys::new(key, key);
        let mut envelope = keys
            .seal_outbound_with_nonce(&[8; D2D_NONCE_LEN], b"payload")
            .unwrap();
        *envelope.last_mut().unwrap() ^= 1;
        assert!(keys.open_inbound(&envelope).is_err());
    }

    #[test]
    fn empty_and_oversized_inputs_are_rejected() {
        let keys = DirectionalD2dKeys::new([1; D2D_KEY_LEN], [1; D2D_KEY_LEN]);
        assert!(keys.seal_outbound(b"").is_err());
        assert!(keys
            .seal_outbound(&vec![0; MAX_D2D_PLAINTEXT_LEN + 1])
            .is_err());
        assert!(keys.open_inbound(&vec![0; D2D_ENVELOPE_OVERHEAD]).is_err());
        assert!(keys
            .open_inbound(&vec![0; MAX_D2D_PLAINTEXT_LEN + D2D_ENVELOPE_OVERHEAD + 1])
            .is_err());
    }
}
