//! E2EE 加密模块
//! X25519 密钥交换 + AES-256-GCM 内容加密

use aes_gcm::{
    aead::{Aead, OsRng},
    Aes256Gcm, Key, KeyInit, Nonce,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, path::Path, sync::Mutex};
use x25519_dalek::{PublicKey, StaticSecret};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedPayload {
    pub ciphertext: String,
    pub nonce: String,
    pub sender_public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardPayload {
    pub content: String,
    pub mime_type: String,
    pub timestamp_ms: i64,
}

pub struct KeyManager {
    secret: StaticSecret,
    public: PublicKey,
    shared_secrets: Mutex<HashMap<String, [u8; 32]>>,
}

impl KeyManager {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret);
        Self {
            secret,
            public,
            shared_secrets: Mutex::new(HashMap::new()),
        }
    }

    pub fn load_or_generate(key_path: &Path) -> anyhow::Result<Self> {
        let secret_path = key_path.join("secret_key");
        let public_path = key_path.join("public_key");

        if secret_path.exists() && public_path.exists() {
            let secret_bytes = hex::decode(fs::read_to_string(&secret_path)?.trim())?;
            let bytes: [u8; 32] = secret_bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("Invalid key length"))?;
            let secret = StaticSecret::from(bytes);
            let public = PublicKey::from(&secret);
            Ok(Self {
                secret,
                public,
                shared_secrets: Mutex::new(HashMap::new()),
            })
        } else {
            let km = Self::generate();
            fs::create_dir_all(key_path)?;
            fs::write(&secret_path, hex::encode(km.secret.as_bytes()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600))?;
            }
            fs::write(&public_path, hex::encode(km.public.as_bytes()))?;
            Ok(km)
        }
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public.as_bytes())
    }

    fn compute_shared(&self, peer_hex: &str) -> anyhow::Result<[u8; 32]> {
        {
            let cache = self.shared_secrets.lock().unwrap();
            if let Some(k) = cache.get(peer_hex) {
                return Ok(*k);
            }
        }
        let peer_bytes = hex::decode(peer_hex)?;
        let bytes: [u8; 32] = peer_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid peer key"))?;
        let peer_public = PublicKey::from(bytes);
        let shared = self.secret.diffie_hellman(&peer_public);
        let mut hasher = Sha256::new();
        hasher.update(shared.as_bytes());
        let derived: [u8; 32] = hasher.finalize().into();
        self.shared_secrets
            .lock()
            .unwrap()
            .insert(peer_hex.to_string(), derived);
        Ok(derived)
    }
}

pub fn encrypt(
    km: &KeyManager,
    peer_public: &str,
    payload: &ClipboardPayload,
) -> anyhow::Result<EncryptedPayload> {
    let shared = km.compute_shared(peer_public)?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&shared));
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let plaintext = serde_json::to_vec(payload)?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_ref())
        .map_err(|e| anyhow::anyhow!("encrypt: {}", e))?;
    Ok(EncryptedPayload {
        ciphertext: BASE64.encode(&ct),
        nonce: BASE64.encode(&nonce),
        sender_public_key: km.public_key_hex(),
    })
}

pub fn decrypt(km: &KeyManager, enc: &EncryptedPayload) -> anyhow::Result<ClipboardPayload> {
    let shared = km.compute_shared(&enc.sender_public_key)?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&shared));
    let ct = BASE64.decode(&enc.ciphertext)?;
    let nonce = BASE64.decode(&enc.nonce)?;
    let pt = cipher
        .decrypt(Nonce::from_slice(&nonce), ct.as_ref())
        .map_err(|e| anyhow::anyhow!("decrypt: {}", e))?;
    Ok(serde_json::from_slice(&pt)?)
}
