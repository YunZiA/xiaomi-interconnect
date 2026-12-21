//! 小米逻辑认证完成后的双方向 D2D 加密。
//!
//! 原生 `D2DKeyContext` 持有两把 AES-256 密钥（分别用于出站与入站数据），其精确封套布局为：
//!
//! ```text
//! nonce (12 bytes) || ciphertext (N bytes) || GCM tag (16 bytes)
//! ```
//!
//! AES-GCM 不使用附加认证数据（AAD）。密钥刻意不可打印，也不通过访问器对外暴露。

use anyhow::bail;

use super::key_agree::{aes_gcm_decrypt, aes_gcm_encrypt};

pub const D2D_KEY_LEN: usize = 32;
pub const D2D_NONCE_LEN: usize = 12;
pub const D2D_TAG_LEN: usize = 16;
pub const D2D_ENVELOPE_OVERHEAD: usize = D2D_NONCE_LEN + D2D_TAG_LEN;
pub const MAX_D2D_PLAINTEXT_LEN: usize = 1024 * 1024;

/// 按本端视角区分方向的双方向密钥；刻意不实现 `Debug`，避免密钥进入日志、panic 诊断或断言输出。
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

    /// 使用出站密钥加密非空应用或协议数据。
    pub fn seal_outbound(&self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        validate_plaintext(plaintext)?;
        aes_gcm_encrypt(&self.outbound, plaintext)
    }

    /// 认证并解密入站原生 D2D 封套。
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

